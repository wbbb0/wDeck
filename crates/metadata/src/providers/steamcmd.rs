//! Optional artwork-only lookup. SteamCMD.net supplies a manifest, never an
//! image host. Only a user-selected numeric app ID may cross this boundary.
use super::*;

pub(super) fn lookup(client: &VndbClient, appid: u32) -> Result<WorkPage> {
    let url = format!("https://api.steamcmd.net/v1/info/{appid}");
    let manifest = response(client.https_request(&url, None, MAX_BYTES)?)?;
    let work = assets(&manifest, appid).ok_or(MetadataError::ProviderResponseInvalid)?;
    Ok(WorkPage {
        works: vec![work],
        more: false,
    })
}

fn assets(data: &Value, appid: u32) -> Option<WorkCandidate> {
    let key = appid.to_string();
    let app = &data["data"][&key];
    if appid == 0
        || !(id(&app["appid"]) == Some(appid) || app["appid"].as_str() == Some(key.as_str()))
    {
        return None;
    }
    let common = &app["common"];
    let mut work = work(Provider::SteamCmd, appid, text(&common["name"]));
    let library = &common["library_assets_full"];
    for (key, kind, width, height) in [
        ("library_logo", ImageKind::Logo, 0, 0),
        ("library_capsule", ImageKind::WorkCover, 600, 900),
        ("library_hero", ImageKind::DigitalCover, 1920, 620),
        ("library_header", ImageKind::DigitalCover, 460, 215),
    ] {
        // One representative per slot, with normal-resolution fallback.
        // The manifest is untrusted; ignore malformed paths and try the next.
        'variants: for (variant, scale) in [("image2x", 2), ("image", 1)] {
            for language in ["schinese", "tchinese", "english"] {
                let Some(file) = library[key][variant][language]
                    .as_str()
                    .filter(|s| s.len() <= 160)
                else {
                    continue;
                };
                let url = format!("{}{appid}/{file}", steam::CDN);
                if steam::valid_asset(&url, appid, kind) {
                    push_image(&mut work, url, kind, width * scale, height * scale);
                    break 'variants;
                }
            }
        }
    }
    Some(work)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn manifest_requires_the_same_id_and_a_validated_path_for_every_variant() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let mut data = json!({"data":{"42":{"appid":"42","common":{"name":"Example","library_assets_full":{
            "library_logo":{"image":{"schinese":"logo_schinese.png"},"image2x":{"schinese":"../logo.png","english":format!("{hash}/logo_2x.png")}},
            "library_capsule":{"image":{"english":"library_capsule.jpg"}},
            "library_header":{"image":{"english":"https://unknown.invalid/anything.jpg"}},
            "library_hero":{"image2x":{"english":"library_hero_2x.jpg","schinese":"library_hero_schinese_2x.jpg"}}
        }}}}});
        let w = assets(&data, 42).unwrap();
        assert_eq!(w.images.len(), 3);
        assert_eq!(w.id, "steamcmd:42");
        let art = w.artwork(None);
        assert_eq!(
            art.logos[0].url,
            format!("{}42/{hash}/logo_2x.png", steam::CDN)
        );
        assert_eq!(art.portrait.len(), 1);
        assert!(art.landscape[0]
            .url
            .ends_with("library_hero_schinese_2x.jpg"));
        assert!(assets(&data, 43).is_none());
        data["data"]["42"]["appid"] = json!(41);
        assert!(assets(&data, 42).is_none());
        data["data"]["42"]["appid"] = json!(42);
        data["data"]["42"]["common"]["library_assets_full"]["library_logo"] = Value::Null;
        assert!(assets(&data, 42).unwrap().artwork(None).logos.is_empty());
    }
    #[test]
    fn only_app_ids_can_be_queried() {
        for text in [
            "42",
            "steam:42",
            "steamcmd:42",
            "https://store.steampowered.com/app/42/Game/?ignored=private",
        ] {
            assert_eq!(
                ApprovedQuery::for_provider(Provider::SteamCmd, text)
                    .unwrap()
                    .text(),
                "steamcmd:42"
            );
        }
        for text in [
            "Game",
            "0",
            "../123",
            "https://bad.test/app/42",
            "steam:12?secret",
            "v42",
            "6553665536",
        ] {
            assert!(ApprovedQuery::for_provider(Provider::SteamCmd, text).is_err());
        }
    }
}
