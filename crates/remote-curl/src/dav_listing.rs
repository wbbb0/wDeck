use crate::http;
use roxmltree::{Document, Node, ParsingOptions};
use url::Url;
use wdeck_protocol::{network_path, NetworkError as Error, RemoteItem};
use wdeck_remote::{strong_etag, DirectoryListing, ListedVersion, Omission, Result};

const DAV: &str = "DAV:";

fn name(node: Node<'_, '_>, name: &str) -> bool {
    node.has_tag_name((DAV, name))
}

fn sole_child<'a, 'input>(node: Node<'a, 'input>, tag: &str) -> Result<Option<Node<'a, 'input>>> {
    let mut matches = node.children().filter(|child| name(*child, tag));
    let result = matches.next();
    if matches.next().is_some() {
        return Err(Error::Invalid);
    }
    Ok(result)
}

fn status(node: Node<'_, '_>) -> Result<u16> {
    let mut parts = node.text().ok_or(Error::Invalid)?.split_ascii_whitespace();
    if !parts.next().is_some_and(|first| first.starts_with("HTTP/")) {
        return Err(Error::Invalid);
    }
    parts
        .next()
        .and_then(|n| n.parse::<u16>().ok())
        .filter(|n| (100..=599).contains(n))
        .ok_or(Error::Invalid)
}

pub(crate) fn parse(bytes: &[u8], requested: &str) -> Result<DirectoryListing> {
    let requested_url = Url::parse(requested).map_err(|_| Error::Invalid)?;
    let base = network_path(requested_url.path(), true)?;
    let bytes = std::str::from_utf8(bytes).map_err(|_| Error::Invalid)?;
    let xml = Document::parse_with_options(
        bytes,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 350_000,
            ..ParsingOptions::default()
        },
    )
    .map_err(|_| Error::Invalid)?;
    let root = xml.root_element();
    if !name(root, "multistatus")
        || root
            .descendants()
            .any(|node| node.ancestors().take(33).count() == 33)
    {
        return Err(Error::Invalid);
    }
    let mut result = DirectoryListing::default();
    let mut seen = std::collections::HashSet::new();
    let mut own = false;
    for resource in root.children().filter(|node| name(*node, "response")) {
        let raw = sole_child(resource, "href")?
            .and_then(|href| href.text())
            .ok_or(Error::Invalid)?;
        let full = href_segments(raw, &requested_url, &base)?;
        if !full.starts_with(&base) || full.len() > base.len() + 1 || !seen.insert(full.clone()) {
            return Err(Error::Invalid);
        }
        if let Some(raw_status) = sole_child(resource, "status")? {
            let code = status(raw_status)?;
            if !(200..300).contains(&code) {
                return Err(http::status(code));
            }
        }
        let props = Properties::from_response(resource)?;
        if full == base {
            if !matches!(props.kind, Some(Kind::Directory)) || own {
                return Err(Error::Invalid);
            }
            own = true;
            continue;
        }
        let item = RemoteItem {
            name: full.last().ok_or(Error::Invalid)?.clone(),
            directory: matches!(props.kind, Some(Kind::Directory)),
            size: props.size.flatten(),
            modified: props.modified.flatten(),
        };
        if props.kind == Some(Kind::Unsupported) {
            result.push(item, Some(Omission::UnsupportedType))?;
        } else if props.kind.is_some() {
            result.push(item, None)?;
            result.versions.push(Some(ListedVersion::WebDav {
                etag: props.etag.flatten(),
            }));
        } else {
            return Err(Error::Invalid);
        }
    }
    if !own {
        return Err(Error::Invalid);
    }
    Ok(result)
}

fn href_segments(raw: &str, base: &Url, components: &[String]) -> Result<Vec<String>> {
    if raw.is_empty() || raw.contains(['?', '#']) || raw.starts_with("//") {
        return Err(Error::Invalid);
    }
    if let Some((scheme, tail)) = raw.split_once("://") {
        if !scheme.eq_ignore_ascii_case("https") {
            return Err(Error::Invalid);
        }
        let raw_path = &tail[tail.find('/').unwrap_or(tail.len())..];
        let parsed = network_path(raw_path, true)?;
        let target = Url::parse(raw).map_err(|_| Error::Invalid)?;
        if target.origin() != base.origin()
            || !target.username().is_empty()
            || target.password().is_some()
        {
            return Err(Error::Invalid);
        }
        return Ok(parsed);
    }
    let path = network_path(raw, true)?;
    if raw.starts_with('/') {
        Ok(path)
    } else {
        let mut full = components.to_vec();
        full.extend(path);
        Ok(full)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Directory,
    File,
    Unsupported,
}

#[derive(Default)]
struct Properties {
    kind: Option<Kind>,
    size: Option<Option<u64>>,
    modified: Option<Option<(i64, i64)>>,
    etag: Option<Option<Box<str>>>,
}

impl Properties {
    fn from_response(resource: Node<'_, '_>) -> Result<Self> {
        let mut result = Self::default();
        for group in resource.children().filter(|node| name(*node, "propstat")) {
            let code = status(sole_child(group, "status")?.ok_or(Error::Invalid)?)?;
            if !(200..300).contains(&code) {
                continue;
            }
            let values = sole_child(group, "prop")?.ok_or(Error::Invalid)?;
            for item in values.children().filter(Node::is_element) {
                if name(item, "resourcetype") {
                    let kind = if item.children().any(|node| name(node, "collection")) {
                        Kind::Directory
                    } else if item.children().any(|node| node.is_element()) {
                        Kind::Unsupported
                    } else {
                        Kind::File
                    };
                    merge(&mut result.kind, kind)?;
                } else if name(item, "getcontentlength") {
                    let value = item
                        .text()
                        .map(|value| value.trim().parse::<u64>().map_err(|_| Error::Invalid))
                        .transpose()?;
                    merge(&mut result.size, value)?;
                } else if name(item, "getlastmodified") {
                    merge(&mut result.modified, item.text().and_then(http::modified))?;
                } else if name(item, "getetag") {
                    merge(
                        &mut result.etag,
                        item.text().filter(|tag| strong_etag(tag)).map(Box::from),
                    )?;
                }
            }
        }
        Ok(result)
    }
}

fn merge<T: Eq>(slot: &mut Option<T>, value: T) -> Result<()> {
    if slot.as_ref().is_some_and(|previous| *previous != value) {
        return Err(Error::Invalid);
    }
    *slot = Some(value);
    Ok(())
}

#[test]
fn href_cannot_be_normalized_into_another_identity() {
    let origin = Url::parse("https://fixture/books/").unwrap();
    let base = vec!["books".to_owned()];
    for raw in [
        "/books/%2e%2e/secret",
        "/books//x",
        "/books/a%2Fb",
        "https://else/books/a",
        "https://fixture//books/a",
        "https://fixture@else/books/a",
        "//else/books/a",
    ] {
        assert!(href_segments(raw, &origin, &base).is_err(), "{raw}");
    }
    assert_eq!(
        href_segments("my%20file", &origin, &base).unwrap(),
        ["books", "my file"]
    );
}
