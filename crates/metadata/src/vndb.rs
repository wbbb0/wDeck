use crate::artwork::{ArtworkList, ImageCandidate, ImageKind, RawImage};
use crate::query::{valid_id, ApprovedQuery, QueryKind};
use crate::{display_text, optional_text, MetadataError, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    process::{Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use wdeck_proxy::Route;

const WORK_FIELDS: &str = "title,alttitle,titles{lang,title,latin,official,main},aliases,olang,released,platforms,developers{id,name,original},image{id,url,dims,sexual,violence,votecount}";
const RELEASE_FIELDS: &str = "title,alttitle,released,languages{lang,title,latin,mtl,main},platforms,official,patch,vns{id,rtype},producers{id,name,original,developer,publisher},images{id,url,dims,sexual,violence,votecount,type,vn,languages,photo}";
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LanguageTitle {
    pub lang: String,
    pub title: String,
    pub latin: Option<String>,
    pub official: bool,
    pub main: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Developer {
    pub id: String,
    pub name: String,
    pub original: Option<String>,
    #[serde(default)]
    pub developer: bool,
    #[serde(default)]
    pub publisher: bool,
}

impl Developer {
    pub fn display_name(&self) -> &str {
        self.original.as_deref().unwrap_or(&self.name)
    }

    fn cleaned(mut self) -> Option<Self> {
        self.name = display_text(&self.name, 160);
        self.original = optional_text(self.original, 160);
        (valid_id(&self.id, 'p') && !self.display_name().is_empty()).then_some(self)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReleaseTitle {
    pub lang: String,
    pub title: Option<String>,
    pub latin: Option<String>,
    pub mtl: bool,
    pub main: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReleaseWork {
    pub id: String,
    pub rtype: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Release {
    pub id: String,
    pub title: String,
    pub alttitle: Option<String>,
    pub released: String,
    pub platforms: Vec<String>,
    pub languages: Vec<ReleaseTitle>,
    pub vns: Vec<ReleaseWork>,
    pub official: bool,
    pub patch: bool,
    pub producers: Vec<Developer>,
    pub images: Vec<ImageCandidate>,
}

impl Release {
    pub fn display_title(&self) -> &str {
        self.languages
            .iter()
            .find(|language| language.main)
            .and_then(|language| language.title.as_deref())
            .or(self.alttitle.as_deref())
            .unwrap_or(&self.title)
    }

    pub fn contains_work(&self, work_id: &str) -> bool {
        self.vns.iter().any(|work| work.id == work_id)
    }

    fn full_native_release(&self, work_id: &str, original_language: &str) -> bool {
        self.official
            && !self.patch
            && self
                .vns
                .iter()
                .any(|vn| vn.id == work_id && vn.rtype == "complete")
            && self
                .languages
                .iter()
                .any(|language| language.lang == original_language && !language.mtl)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReleasePage {
    pub releases: Vec<Release>,
    pub more: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchBasis {
    ExplicitWorkId,
    ExplicitReleaseId,
    Title,
    Alias,
    VndbSearch,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReleaseHints {
    pub title: Option<String>,
    pub platform: Option<String>,
    pub language: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WorkCandidate {
    pub id: String,
    pub title: String,
    pub titles: Vec<LanguageTitle>,
    pub aliases: Vec<String>,
    pub original_language: String,
    pub released: Option<String>,
    pub platforms: Vec<String>,
    pub developers: Vec<Developer>,
    pub matched_by: MatchBasis,
    pub selected_release: Option<Release>,
    pub images: Vec<ImageCandidate>,
}

impl WorkCandidate {
    /// Rank ambiguous names using release-specific evidence when available.
    /// Empty platform data is inconclusive and never excludes a candidate.
    pub fn platform_match(&self, aliases: &[&str]) -> Option<bool> {
        let platforms = self
            .selected_release
            .as_ref()
            .map(|r| &r.platforms)
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.platforms);
        if platforms.is_empty() || aliases.is_empty() {
            return None;
        }
        let normalized: Vec<_> = aliases.iter().map(|s| match_text(s)).collect();
        Some(
            platforms
                .iter()
                .flat_map(|p| p.split([',', '/', '、', '，', ';']))
                .any(|value| {
                    let key = match_text(value);
                    !key.is_empty() && normalized.contains(&key)
                }),
        )
    }

    pub fn artwork(&self, selected: Option<&Release>) -> ArtworkList {
        ArtworkList::for_work(self, selected.or(self.selected_release.as_ref()))
    }

    /// The callers still place an explicit choice on the draft if there are several groups.
    pub fn archive_developers(&self, selected: Option<&Release>) -> Vec<Developer> {
        let release = selected
            .or(self.selected_release.as_ref())
            .filter(|release| {
                release.contains_work(&self.id) && release.official && !release.patch
            });
        let developers: Vec<_> = release
            .into_iter()
            .flat_map(|release| &release.producers)
            .filter(|producer| producer.developer)
            .cloned()
            .collect();
        if developers.is_empty() {
            self.developers.clone()
        } else {
            developers
        }
    }

    /// Suggest a release only if local platform, language, or title evidence distinguishes it.
    pub fn suggest_release<'a>(
        &self,
        releases: &'a [Release],
        hints: &ReleaseHints,
    ) -> Option<&'a Release> {
        let title = hints
            .title
            .as_deref()
            .map(match_text)
            .filter(|text| !text.is_empty());
        let mut ranked = releases
            .iter()
            .filter_map(|release| {
                if !release.full_native_release(
                    &self.id,
                    hints.language.as_deref().unwrap_or(&self.original_language),
                ) || hints
                    .platform
                    .as_ref()
                    .is_some_and(|platform| !release.platforms.contains(platform))
                {
                    return None;
                }
                let title_match = title.as_ref().is_some_and(|expected| {
                    [release.display_title(), &release.title]
                        .iter()
                        .any(|value| match_text(value) == *expected)
                        || release.languages.iter().any(|language| {
                            language
                                .latin
                                .as_deref()
                                .is_some_and(|value| match_text(value) == *expected)
                        })
                });
                let has_evidence =
                    title_match || hints.platform.is_some() || hints.language.is_some();
                has_evidence.then_some((u8::from(title_match), release))
            })
            .collect::<Vec<_>>();
        ranked.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
        let (rank, release) = *ranked.first()?;
        ranked
            .get(1)
            .is_none_or(|(second, _)| *second < rank)
            .then_some(release)
    }
}

#[derive(Deserialize)]
struct ProviderPage<T> {
    results: Vec<T>,
    more: bool,
}

#[derive(Deserialize)]
struct RawWork {
    id: String,
    title: String,
    alttitle: Option<String>,
    titles: Vec<LanguageTitle>,
    aliases: Vec<String>,
    olang: String,
    released: Option<String>,
    platforms: Vec<String>,
    developers: Vec<Developer>,
    image: Option<RawImage>,
}

impl RawWork {
    fn into_candidate(
        self,
        query: &ApprovedQuery,
        release: Option<&Release>,
    ) -> Option<WorkCandidate> {
        if !valid_id(&self.id, 'v')
            || release.is_some_and(|release| !release.contains_work(&self.id))
        {
            return None;
        }
        let titles: Vec<_> = self
            .titles
            .into_iter()
            .take(64)
            .filter_map(|mut title| {
                title.title = display_text(&title.title, 240);
                title.latin = optional_text(title.latin, 240);
                title.lang = display_text(&title.lang, 16);
                (!title.title.is_empty()).then_some(title)
            })
            .collect();
        let fallback = display_text(&self.title, 240);
        let title = titles
            .iter()
            .find(|title| title.main)
            .map(|title| title.title.clone())
            .or(optional_text(self.alttitle, 240))
            .unwrap_or(fallback.clone());
        let aliases = self
            .aliases
            .into_iter()
            .take(64)
            .filter_map(|alias| optional_text(Some(alias), 240))
            .collect::<Vec<_>>();
        let matched_by = match query.kind() {
            QueryKind::Work(_) => MatchBasis::ExplicitWorkId,
            QueryKind::Release(_) => MatchBasis::ExplicitReleaseId,
            QueryKind::Title(query) => {
                let query = match_text(query);
                if [title.as_str(), &fallback]
                    .iter()
                    .any(|text| match_text(text) == query)
                    || titles.iter().any(|title| {
                        match_text(&title.title) == query
                            || title
                                .latin
                                .as_deref()
                                .is_some_and(|name| match_text(name) == query)
                    })
                {
                    MatchBasis::Title
                } else if aliases.iter().any(|alias| match_text(alias) == query) {
                    MatchBasis::Alias
                } else {
                    MatchBasis::VndbSearch
                }
            }
        };
        let images = self
            .image
            .into_iter()
            .filter_map(|image| image.candidate(ImageKind::WorkCover, None, Some(&self.id)))
            .collect();
        (!title.is_empty()).then(|| WorkCandidate {
            id: self.id,
            title,
            titles,
            aliases,
            original_language: display_text(&self.olang, 16),
            released: optional_text(self.released, 16),
            platforms: clean_codes(self.platforms),
            developers: self
                .developers
                .into_iter()
                .take(64)
                .filter_map(|mut producer| {
                    producer.developer = true;
                    producer.cleaned()
                })
                .collect(),
            matched_by,
            selected_release: release.cloned(),
            images,
        })
    }
}

#[derive(Deserialize)]
struct RawRelease {
    id: String,
    title: String,
    alttitle: Option<String>,
    released: String,
    platforms: Vec<String>,
    languages: Vec<ReleaseTitle>,
    vns: Vec<ReleaseWork>,
    official: bool,
    patch: bool,
    producers: Vec<Developer>,
    images: Vec<RawImage>,
}

impl RawRelease {
    fn cleaned(self) -> Option<Release> {
        let title = display_text(&self.title, 240);
        if !valid_id(&self.id, 'r') || title.is_empty() || self.vns.len() > 100 {
            return None;
        }
        let images = self
            .images
            .into_iter()
            .take(100)
            .filter_map(|image| {
                let kind = match image.image_type.as_deref()? {
                    "pkgfront" => ImageKind::PackageFront,
                    "dig" => ImageKind::DigitalCover,
                    _ => return None,
                };
                let work_id = image.vn.clone();
                image.candidate(kind, Some(&self.id), work_id.as_deref())
            })
            .collect();
        Some(Release {
            id: self.id,
            title,
            alttitle: optional_text(self.alttitle, 240),
            released: display_text(&self.released, 16),
            platforms: clean_codes(self.platforms),
            languages: self
                .languages
                .into_iter()
                .take(64)
                .map(|mut language| {
                    language.lang = display_text(&language.lang, 16);
                    language.title = optional_text(language.title, 240);
                    language.latin = optional_text(language.latin, 240);
                    language
                })
                .collect(),
            vns: self
                .vns
                .into_iter()
                .filter(|vn| valid_id(&vn.id, 'v'))
                .collect(),
            official: self.official,
            patch: self.patch,
            producers: self
                .producers
                .into_iter()
                .take(64)
                .filter_map(Developer::cleaned)
                .collect(),
            images,
        })
    }
}

pub(crate) fn clean_codes(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .take(64)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 16
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .collect()
}

fn match_text(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

type RequestCache = VecDeque<(String, Instant, Vec<u8>)>;

#[derive(Default)]
pub struct VndbClient {
    cache: Mutex<RequestCache>,
    route: Route,
    resolver: Option<fn() -> Result<Route>>,
    proxy: Mutex<Option<(String, bool)>>,
}

#[derive(Clone, Debug, Default)]
pub struct WorkPage {
    pub works: Vec<WorkCandidate>,
    pub more: bool,
}

impl VndbClient {
    /// A catalogue worker owns one client per task. Only the last attempt
    /// can report a connection, including when a retry changed the route.
    pub fn into_proxy_evidence(self) -> Option<(String, bool)> {
        self.proxy.into_inner().ok().flatten()
    }

    pub fn with_resolver(resolver: fn() -> Result<Route>) -> Self {
        Self {
            resolver: Some(resolver),
            ..Self::default()
        }
    }
    fn route(&self) -> Result<Route> {
        self.resolver
            .map_or_else(|| Ok(self.route.clone()), |resolve| resolve())
    }
    pub fn with_route(route: Route) -> Self {
        Self {
            route,
            ..Self::default()
        }
    }

    pub fn lookup(&self, query: &ApprovedQuery) -> Result<Vec<WorkCandidate>> {
        Ok(self.lookup_page(query, 1)?.works)
    }

    pub fn lookup_page(&self, query: &ApprovedQuery, number: u16) -> Result<WorkPage> {
        if !(1..=20).contains(&number) {
            return Err(MetadataError::InvalidPage);
        }
        if query.provider() != crate::Provider::Vndb {
            return crate::providers::lookup(self, query, number);
        }
        let release = if let QueryKind::Release(id) = query.kind() {
            let page: ProviderPage<RawRelease> = self.query(
                Endpoint::Release,
                json!({
                    "filters": ["id", "=", id], "fields": RELEASE_FIELDS, "results": 1,
                }),
            )?;
            let Some(release) = page
                .results
                .into_iter()
                .next()
                .and_then(RawRelease::cleaned)
                .filter(|release| &release.id == id)
            else {
                return Ok(WorkPage::default());
            };
            Some(release)
        } else {
            None
        };
        let (filters, sort, limit) = match query.kind() {
            QueryKind::Title(title) => (json!(["search", "=", title]), "searchrank", 6),
            QueryKind::Work(id) => (json!(["id", "=", id]), "id", 1),
            QueryKind::Release(id) => (json!(["release", "=", ["id", "=", id]]), "id", 6),
        };
        let page: ProviderPage<RawWork> = self.query(
            Endpoint::Work,
            json!({
                "filters": filters, "fields": WORK_FIELDS, "sort": sort,
                "page": number, "results": limit,
            }),
        )?;
        Ok(WorkPage {
            works: page
                .results
                .into_iter()
                .take(limit)
                .filter(|work| !matches!(query.kind(), QueryKind::Work(id) if id != &work.id))
                .filter_map(|work| work.into_candidate(query, release.as_ref()))
                .collect(),
            more: page.more && number < 20 && !matches!(query.kind(), QueryKind::Work(_)),
        })
    }

    pub fn releases(&self, work_id: &str, page: u16) -> Result<ReleasePage> {
        if !valid_id(work_id, 'v') {
            return Err(MetadataError::InvalidId);
        }
        if !(1..=100).contains(&page) {
            return Err(MetadataError::InvalidPage);
        }
        const PAGE_SIZE: usize = 12;
        let response: ProviderPage<RawRelease> = self.query(
            Endpoint::Release,
            json!({
                "filters": ["vn", "=", ["id", "=", work_id]], "fields": RELEASE_FIELDS,
                "sort": "released", "page": page, "results": PAGE_SIZE,
            }),
        )?;
        Ok(ReleasePage {
            releases: response
                .results
                .into_iter()
                .take(PAGE_SIZE)
                .filter_map(RawRelease::cleaned)
                .filter(|release| release.contains_work(work_id))
                .collect(),
            more: response.more && page < 100,
        })
    }

    fn query<T: DeserializeOwned>(&self, endpoint: Endpoint, body: Value) -> Result<T> {
        let body = body.to_string();
        let url = endpoint.url();
        let key = format!("{url}\n{body}");
        if let Some(mut cache) = self
            .resolver
            .is_none()
            .then(|| self.cache.lock().ok())
            .flatten()
        {
            cache.retain(|(_, time, _)| time.elapsed() < Duration::from_secs(600));
            if let Some((_, _, cached)) = cache.iter().find(|(entry, _, _)| entry == &key) {
                return serde_json::from_slice(cached)
                    .map_err(|_| MetadataError::ProviderResponseInvalid);
            }
        }
        let bytes = self.https_request(url, Some(body.as_bytes()), MAX_METADATA_BYTES)?;
        let parsed =
            serde_json::from_slice(&bytes).map_err(|_| MetadataError::ProviderResponseInvalid)?;
        if let Some(mut cache) = self
            .resolver
            .is_none()
            .then(|| self.cache.lock().ok())
            .flatten()
        {
            if cache.len() == 8 {
                cache.pop_front();
            }
            cache.push_back((key, Instant::now(), bytes));
        }
        Ok(parsed)
    }
}

enum Endpoint {
    Work,
    Release,
}

impl Endpoint {
    fn url(self) -> &'static str {
        match self {
            Self::Work => "https://api.vndb.org/kana/vn",
            Self::Release => "https://api.vndb.org/kana/release",
        }
    }
}

const IMAGE_SECONDS: u64 = 120;
const BACKOFF: Duration = Duration::from_millis(800);
/// Two attempts plus the retry delay. The sandbox separately budgets decoding.
pub const IMAGE_DOWNLOAD_BUDGET: Duration =
    Duration::from_secs(2 * IMAGE_SECONDS).saturating_add(BACKOFF);

#[derive(Clone, Copy)]
enum RequestKind {
    Get,
    Post,
    Artwork,
}

impl VndbClient {
    pub(crate) fn download_image(&self, url: &str, limit: usize) -> Result<Vec<u8>> {
        self.request_with_retry(url, None, limit, RequestKind::Artwork)
    }

    // Callers use fixed provider endpoints or validated canonical CDN URLs.
    pub(crate) fn https_request(
        &self,
        url: &str,
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let kind = if body.is_some() {
            RequestKind::Post
        } else {
            RequestKind::Get
        };
        self.request_with_retry(url, body, limit, kind)
    }

    fn request_with_retry(
        &self,
        url: &str,
        body: Option<&[u8]>,
        limit: usize,
        kind: RequestKind,
    ) -> Result<Vec<u8>> {
        let attempt = || self.perform(curl()?, url, kind, body, limit);
        let first = attempt();
        if matches!(
            first,
            Err(MetadataError::NetworkUnavailable
                | MetadataError::TimedOut
                | MetadataError::RateLimited
                | MetadataError::ProviderUnavailable)
        ) {
            thread::sleep(BACKOFF);
            return attempt();
        }
        first
    }

    /// Avoid putting the user's search string in the command line or logs.
    pub(crate) fn steam_search(&self, term: &str) -> Result<Vec<u8>> {
        let mut command = curl()?;
        command.args(["--disable", "--get", "--data-urlencode", "term@-"]);
        self.perform(
            command,
            "https://store.steampowered.com/api/storesearch/?l=schinese&cc=us",
            RequestKind::Get,
            Some(term.as_bytes()),
            MAX_METADATA_BYTES,
        )
    }

    /// Keep authorization headers in stdin only. The endpoint is fixed even
    /// for direct ID lookups and redirects are disabled by curl_arguments.
    pub(crate) fn igdb_request(&self, config: &[u8]) -> Result<Vec<u8>> {
        let mut command = curl()?;
        command.args(["--disable", "--config", "-"]);
        self.perform(
            command,
            "https://api.igdb.com/v4/games",
            RequestKind::Get,
            Some(config),
            MAX_METADATA_BYTES,
        )
    }

    fn perform(
        &self,
        mut command: Command,
        url: &str,
        kind: RequestKind,
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<u8>> {
        if let Ok(mut previous) = self.proxy.lock() {
            *previous = None;
        }
        let route = self.route()?;
        curl_arguments(&mut command, &route, url, kind, limit);
        run_curl(command, body, limit, |code, data| {
            let Some((host, _)) = url.strip_prefix("https://").and_then(|s| s.split_once('/'))
            else {
                return;
            };
            if let (Some(ep), Some(connected)) =
                (route.endpoint(), route.curl_evidence(host, code, data))
            {
                if let Ok(mut result) = self.proxy.lock() {
                    *result = Some((ep.authority().to_owned(), connected));
                }
            }
        })
    }
}

fn curl() -> Result<Command> {
    #[cfg(unix)]
    let mut command = Command::new("/usr/bin/curl");
    #[cfg(windows)]
    let mut command = {
        let windows = std::env::var_os("SystemRoot").ok_or(MetadataError::NetworkUnavailable)?;
        let path = std::path::PathBuf::from(&windows)
            .join("System32")
            .join("curl.exe");
        if !path.is_absolute() {
            return Err(MetadataError::NetworkUnavailable);
        }
        let mut command = Command::new(path);
        command.env("SystemRoot", windows);
        command
    };
    command.env_clear();
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    Ok(command)
}

fn curl_arguments(
    command: &mut Command,
    route: &Route,
    url: &str,
    kind: RequestKind,
    limit: usize,
) {
    let image = matches!(kind, RequestKind::Artwork);
    command.args([
        "--disable",
        "--silent",
        "--globoff",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "0",
        // CONNECT and the upstream TLS handshake share this budget. Keep the
        // whole transfer bounded even if a proxy accepts but stalls.
        "--connect-timeout",
        if image { "25" } else { "12" },
        "--max-time",
        &match kind {
            RequestKind::Get => 18,
            RequestKind::Post => 16,
            RequestKind::Artwork => IMAGE_SECONDS,
        }
        .to_string(),
        "--max-filesize",
        &limit.to_string(),
        "--write-out",
        "\n%{http_code}\n%{http_connect}",
        "--user-agent",
        "wDeck/0.1 (Linux; handheld game library)",
    ]);
    command
        .env("no_proxy", route.no_proxy())
        .env("NO_PROXY", route.no_proxy());
    match route {
        Route::Direct { .. } => command.args(["--noproxy", "*"]),
        Route::Http { endpoint, no_proxy } => {
            command.args(["--proxy", endpoint.url(), "--noproxy", no_proxy])
        }
    };
    if image {
        command.args(["--speed-limit", "1", "--speed-time", "30"]);
    }
    if matches!(kind, RequestKind::Post) {
        command.args([
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
        ]);
    }
    command.arg("--").arg(url);
}

fn run_curl(
    mut command: Command,
    body: Option<&[u8]>,
    limit: usize,
    observed: impl FnOnce(Option<i32>, &[u8]),
) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(if body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| MetadataError::NetworkUnavailable)?;
    if let (Some(body), Some(mut stdin)) = (body, child.stdin.take()) {
        if stdin.write_all(body).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(MetadataError::NetworkUnavailable);
        }
    }
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or(MetadataError::NetworkUnavailable)?
        .take((limit + 9) as u64)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > limit + 8 {
        let _ = child.kill();
        let _ = child.wait();
        return Err(if read.is_err() {
            MetadataError::NetworkUnavailable
        } else {
            MetadataError::TooLarge
        });
    }
    let code = child
        .wait()
        .map_err(|_| MetadataError::NetworkUnavailable)?
        .code();
    observed(code, &bytes);
    // A rejected HTTPS CONNECT reports the proxy's status separately from
    // the origin status (often 000), even when curl itself exits with 56.
    if let Some(cut) = bytes.len().checked_sub(4) {
        if matches!(
            &bytes[cut..],
            [b'\n', b'4' | b'5', b'0'..=b'9', b'0'..=b'9']
        ) {
            return Err(MetadataError::ProxyUnavailable);
        }
        bytes.truncate(cut);
    }
    match code {
        Some(0) => {}
        Some(5 | 97) => return Err(MetadataError::ProxyUnavailable),
        Some(28) => return Err(MetadataError::TimedOut),
        Some(63) => return Err(MetadataError::TooLarge),
        _ => return Err(MetadataError::NetworkUnavailable),
    }
    let cut = bytes
        .len()
        .checked_sub(4)
        .ok_or(MetadataError::ProviderResponseInvalid)?;
    let status = match &bytes[cut..] {
        b"\n200" => Ok(()),
        b"\n407" => Err(MetadataError::ProxyUnavailable),
        b"\n429" => Err(MetadataError::RateLimited),
        [b'\n', b'5', _, _] => Err(MetadataError::ProviderUnavailable),
        b"\n401" | b"\n403" => Err(MetadataError::AccessDenied),
        _ => Err(MetadataError::ProviderResponseInvalid),
    };
    status?;
    bytes.truncate(cut);
    Ok(bytes)
}

#[cfg(test)]
mod proxy_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_the_last_explicit_catalogue_transfer_can_report_proxy_health() {
        let client = || {
            VndbClient::with_route(Route::Http {
                endpoint: "http://proxy.test:3128".parse().unwrap(),
                no_proxy: "localhost,example.test".into(),
            })
        };
        let call = |c: &VndbClient, url: &str, script: &str| {
            let mut command = Command::new("/bin/sh");
            command.env_clear().args(["-c", script]);
            c.perform(command, url, RequestKind::Get, None, 64)
        };
        let url = Endpoint::Work.url();
        let failed = r"printf '\n000\n000'; exit 7";
        let success = r"printf 'body\n200\n200'";
        let c = client();
        assert_eq!(
            call(&c, url, failed),
            Err(MetadataError::NetworkUnavailable)
        );
        assert_eq!(
            c.into_proxy_evidence(),
            Some(("proxy.test:3128".into(), false))
        );
        let c = client();
        assert!(call(&c, url, failed).is_err());
        assert_eq!(call(&c, url, success).unwrap(), b"body");
        assert_eq!(
            c.into_proxy_evidence(),
            Some(("proxy.test:3128".into(), true))
        );
        let c = client();
        assert!(call(&c, url, success).is_ok());
        assert_eq!(
            call(&c, url, r"printf '\n000\n407'; exit 56"),
            Err(MetadataError::ProxyUnavailable)
        );
        assert_eq!(c.into_proxy_evidence(), None);
        let c = client();
        assert!(call(&c, "https://cdn.example.test/file", failed).is_err());
        assert_eq!(c.into_proxy_evidence(), None);
    }

    #[test]
    fn catalogue_queries_do_not_request_screenshots() {
        assert!(!WORK_FIELDS.contains("screenshots"));
        assert!(!RELEASE_FIELDS.contains("screenshots"));
        assert!(WORK_FIELDS.contains("image{"));
        assert!(RELEASE_FIELDS.contains("images{"));
    }

    #[test]
    fn vndb_api_and_image_arguments_apply_only_the_explicit_route() {
        let route = Route::Http {
            endpoint: "http://127.0.0.1:7890".parse().unwrap(),
            no_proxy: "localhost,127.0.0.1".into(),
        };
        for (kind, url) in [
            (RequestKind::Post, Endpoint::Work.url()),
            (RequestKind::Get, "https://store.steampowered.com/"),
            (RequestKind::Artwork, "https://t.vndb.org/cv/63/47663.jpg"),
        ] {
            for route in [&Route::default(), &route] {
                let mut command = Command::new("curl");
                let post = matches!(kind, RequestKind::Post);
                let image = matches!(kind, RequestKind::Artwork);
                curl_arguments(&mut command, route, url, kind, 8192);
                let args: Vec<_> = command
                    .get_args()
                    .map(|arg| arg.to_str().unwrap())
                    .collect();
                assert_eq!(args.first(), Some(&"--disable"));
                assert!(args.windows(2).any(|args| args == ["--proto", "=https"]));
                assert!(args.windows(2).any(|args| args == ["--max-redirs", "0"]));
                assert_eq!(args[args.len() - 2..], ["--", url]);
                assert_eq!(args.contains(&"--data-binary"), post);
                let option = |key| {
                    args.windows(2)
                        .find(|pair| pair[0] == key)
                        .map(|pair| pair[1])
                };
                assert_eq!(
                    option("--connect-timeout"),
                    Some(if image { "25" } else { "12" })
                );
                assert_eq!(
                    option("--max-time"),
                    Some(if image {
                        "120"
                    } else if post {
                        "16"
                    } else {
                        "18"
                    })
                );
                assert_eq!(option("--speed-limit"), image.then_some("1"));
                assert_eq!(option("--speed-time"), image.then_some("30"));
                for key in ["no_proxy", "NO_PROXY"] {
                    assert!(command.get_envs().any(
                        |(k, v)| k == key && v == Some(std::ffi::OsStr::new(route.no_proxy()))
                    ));
                }
                match route {
                    Route::Direct { .. } => {
                        assert_eq!(option("--proxy"), None);
                        assert_eq!(option("--noproxy"), Some("*"));
                    }
                    Route::Http { endpoint, no_proxy } => {
                        assert_eq!(option("--proxy"), Some(endpoint.url()));
                        assert_eq!(option("--noproxy"), Some(no_proxy.as_str()));
                    }
                }
            }
        }
    }
}
