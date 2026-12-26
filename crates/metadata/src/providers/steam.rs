use super::*;
use serde_json::json;

const DETAILS: &str = "https://api.steampowered.com/IStoreBrowseService/GetItems/v1/";
pub(super) const CDN: &str = "https://shared.steamstatic.com/store_item_assets/steam/apps/";

pub(super) fn lookup(
    client: &VndbClient,
    term: &str,
    selected: Option<u32>,
    offset: usize,
) -> Result<WorkPage> {
    if let Some(appid) = selected {
        let input = json!({
            "ids": [{"appid": appid}],
            "context":{"language":"schinese","country_code":"US"},
            "data_request":{"include_assets":true,"include_release":true,"include_basic_info":true}
        });
        let url = format!("{DETAILS}?input_json={}", encode(&input.to_string()));
        let data = response(client.https_request(&url, None, MAX_BYTES)?)?;
        let item = &data["response"]["store_items"][0];
        let work = details(item, appid).ok_or(MetadataError::ProviderResponseInvalid)?;
        return Ok(WorkPage {
            works: vec![work],
            more: false,
        });
    }
    let data = response(client.steam_search(term)?)?;
    let items = data["items"]
        .as_array()
        .ok_or(MetadataError::ProviderResponseInvalid)?;
    let mut works: Vec<_> = items
        .iter()
        .filter_map(|it| {
            let title = text(&it["name"]);
            if it["type"] != "app" || title.is_empty() {
                return None;
            }
            let mut candidate = work(Provider::Steam, id(&it["id"])?, title);
            candidate.matched_by = MatchBasis::Title;
            Some(candidate)
        })
        .skip(offset)
        .take(PAGE_SIZE + 1)
        .collect();
    let more = works.len() > PAGE_SIZE;
    works.truncate(PAGE_SIZE);
    Ok(WorkPage { works, more })
}

pub(super) fn details(item: &Value, appid: u32) -> Option<WorkCandidate> {
    let title = text(&item["name"]);
    if title.is_empty() || id(&item["appid"]) != Some(appid) {
        return None;
    }
    let mut w = work(Provider::Steam, appid, title);
    let release = &item["release"];
    if release["is_coming_soon"] != true && release["is_preload"] != true {
        w.released = ["original_release_date", "steam_release_date"]
            .iter()
            .map(|key| &release[*key])
            .find(|value| value.as_i64().is_some_and(|t| t > 0))
            .and_then(release_date);
    }
    for dev in array(&item["basic_info"]["developers"]).iter().take(16) {
        developer(
            &mut w,
            text(&dev["name"]),
            id(&dev["creator_clan_account_id"]),
        );
    }
    let assets = &item["assets"];
    for (key, width, height, kind) in [
        ("library_capsule", 600, 900, ImageKind::WorkCover),
        ("library_hero", 3840, 1240, ImageKind::DigitalCover),
        ("header", 460, 215, ImageKind::DigitalCover),
        ("main_capsule", 616, 353, ImageKind::DigitalCover),
        ("library_logo", 0, 0, ImageKind::Logo),
    ] {
        // Current store items can include a per-asset hash before the filename.
        // Never accept an alternate origin or an arbitrary asset_url_format.
        let Some(filename) = assets[key].as_str() else {
            continue;
        };
        push_image(
            &mut w,
            format!("{CDN}{appid}/{filename}"),
            kind,
            width,
            height,
        );
    }
    Some(w)
}

pub(super) fn valid_asset(url: &str, appid: u32, kind: ImageKind) -> bool {
    let Some(path) = url.strip_prefix(&format!("{CDN}{appid}/")) else {
        return false;
    };
    let name = if let Some((hash, name)) = path.split_once('/') {
        if hash.len() != 40 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
            return false;
        }
        name
    } else {
        path
    };
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !matches!(ext, "jpg" | "jpeg" | "png" | "webp") {
        return false;
    }
    let language = |name: &str| {
        ["_schinese", "_tchinese", "_english"]
            .into_iter()
            .find(|suffix| name.ends_with(suffix))
    };
    let stem = if let Some(base) = stem.strip_suffix("_2x") {
        language(base)
            .and_then(|suffix| base.strip_suffix(suffix))
            .unwrap_or(base)
    } else if let Some(base) = language(stem).and_then(|suffix| stem.strip_suffix(suffix)) {
        base.strip_suffix("_2x").unwrap_or(base)
    } else {
        stem
    };
    match kind {
        ImageKind::WorkCover => matches!(stem, "library_600x900" | "library_capsule"),
        ImageKind::DigitalCover => matches!(
            stem,
            "library_hero"
                | "library_header"
                | "header"
                | "capsule_616x353"
                | "capsule_616x353_alt"
                | "main_capsule"
        ),
        ImageKind::Logo => matches!(stem, "library_logo" | "logo"),
        _ => false,
    }
}
