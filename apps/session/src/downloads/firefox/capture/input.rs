//! Keep the response listener and the queue on the same public-link policy.
use super::Link;
use anyhow::{ensure, Result};
use std::collections::HashSet;
use url::Url;
use wdeck_storage::downloads::safe_name;

fn parameter(k: &str, v: &str) -> bool {
    match k {
        "dl" | "download" | "raw" => matches!(v, "0" | "1" | "false" | "true"),
        "v" | "version" => {
            v.split('.').count() <= 4
                && v.split('.')
                    .all(|n| (1..=6).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        }
        "lang" => {
            let (prefix, suffix) = v.split_once('-').map_or((v, None), |(p, s)| (p, Some(s)));
            (2..=3).contains(&prefix.len())
                && prefix.bytes().all(|b| b.is_ascii_alphabetic())
                && suffix.is_none_or(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()))
        }
        _ => false,
    }
}
pub(super) fn address(text: &str) -> Result<Url> {
    ensure!(
        text.len() <= 4096
            && !text.contains(['\\', '#'])
            && !text.chars().any(|c| c.is_control() || c.is_whitespace())
    );
    let url = Url::parse(text)?;
    ensure!(
        url.as_str() == text
            && matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.port() != Some(0)
            && url.username().is_empty()
            && url.password().is_none()
    );
    if let Some(q) = url.query() {
        let mut seen = HashSet::new();
        for pair in q.split('&') {
            ensure!(pair
                .split_once('=')
                .is_some_and(|(k, v)| parameter(k, v) && seen.insert(k)));
        }
    }
    Ok(url)
}

pub(super) fn origin(text: &str) -> Result<()> {
    ensure!(
        text.len() <= 4096 && address(&format!("{text}/"))?.origin().ascii_serialization() == text
    );
    Ok(())
}

// Unicode format controls can visually reorder or hide a file's extension.
fn format_control(c: char) -> bool {
    matches!(c as u32,0xad|0x600..=0x605|0x61c|0x6dd|0x70f|0x890..=0x891|0x8e2|0x180e|
        0x200b..=0x200f|0x202a..=0x202e|0x2060..=0x2064|0x2066..=0x206f|0xfeff|0xfff9..=0xfffb|
        0x110bd|0x110cd|0x13430..=0x1343f|0x1bca0..=0x1bca3|0x1d173..=0x1d17a|0xe0001|0xe0020..=0xe007f)
}

pub(super) fn filename(input: &str, url: &str) -> Result<String> {
    let fallback;
    let name = if input.is_empty() {
        fallback = Link::parse(url)?.name;
        fallback.as_str()
    } else {
        input
    };
    ensure!(
        name.trim() == name
            && name.len() <= 255
            && !matches!(name, "." | "..")
            && !name.contains(['/', '\\'])
            && !name.chars().any(|c| c.is_control() || format_control(c))
    );
    Ok(safe_name(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_public_download_parameters_and_safe_names() {
        let base = "https://example.org/file.7z";
        assert!(origin("https://example.org:8443").is_ok());
        assert!(origin("https://example.org/extra").is_err());
        assert!(address(&format!("{base}?download=1&lang=zh-CN&v=1.2.3.4")).is_ok());
        for value in [
            "?dl=0&dl=1",
            "?%64l=1",
            "?dl=%31",
            "?lang=zh-US-X",
            "?v=1.2.3.4.5",
            "?version=../a",
            "?raw=True",
            "?token=secret",
            "#fragment",
        ] {
            assert!(address(&format!("{base}{value}")).is_err());
        }
        for bad in [
            "data:text/plain,hi",
            "https://a@example.org/f",
            "https://example.org:0/f",
            "https://example.org/\\f",
            "https://example.org/\nf",
        ] {
            assert!(address(bad).is_err());
        }
        for name in [
            ".",
            "..",
            " a",
            "a ",
            "a/b",
            "a\\b",
            "a\nb",
            "a\u{200b}.exe",
            "a\u{202e}exe.zip",
            &"字".repeat(86),
        ] {
            assert!(filename(name, base).is_err());
        }
        assert_eq!(filename("", base).unwrap(), "file.7z");
        assert_eq!(filename("完整包.7z", base).unwrap(), "完整包.7z");
    }
}
