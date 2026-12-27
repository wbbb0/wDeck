use super::*;
use crate::{cache_vndb_image, Visibility};
use serde_json::json;

#[test]
fn provider_queries_keep_their_own_identifiers_and_reject_cross_site_links() {
    let q = ApprovedQuery::for_provider(
        Provider::Steam,
        "https://store.steampowered.com/app/620/Portal_2/?token=ignored",
    )
    .unwrap();
    assert_eq!(q.text(), "steam:620");
    assert_eq!(q.provider(), Provider::Steam);
    assert_eq!(q.browser_url(), "https://store.steampowered.com/app/620/");
    let bg =
        ApprovedQuery::for_provider(Provider::Bangumi, "https://bgm.tv/subject/10038?private=1")
            .unwrap();
    assert_eq!(bg.text(), "bangumi:10038");
    assert_eq!(
        ApprovedQuery::for_provider(Provider::Igdb, "igdb:123")
            .unwrap()
            .text(),
        "igdb:123"
    );
    for invalid in [
        "https://example.test/app/123",
        "steam:0",
        "steam:123:7",
        "igdb:123",
        "../home",
        "https://store.steampowered.com.evil.invalid/app/623",
    ] {
        assert!(
            ApprovedQuery::for_provider(Provider::Steam, invalid).is_err(),
            "{invalid}"
        );
    }
    assert_eq!(encode("日本 + /"), "%E6%97%A5%E6%9C%AC%20%2B%20%2F");
    assert_eq!(
        release_date(&json!(951782400)).as_deref(),
        Some("2000-02-29")
    );
    assert_eq!(release_date(&json!(-86400)).as_deref(), Some("1969-12-31"));
}

#[test]
fn steam_distinguishes_publisher_from_developer_and_rejects_arbitrary_assets() {
    assert!(steam::valid_asset(
        "https://shared.steamstatic.com/store_item_assets/steam/apps/21/e8cc297849d8671372bc0e82bdd43f209d853cb8/library_capsule_schinese.jpg",
        21,
        ImageKind::WorkCover,
    ));
    let work=steam::details(&json!({
        "appid":620,"name":"Example", "release":{"steam_release_date":1303186800},
        "basic_info":{"developers":[{"name":"Developer","creator_clan_account_id":4}],"publishers":[{"name":"Publisher"}]},
        "assets":{"library_capsule":"library_600x900.jpg","library_hero":"a58588d857b8683f8065e55f97ab82ad8a945c51/library_hero.jpg","header":"../bad.jpg","main_capsule":"https://example.test/a.jpg"}
    }),620).unwrap();
    assert_eq!(work.id, "steam:620");
    assert!(!work.needs_details());
    assert_eq!(work.released.as_deref(), Some("2011-04-19"));
    assert_eq!(work.developers.len(), 1);
    assert_eq!(work.developers[0].id, "steam:developer:4");
    let art = work.artwork(None);
    assert!(art.logos.is_empty());
    assert_eq!(art.landscape.len(), 1);
    assert_eq!(art.portrait.len(), 1);
    let temporary = tempfile::tempdir().unwrap();
    let mut image = art.landscape[0].clone();
    image.sexual = Some(0.0);
    image.violence = Some(0.0);
    image.votes = Some(1);
    assert_eq!(image.visibility(), Visibility::Unknown);
    assert!(!image.visibility().requires_consent());
    image.url = image.url.replace("/620/", "/1/");
    assert_eq!(
        cache_vndb_image(&VndbClient::default(), &image, true, temporary.path()).unwrap_err(),
        MetadataError::InvalidImageReference
    );
}

#[test]
fn bangumi_game_only_preserves_chinese_name_and_cover() {
    let mut subject = json!({"id":10038,"type":4,"name":"Example","name_cn":"实例","date":"2007-10-10",
        "images":{"large":"https://lain.bgm.tv/pic/cover/l/0f/6b/10038_9F91f.jpg"},
        "infobox":[{"key":"开发","value":"Team"},{"key":"发行","value":"Publisher"},{"key":"别名","value":[{"v":"Alias"}]}]});
    let w = bangumi::details(&subject).unwrap();
    assert_eq!(w.provider(), Provider::Bangumi);
    assert_eq!(w.developers.len(), 1);
    assert_eq!(w.aliases, ["Alias"]);
    assert_eq!(w.titles[0].title, "实例");
    assert_eq!(w.artwork(None).portrait.len(), 1);
    subject["type"] = json!(2);
    assert!(bangumi::details(&subject).is_none());
}

#[test]
fn igdb_excludes_screenshots_and_non_developers() {
    let w=igdb::details(&json!({"id":123,"name":"Example","cover":{"image_id":"co123","width":400,"height":640},
        "artworks":[{"image_id":"ar987","width":1920,"height":1080},{"image_id":"../../../etc/passwd"}],
        "screenshots":[{"image_id":"sc789"}],
        "platforms":[{"name":"Nintendo Switch 2"},{"name":"Nintendo Switch 2"},{}],
        "involved_companies":[{"company":{"id":1,"name":"Dev"},"developer":true},{"company":{"id":2,"name":"Publisher"},"developer":false}]
    })).unwrap();
    assert_eq!(w.id, "igdb:123");
    assert_eq!(w.platforms, ["Nintendo Switch 2"]);
    assert_eq!(w.platform_match(&["Nintendo Switch"]), Some(false));
    assert_eq!(w.platform_match(&["Nintendo Switch2"]), Some(true));
    assert_eq!(w.platform_match(&[]), None);
    assert_eq!(w.images.len(), 2);
    assert_eq!(w.artwork(None).landscape.len(), 1);
    assert_eq!(w.developers.len(), 1);
}

fn public_test_client() -> VndbClient {
    let route =
        std::env::var("WDECK_TEST_METADATA_PROXY").map_or(wdeck_proxy::Route::default(), |url| {
            wdeck_proxy::Route::Http {
                endpoint: url.parse().expect("test proxy"),
                no_proxy: String::new(),
            }
        });
    VndbClient::with_route(route)
}

#[test]
#[ignore = "queries SteamCMD.net and VNDB and downloads three public artwork samples"]
fn live_library_artwork() {
    let client = public_test_client();
    let dir = tempfile::tempdir().unwrap();
    let works = client
        .lookup(&ApprovedQuery::for_provider(Provider::SteamCmd, "2492660").unwrap())
        .unwrap();
    let art = works[0].artwork(None);
    let releases = client.releases("v62721", 1).unwrap();
    let cover = |id: &str| {
        releases
            .releases
            .iter()
            .flat_map(|r| &r.images)
            .find(|i| i.id == id)
            .unwrap()
    };
    for image in [&art.logos[0], cover("cv128609"), cover("cv136197")] {
        let cached = cache_vndb_image(&client, image, false, dir.path()).unwrap();
        assert!(cached.original.is_file() && cached.thumbnail.is_file());
        println!(
            "{:?} {:?} {}x{}",
            image.kind,
            image.visibility(),
            cached.width,
            cached.height
        );
    }
}

#[test]
#[ignore = "public provider metadata only; requires network access"]
fn live_public_catalogues() {
    for (p, term, key) in [
        (Provider::Steam, "Portal 2", "steam:620"),
        (Provider::Bangumi, "Portal", "bangumi:10038"),
    ] {
        let client = public_test_client();
        let candidates = client
            .lookup(&ApprovedQuery::for_provider(p, term).unwrap())
            .unwrap();
        assert!(candidates.iter().any(|w| w.id == key), "{p:?}");
        let details = client
            .lookup(&ApprovedQuery::for_provider(p, key).unwrap())
            .unwrap();
        let work = &details[0];
        assert_eq!(work.id, key);
        assert!(!work.needs_details());
        assert!(!work.images.is_empty());
        assert!(!work.developers.is_empty());
    }
}
