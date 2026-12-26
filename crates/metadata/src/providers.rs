//! Opt-in metadata providers. Identifiers are namespaced so two similarly
//! titled games, or the same numeric ID at different sources, stay distinct.
mod bangumi;
mod igdb;
mod steam;
mod steamcmd;

use crate::query::QueryKind;
use crate::{
    display_text, ApprovedQuery, Developer, ImageCandidate, ImageKind, LanguageTitle, MatchBasis,
    MetadataError, Result, VndbClient, WorkCandidate, WorkPage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt::Write;

const PAGE_SIZE: usize = 6;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Deserialize, Serialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    Vndb,
    Steam,
    SteamCmd,
    Bangumi,
    Igdb,
}

impl Provider {
    pub const CATALOGUES: [Self; 4] = [Self::Vndb, Self::Steam, Self::Bangumi, Self::Igdb];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Vndb => "vndb",
            Self::Steam => "steam",
            Self::SteamCmd => "steamcmd",
            Self::Bangumi => "bangumi",
            Self::Igdb => "igdb",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::CATALOGUES
            .into_iter()
            .chain([Self::SteamCmd])
            .find(|p| p.key() == key)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Vndb => "VNDB",
            Self::Steam => "Steam",
            Self::SteamCmd => "SteamCMD.net",
            Self::Bangumi => "Bangumi",
            Self::Igdb => "IGDB",
        }
    }

    pub fn configured(self) -> bool {
        self != Self::Igdb || igdb::configured()
    }

    fn identifier(self, number: u32) -> String {
        format!("{}:{number}", self.key())
    }

    /// Only forward the numeric subject ID, never a pasted URL or its query.
    /// Bare numeric titles like 2048 remain searchable by name.
    pub(crate) fn parse_identifier(self, text: &str) -> Result<Option<String>> {
        let urls: &[&str] = match self {
            Self::Steam | Self::SteamCmd => &["https://store.steampowered.com/app/"],
            Self::Bangumi => &[
                "https://bgm.tv/subject/",
                "https://bangumi.tv/subject/",
                "https://chii.in/subject/",
            ],
            _ => &[],
        };
        let digits = urls
            .iter()
            .find_map(|prefix| text.strip_prefix(prefix))
            .and_then(|path| path.split(['/', '?', '#']).next())
            .or_else(|| text.strip_prefix(self.key())?.strip_prefix(':'));
        if self == Self::SteamCmd {
            let raw = digits
                .or_else(|| text.strip_prefix("steam:"))
                .unwrap_or(text);
            return Ok(Some(
                self.identifier(number(raw).ok_or(MetadataError::InvalidId)?),
            ));
        }
        if let Some(digits) = digits {
            let id = number(digits).ok_or(MetadataError::InvalidId)?;
            return Ok(Some(self.identifier(id)));
        }
        if text
            .split_once(':')
            .is_some_and(|(key, _)| Self::from_key(key).is_some())
        {
            return Err(MetadataError::InvalidId);
        }
        Ok(None)
    }

    pub(crate) fn browser_url(self, kind: &QueryKind) -> String {
        let (term, id) = match kind {
            QueryKind::Work(key) | QueryKind::Release(key) => {
                (key, key.split_once(':').map(|(_, value)| value))
            }
            QueryKind::Title(text) => (text, None),
        };
        match (self, id) {
            (Self::Steam | Self::SteamCmd, Some(id)) => {
                format!("https://store.steampowered.com/app/{id}/")
            }
            (Self::Bangumi, Some(id)) => format!("https://bgm.tv/subject/{id}"),
            (Self::Steam, _) => format!(
                "https://store.steampowered.com/search/?term={}",
                encode(term)
            ),
            (Self::Bangumi, _) => format!("https://bgm.tv/subject_search/{}?cat=4", encode(term)),
            _ => format!(
                "https://www.igdb.com/search?type=1&q={}",
                encode(id.unwrap_or(term))
            ),
        }
    }
}

fn number(text: &str) -> Option<u32> {
    if text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn work_id(text: &str) -> Option<(Provider, u32)> {
    let (key, value) = text.split_once(':')?;
    let p = Provider::from_key(key)?;
    (p != Provider::Vndb).then_some((p, number(value)?))
}

impl WorkCandidate {
    pub fn provider(&self) -> Provider {
        work_id(&self.id).map_or(Provider::Vndb, |(p, _)| p)
    }

    pub fn needs_details(&self) -> bool {
        self.provider() == Provider::Steam && self.matched_by != MatchBasis::ExplicitWorkId
    }
}

pub(super) fn lookup(client: &VndbClient, query: &ApprovedQuery, page: u16) -> Result<WorkPage> {
    let id = match query.kind() {
        QueryKind::Work(key) => {
            let (provider, id) = work_id(key).ok_or(MetadataError::InvalidId)?;
            if provider != query.provider() || page != 1 {
                return Err(MetadataError::InvalidPage);
            }
            Some(id)
        }
        QueryKind::Title(_) => None,
        QueryKind::Release(_) => return Err(MetadataError::InvalidId),
    };
    let offset = (usize::from(page) - 1) * PAGE_SIZE;
    let mut result = match query.provider() {
        Provider::Steam => steam::lookup(client, query.text(), id, offset),
        Provider::SteamCmd => steamcmd::lookup(client, id.ok_or(MetadataError::InvalidId)?),
        Provider::Bangumi => bangumi::lookup(client, query.text(), id, offset),
        Provider::Igdb => igdb::lookup(client, query.text(), id, offset),
        Provider::Vndb => Err(MetadataError::InvalidRequest),
    }?;
    result.more &= page < 20 && id.is_none();
    Ok(result)
}

fn encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn response(bytes: Vec<u8>) -> Result<Value> {
    serde_json::from_slice(&bytes).map_err(|_| MetadataError::ProviderResponseInvalid)
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> String {
    display_text(value.as_str().unwrap_or_default(), 240)
}

fn id(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|id| *id != 0)
}

fn work(provider: Provider, identifier: u32, title: String) -> WorkCandidate {
    WorkCandidate {
        id: provider.identifier(identifier),
        title,
        titles: vec![],
        aliases: vec![],
        original_language: String::new(),
        released: None,
        platforms: vec![],
        developers: vec![],
        matched_by: MatchBasis::ExplicitWorkId,
        selected_release: None,
        images: vec![],
    }
}

fn alias(work: &mut WorkCandidate, value: String) {
    if !value.is_empty()
        && value != work.title
        && !work.aliases.contains(&value)
        && work.aliases.len() < 32
    {
        work.aliases.push(value);
    }
}

fn developer(work: &mut WorkCandidate, name: String, key: Option<u32>) {
    if name.is_empty()
        || work.developers.len() >= 16
        || work.developers.iter().any(|d| d.name == name)
    {
        return;
    }
    work.developers.push(Developer {
        id: key.map_or_else(String::new, |id| {
            format!("{}:developer:{id}", work.provider().key())
        }),
        name,
        original: None,
        developer: true,
        publisher: false,
    });
}

fn push_image(work: &mut WorkCandidate, url: String, kind: ImageKind, width: u32, height: u32) {
    use sha2::{Digest, Sha256};
    let image = ImageCandidate {
        id: format!("{}:{:x}", work.id, Sha256::digest(url.as_bytes())),
        url,
        width,
        height,
        kind,
        work_id: Some(work.id.clone()),
        release_id: None,
        languages: None,
        photo: false,
        sexual: None,
        violence: None,
        votes: None,
    };
    if valid_image(&image) && !work.images.iter().any(|i| i.id == image.id) {
        work.images.push(image);
    }
}

pub(crate) fn image_provider(image: &ImageCandidate) -> Option<Provider> {
    work_id(image.work_id.as_deref()?).map(|(provider, _)| provider)
}

pub(crate) fn valid_image(image: &ImageCandidate) -> bool {
    use sha2::{Digest, Sha256};
    let Some(work) = image.work_id.as_deref() else {
        return false;
    };
    let Some((provider, number)) = work_id(work) else {
        return false;
    };
    if image.url.len() > 512
        || image.release_id.is_some()
        || image.kind == ImageKind::Screenshot
        || image.id != format!("{}:{:x}", work, Sha256::digest(image.url.as_bytes()))
    {
        return false;
    }
    match provider {
        Provider::Vndb => false,
        Provider::Steam | Provider::SteamCmd => steam::valid_asset(&image.url, number, image.kind),
        Provider::Bangumi => bangumi::valid_asset(&image.url, number, image.kind),
        Provider::Igdb => igdb::valid_asset(&image.url, image.kind),
    }
}

// UTC day of a platform's release. This is not a local timezone conversion.
fn release_date(value: &Value) -> Option<String> {
    let seconds = value.as_i64()?;
    if !(-2_208_988_800..=7_289_654_399).contains(&seconds) {
        return None;
    }
    let mut days = seconds.div_euclid(86400);
    let leap = |y: i64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let year_len = |y| if leap(y) { 366 } else { 365 };
    let mut year = 1970;
    while days < 0 {
        year -= 1;
        days += year_len(year);
    }
    while days >= year_len(year) {
        days -= year_len(year);
        year += 1;
    }
    for (month, count) in [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ]
    .into_iter()
    .enumerate()
    {
        if days < count {
            return Some(format!("{year:04}-{:02}-{:02}", month + 1, days + 1));
        }
        days -= count;
    }
    None
}

#[cfg(test)]
mod tests;
