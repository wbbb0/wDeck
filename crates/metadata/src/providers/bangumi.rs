use super::*;
use serde_json::json;

const BASE: &str = "https://api.bgm.tv/v0";
const COVER: &str = "https://lain.bgm.tv/pic/cover/l/";

pub(super) fn lookup(
    client: &VndbClient,
    term: &str,
    selected: Option<u32>,
    offset: usize,
) -> Result<WorkPage> {
    if let Some(subject) = selected {
        let url = format!("{BASE}/subjects/{subject}");
        let data = response(client.https_request(&url, None, MAX_BYTES)?)?;
        let work = details(&data)
            .filter(|w| w.id == Provider::Bangumi.identifier(subject))
            .ok_or(MetadataError::ProviderResponseInvalid)?;
        return Ok(WorkPage {
            works: vec![work],
            more: false,
        });
    }
    let body = json!({"keyword":term,"filter":{"type":[4]}}).to_string();
    let url = format!("{BASE}/search/subjects?limit={PAGE_SIZE}&offset={offset}");
    let data = response(client.https_request(&url, Some(body.as_bytes()), MAX_BYTES)?)?;
    let items = data["data"]
        .as_array()
        .ok_or(MetadataError::ProviderResponseInvalid)?;
    let more = data["total"]
        .as_u64()
        .map_or(items.len() == PAGE_SIZE, |total| {
            total > (offset + PAGE_SIZE) as u64
        });
    let works = items.iter().take(PAGE_SIZE).filter_map(details).collect();
    Ok(WorkPage { works, more })
}

pub(super) fn details(item: &Value) -> Option<WorkCandidate> {
    let subject = id(&item["id"])?;
    let native = text(&item["name"]);
    if native.is_empty() || item["type"] != 4 {
        return None;
    }
    let mut w = work(Provider::Bangumi, subject, native);
    let chinese = text(&item["name_cn"]);
    if !chinese.is_empty() && chinese != w.title {
        w.titles.push(LanguageTitle {
            lang: "zh-Hans".into(),
            title: chinese,
            latin: None,
            official: false,
            main: false,
        });
    }
    w.released = item["date"]
        .as_str()
        .filter(|s| {
            matches!(s.len(), 4 | 7 | 10) && s.bytes().all(|c| c.is_ascii_digit() || c == b'-')
        })
        .map(str::to_owned);
    for row in array(&item["infobox"]).iter().take(100) {
        let Some(key) = row["key"].as_str() else {
            continue;
        };
        let raw = &row["value"];
        let values = if raw.is_string() {
            std::slice::from_ref(raw)
        } else {
            array(raw)
        };
        for value in values.iter().take(24) {
            let name = if value.is_string() {
                text(value)
            } else {
                text(&value["v"])
            };
            match key {
                "开发" | "开发商" | "开发团队" | "開発" | "原作开发" => {
                    developer(&mut w, name, None)
                }
                "别名" | "别称" => alias(&mut w, name),
                "平台" if !name.is_empty() && w.platforms.len() < 16 => w.platforms.push(name),
                _ => {}
            }
        }
    }
    if let Some(source) = item["images"]["large"].as_str() {
        push_image(&mut w, source.to_owned(), ImageKind::WorkCover, 0, 0);
    }
    Some(w)
}

pub(super) fn valid_asset(url: &str, id: u32, kind: ImageKind) -> bool {
    if kind != ImageKind::WorkCover {
        return false;
    }
    let Some(path) = url.strip_prefix(COVER) else {
        return false;
    };
    let mut parts = path.split('/');
    for _ in 0..2 {
        if !parts
            .next()
            .is_some_and(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return false;
        }
    }
    let Some((name, ext)) = parts.next().and_then(|file| file.rsplit_once('.')) else {
        return false;
    };
    let id = id.to_string();
    let matches = name == id
        || name
            .strip_prefix(&id)
            .and_then(|s| s.strip_prefix('_'))
            .is_some_and(|s| {
                !s.is_empty() && s.len() <= 40 && s.bytes().all(|c| c.is_ascii_alphanumeric())
            });
    parts.next().is_none() && matches && matches!(ext, "jpg" | "jpeg" | "png" | "webp")
}
