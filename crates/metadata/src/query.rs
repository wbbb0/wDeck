use crate::{display_text, hidden_character, MetadataError, PeEvidence, Provider, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const MAX_QUERY_BYTES: usize = 360;
const MAX_QUERY_CHARACTERS: usize = 100;

/// Construct this only with the text explicitly approved in the query prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovedQuery(QueryKind, Provider);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum QueryKind {
    Title(String),
    Work(String),
    Release(String),
}

impl ApprovedQuery {
    pub fn identifier(input: &str) -> Result<Self> {
        let query = Self::new(input)?;
        match query.kind() {
            QueryKind::Work(_) | QueryKind::Release(_) => Ok(query),
            QueryKind::Title(_) => Err(MetadataError::InvalidId),
        }
    }

    pub fn new(text: &str) -> Result<Self> {
        Self::for_provider(Provider::Vndb, text)
    }

    pub fn provider(&self) -> Provider {
        self.1
    }

    pub fn for_provider(provider: Provider, text: &str) -> Result<Self> {
        if text.len() > MAX_QUERY_BYTES || text.chars().any(hidden_character) {
            return Err(MetadataError::InvalidQuery);
        }
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let lower = normalized.to_ascii_lowercase();
        if provider != Provider::Vndb {
            if let Some(id) = provider.parse_identifier(&lower)? {
                return Ok(Self(QueryKind::Work(id), provider));
            }
        }
        let id = [
            "https://vndb.org/",
            "https://www.vndb.org/",
            "http://vndb.org/",
            "http://www.vndb.org/",
            "vndb.org/",
            "www.vndb.org/",
        ]
        .iter()
        .find_map(|prefix| lower.strip_prefix(prefix));
        // Only the normalized identifier leaves the device when a link is pasted.
        let token = id
            .map(|value| {
                value
                    .split(['#', '?'])
                    .next()
                    .unwrap_or_default()
                    .trim_end_matches('/')
            })
            .unwrap_or(&lower);
        if provider == Provider::Vndb && valid_id(token, 'v') {
            return Ok(Self(QueryKind::Work(token.to_owned()), provider));
        }
        if provider == Provider::Vndb && valid_id(token, 'r') {
            return Ok(Self(QueryKind::Release(token.to_owned()), provider));
        }
        if id.is_some()
            || normalized.is_empty()
            || normalized.chars().count() > MAX_QUERY_CHARACTERS
            || normalized.starts_with(['.', '-', '~'])
            || normalized.contains(['/', '\\', '@', '=', '%', '<', '>', '|'])
            || lower.contains("://")
            || [
                "password:",
                "passwd:",
                "secret:",
                "token:",
                "authorization:",
                "口令:",
                "密码:",
            ]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
            || lower.as_bytes().get(1) == Some(&b':')
                && lower
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphabetic)
                && lower.as_bytes().get(2) != Some(&b' ')
            || !normalized.chars().any(char::is_alphanumeric)
        {
            return Err(MetadataError::InvalidQuery);
        }
        Ok(Self(QueryKind::Title(normalized), provider))
    }

    pub fn text(&self) -> &str {
        match &self.0 {
            QueryKind::Title(value) | QueryKind::Work(value) | QueryKind::Release(value) => value,
        }
    }

    pub(crate) fn kind(&self) -> &QueryKind {
        &self.0
    }

    pub fn browser_url(&self) -> String {
        if self.1 != Provider::Vndb {
            return self.1.browser_url(self.kind());
        }
        match &self.0 {
            QueryKind::Work(id) | QueryKind::Release(id) => format!("https://vndb.org/{id}"),
            QueryKind::Title(title) => {
                let mut url = String::from("https://vndb.org/v?q=");
                for byte in title.bytes() {
                    if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                        url.push(char::from(byte));
                    } else {
                        use std::fmt::Write;
                        let _ = write!(url, "%{byte:02X}");
                    }
                }
                url
            }
        }
    }
}

pub(crate) fn valid_id(id: &str, prefix: char) -> bool {
    id.strip_prefix(prefix).is_some_and(|number| {
        !number.is_empty()
            && !number.starts_with('0')
            && number.bytes().all(|b| b.is_ascii_digit())
            && number.parse::<u32>().is_ok()
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    Package,
    Directory,
    Executable,
    ProductName,
    FileDescription,
    CompanyName,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SearchTerm {
    pub text: String,
    pub source: SearchSource,
}

/// Local hints suitable for displaying in the query editor. None are submitted automatically.
pub fn local_search_terms(
    archive_name: Option<&str>,
    directory_name: Option<&str>,
    pe: Option<&PeEvidence>,
) -> Vec<SearchTerm> {
    local_search_terms_with_entry(archive_name, directory_name, None, pe)
}

pub fn local_search_terms_with_entry(
    archive_name: Option<&str>,
    directory_name: Option<&str>,
    executable_name: Option<&str>,
    pe: Option<&PeEvidence>,
) -> Vec<SearchTerm> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    let mut add = |text: &str, source| {
        let sanitized = display_text(text, MAX_QUERY_CHARACTERS);
        let lower = sanitized.to_lowercase();
        let generic = [
            "setup",
            "install",
            "installer",
            "launcher",
            "launch",
            "game",
            "start",
            "autorun",
            "update",
            "patch",
            "application",
            "program",
            "data",
            "games",
        ]
        .iter()
        .any(|generic| lower == *generic || lower == format!("{generic}.exe"));
        if !generic && ApprovedQuery::new(&sanitized).is_ok() && seen.insert(lower) {
            terms.push(SearchTerm {
                text: sanitized,
                source,
            });
        }
    };
    if let Some(name) = archive_name {
        add(archive_stem(basename(name)), SearchSource::Package);
    }
    if let Some(name) = directory_name {
        add(
            basename(name.trim_end_matches(['/', '\\'])),
            SearchSource::Directory,
        );
    }
    if let Some(pe) = pe {
        if let Some(text) = &pe.product_name {
            add(text, SearchSource::ProductName);
        }
        if let Some(text) = &pe.file_description {
            add(text, SearchSource::FileDescription);
        }
        if let Some(text) = &pe.company_name {
            add(text, SearchSource::CompanyName);
        }
    }
    if let Some(name) = executable_name {
        add(archive_stem(basename(name)), SearchSource::Executable);
    }
    terms
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or_default()
}

fn numeric(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// Clean an extension-free NUP filename for display and search. Empty means
/// there was only a title ID or version, with no usable search suggestion.
pub fn nup_title_stem(stem: &str) -> &str {
    let is_id = |s: &str| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let mut title = stem.trim();
    while let Some((prefix, tag)) = title.strip_suffix(']').and_then(|s| s.rsplit_once('[')) {
        if is_id(tag) || tag.strip_prefix(['v', 'V']).is_some_and(numeric) {
            title = prefix.trim_end();
        } else {
            break;
        }
    }
    if is_id(title) {
        ""
    } else {
        title
    }
}

fn archive_stem(mut name: &str) -> &str {
    if let Some((stem, ext)) = name.rsplit_once('.') {
        let ext = ext.to_ascii_lowercase();
        if ext == "nup" {
            return nup_title_stem(stem);
        }
        if ["rar", "zip", "7z", "exe", "jar"].contains(&ext.as_str())
            || (ext.len() == 3 && ext.starts_with('r') && numeric(&ext[1..]))
            || (ext.len() == 3 && numeric(&ext))
        {
            name = stem;
        }
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        let ext = ext.to_ascii_lowercase();
        if let Some(number) = ext.strip_prefix("part") {
            if numeric(number) {
                return stem;
            }
        }
        if ["rar", "zip", "7z"].contains(&ext.as_str()) {
            return stem;
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_text_canonicalizes_ids_and_blocks_path_like_requests() {
        for (input, expected) in [
            (" https://VNDB.org/r241383#images ", "r241383"),
            ("V2002", "v2002"),
            ("STEINS;GATE   Elite", "STEINS;GATE Elite"),
            ("月姫", "月姫"),
        ] {
            assert_eq!(ApprovedQuery::new(input).unwrap().text(), expected);
        }
        for input in [
            "C:\\work\\title",
            "/home/me/Games",
            "name@domain",
            "title\r\nprivate",
            "https://vndb.org.evil/v1",
            "https://vndb.org@elsewhere/v2",
            "https://vndb.org/v00",
            "user=private",
            "foo\u{202e}exe",
        ] {
            assert_eq!(ApprovedQuery::new(input), Err(MetadataError::InvalidQuery));
        }
    }

    #[test]
    fn local_hints_strip_container_suffix_without_exposing_parent() {
        let evidence = PeEvidence {
            product_name: Some("海底".into()),
            company_name: Some("制作组".into()),
            file_description: Some("launcher.exe".into()),
            ..Default::default()
        };
        let terms = local_search_terms(
            Some("X:\\personal\\海底.part002.rar"),
            Some("/home/secret/game"),
            Some(&evidence),
        );
        assert_eq!(
            terms
                .iter()
                .map(|term| term.text.as_str())
                .collect::<Vec<_>>(),
            ["海底", "制作组"]
        );
        assert_eq!(archive_stem("作品.7z.001"), "作品");
        assert_eq!(archive_stem("作品.JAR"), "作品");
        assert_eq!(
            archive_stem("作品 [DX] [0400000000001000][v2].NuP"),
            "作品 [DX]"
        );
        assert_eq!(archive_stem("作品 [原版].nup"), "作品 [原版]");
        assert_eq!(archive_stem("[0400000000001000].nup"), "");
    }

    #[test]
    fn nup_search_suggestions_omit_id_only_names_and_preserve_unrelated_tags() {
        for stem in [
            "[0400000000001000]",
            "[0400000000001000] [v2]",
            "04000000000010AB",
        ] {
            assert_eq!(nup_title_stem(stem), "");
            let file = format!("{stem}.nup");
            assert!(local_search_terms_with_entry(Some(&file), None, Some(&file), None).is_empty());
        }
        assert_eq!(nup_title_stem(" Game [Deluxe] [V123] "), "Game [Deluxe]");
        assert_eq!(nup_title_stem("Game [v]"), "Game [v]");
        assert_eq!(
            nup_title_stem("Game [000000000000000G]"),
            "Game [000000000000000G]"
        );
    }
}
