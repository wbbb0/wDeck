use super::*;
use std::{fs::OpenOptions, io::Read, path::PathBuf, sync::OnceLock};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    client_id: String,
    access_token: String,
}

// Check configuration once for the picker. Re-open and revalidate the file
// for every request; the token is never part of a candidate, route or draft.
pub(super) fn configured() -> bool {
    static CONFIGURED: OnceLock<bool> = OnceLock::new();
    *CONFIGURED.get_or_init(|| credentials().is_some())
}

fn credentials() -> Option<Credentials> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))?;
    if !config.is_absolute() {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(config.join("wdeck/igdb.json")).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 2048 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 || meta.nlink() != 1
        {
            return None;
        }
    }
    let token: Credentials = serde_json::from_reader(file.take(2049)).ok()?;
    let valid = |s: &str| {
        (1..=512).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    (valid(&token.client_id) && valid(&token.access_token)).then_some(token)
}

fn config(credentials: &Credentials, term: &str, selected: Option<u32>, offset: usize) -> String {
    let predicate = if let Some(id) = selected {
        format!("where id = {id};")
    } else {
        let escaped = term.replace('\\', "\\\\").replace('"', "\\\"");
        format!("search \"{escaped}\";")
    };
    let body=format!("fields name,alternative_names.name,platforms.name,first_release_date,involved_companies.developer,involved_companies.company.name,cover.image_id,cover.width,cover.height,artworks.image_id,artworks.width,artworks.height; {predicate} limit {}; offset {offset};", PAGE_SIZE+1);
    let body = serde_json::Value::String(body);
    format!("header = \"Client-ID: {}\"\nheader = \"Authorization: Bearer {}\"\nheader = \"Accept: application/json\"\nheader = \"Content-Type: text/plain\"\ndata-binary = {body}\n",credentials.client_id,credentials.access_token)
}

pub(super) fn lookup(
    client: &VndbClient,
    term: &str,
    selected: Option<u32>,
    offset: usize,
) -> Result<WorkPage> {
    let credentials = credentials().ok_or(MetadataError::AccessDenied)?;
    let config = config(&credentials, term, selected, offset);
    let data = response(client.igdb_request(config.as_bytes())?)?;
    let items = data
        .as_array()
        .ok_or(MetadataError::ProviderResponseInvalid)?;
    let more = items.len() > PAGE_SIZE;
    let works = items
        .iter()
        .take(PAGE_SIZE)
        .filter(|it| selected.is_none_or(|n| id(&it["id"]) == Some(n)))
        .filter_map(details)
        .collect();
    Ok(WorkPage { works, more })
}

pub(super) fn details(item: &Value) -> Option<WorkCandidate> {
    let title = text(&item["name"]);
    if title.is_empty() {
        return None;
    }
    let mut w = work(Provider::Igdb, id(&item["id"])?, title);
    w.released = release_date(&item["first_release_date"]);
    for platform in array(&item["platforms"]).iter().take(32) {
        let name = text(&platform["name"]);
        if !name.is_empty() && !w.platforms.contains(&name) {
            w.platforms.push(name);
        }
    }
    for name in array(&item["alternative_names"]).iter().take(32) {
        alias(&mut w, text(&name["name"]));
    }
    for dev in array(&item["involved_companies"]).iter().take(48) {
        if dev["developer"] == true {
            developer(
                &mut w,
                text(&dev["company"]["name"]),
                id(&dev["company"]["id"]),
            );
        }
    }
    let mut artwork = |value: &Value, kind: ImageKind, size: &str| {
        if let Some(asset_id) = value["image_id"].as_str() {
            let url = format!("https://images.igdb.com/igdb/image/upload/t_{size}/{asset_id}.jpg");
            push_image(
                &mut w,
                url,
                kind,
                id(&value["width"]).unwrap_or_default(),
                id(&value["height"]).unwrap_or_default(),
            );
        }
    };
    artwork(&item["cover"], ImageKind::WorkCover, "cover_big_2x");
    for pic in array(&item["artworks"]).iter().take(12) {
        artwork(pic, ImageKind::DigitalCover, "1080p");
    }
    Some(w)
}

pub(super) fn valid_asset(url: &str, kind: ImageKind) -> bool {
    let size = match kind {
        ImageKind::WorkCover => "cover_big_2x",
        ImageKind::DigitalCover => "1080p",
        _ => return false,
    };
    url.strip_prefix(&format!(
        "https://images.igdb.com/igdb/image/upload/t_{size}/"
    ))
    .and_then(|id| id.strip_suffix(".jpg"))
    .is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 80
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_and_search_are_stdin_data_only() {
        let s = config(
            &Credentials {
                client_id: "local".into(),
                access_token: "secret".into(),
            },
            "STEINS;GATE \"review\"",
            None,
            6,
        );
        assert_eq!(s.lines().count(), 5);
        assert!(s.contains("offset 6;"));
        assert!(s.contains("platforms.name"));
        let payload = s
            .lines()
            .last()
            .unwrap()
            .strip_prefix("data-binary = ")
            .unwrap();
        let body: String = serde_json::from_str(payload).unwrap();
        assert!(body.contains("search \"STEINS;GATE \\\"review\\\"\";"));
    }
}
