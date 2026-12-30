use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use std::{
    fs,
    io::{Cursor, Write},
    process::{Command, Stdio},
};
use wdeck_metadata::{
    cache_local_image, cache_vndb_image, ApprovedQuery, ImageCandidate, ImageKind, ImageSource,
    MetadataError, Release, ReleaseHints, Visibility, VndbClient, WorkCandidate, WorkerRequest,
    WorkerResponse,
};

fn candidate(
    id: u32,
    kind: ImageKind,
    work: Option<&str>,
    width: u32,
    height: u32,
) -> ImageCandidate {
    let prefix = if kind == ImageKind::Screenshot {
        "sf"
    } else {
        "cv"
    };
    ImageCandidate {
        id: format!("{prefix}{id}"),
        url: format!("https://t.vndb.org/{prefix}/{:02}/{id}.jpg", id % 100),
        width,
        height,
        kind,
        work_id: work.map(str::to_owned),
        release_id: None,
        languages: None,
        photo: false,
        sexual: Some(0.0),
        violence: Some(0.0),
        votes: Some(4),
    }
}

fn sample_work() -> WorkCandidate {
    let mut unknown = candidate(395, ImageKind::WorkCover, Some("v1"), 640, 800);
    unknown.votes = Some(0);
    serde_json::from_value(serde_json::json!({
        "id": "v1", "title": "自作", "titles": [], "original_language": "ja",
        "aliases": [], "released": "2020-12-15", "platforms": ["win"],
        "developers": [{"id": "p88", "name": "Original work development", "original": "原制作"}],
        "matched_by": "title", "selected_release": null,
        "images": [
            unknown,
            candidate(372, ImageKind::Screenshot, Some("v1"), 1600, 900)
        ],
    }))
    .unwrap()
}

fn sample_release() -> Release {
    serde_json::from_value(serde_json::json!({
        "id": "r10", "title": "Release Collection", "alttitle": null, "released": "2020-12-15",
        "platforms": ["win"], "languages": [{"lang": "ja", "title": "コレクション", "latin": null, "mtl": false, "main": true}],
        "vns": [{"id": "v1", "rtype": "complete"}, {"id":"v2", "rtype": "complete"}],
        "official": true, "patch": false,
        "producers": [
            {"id":"p5","name":"Developer","original":"作者","developer":true,"publisher":false},
            {"id":"p6","name":"Publisher","original":null,"developer":false,"publisher":true}
        ],
        "images": [
            candidate(100, ImageKind::PackageFront, None, 640, 800),
            candidate(101, ImageKind::DigitalCover, Some("v2"), 1920, 1080),
            candidate(102, ImageKind::DigitalCover, Some("v1"), 1280, 720),
            candidate(103, ImageKind::PackageFront, Some("v1"), 640, 900),
            candidate(103, ImageKind::PackageFront, Some("v1"), 640, 900)
        ]
    })).unwrap()
}

#[test]
fn bundle_artwork_filters_other_works_and_rejects_screenshots() {
    let work = sample_work();
    let release = sample_release();
    let artwork = work.artwork(Some(&release));
    assert_eq!(
        artwork
            .landscape
            .iter()
            .map(|image| image.id.as_str())
            .collect::<Vec<_>>(),
        ["cv102"]
    );
    assert_eq!(
        artwork
            .portrait
            .iter()
            .map(|image| image.id.as_str())
            .collect::<Vec<_>>(),
        ["cv103", "cv395"]
    );
    assert!(artwork.screenshots.is_empty());
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(
        cache_vndb_image(
            &VndbClient::default(),
            &work.images[1],
            true,
            directory.path()
        )
        .unwrap_err(),
        MetadataError::InvalidImageReference
    );
    assert_eq!(artwork.portrait[1].visibility(), Visibility::Unknown);
    assert!(work.artwork(None).landscape.is_empty());
}

#[test]
fn duplicate_artwork_keeps_the_stricter_rating_from_either_record() {
    let temporary = tempfile::tempdir().unwrap();
    let client = VndbClient::default();
    for (release_votes, release_sexual, work_votes, work_sexual, expected) in [
        (Some(3), 0.0, None, 0.0, Visibility::Unknown),
        (Some(3), 0.0, Some(3), 0.4, Visibility::Sensitive),
        (None, 0.0, Some(3), 0.0, Visibility::Unknown),
        (Some(3), 0.4, None, 0.0, Visibility::Sensitive),
        (None, 0.4, None, 0.0, Visibility::Sensitive),
        (Some(3), 0.0, Some(0), 0.4, Visibility::Sensitive),
    ] {
        let mut release_image = candidate(103, ImageKind::PackageFront, Some("v1"), 640, 900);
        release_image.votes = release_votes;
        release_image.sexual = Some(release_sexual);
        release_image.release_id = Some("r10".into());
        let mut work_image = candidate(103, ImageKind::WorkCover, Some("v1"), 640, 900);
        work_image.votes = work_votes;
        work_image.sexual = Some(work_sexual);
        let mut work = sample_work();
        work.images = vec![work_image];
        let mut release = sample_release();
        release.images = vec![release_image];
        let portrait = work.artwork(Some(&release)).portrait;
        assert_eq!(portrait.len(), 1);
        assert_eq!(portrait[0].visibility(), expected);
        assert_eq!(portrait[0].kind, ImageKind::PackageFront);
        assert_eq!(portrait[0].release_id.as_deref(), Some("r10"));
        if expected.requires_consent() {
            assert_eq!(
                cache_vndb_image(&client, &portrait[0], false, temporary.path()).unwrap_err(),
                MetadataError::ImageHidden,
            );
        }
    }
}

#[test]
fn developer_evidence_and_release_inference_require_matching_roles() {
    let work = sample_work();
    let mut release = sample_release();
    assert_eq!(release.display_title(), "コレクション");
    assert_eq!(
        work.archive_developers(Some(&release))
            .iter()
            .map(|developer| developer.display_name())
            .collect::<Vec<_>>(),
        ["作者"]
    );
    release.patch = true;
    assert_eq!(
        work.archive_developers(Some(&release))[0].display_name(),
        "原制作"
    );
    release.patch = false;
    let mut another = release.clone();
    another.title = "Another Collection".into();
    another.languages[0].title = None;
    another.id = "r20".into();
    let releases = [release, another];
    let mut hints = ReleaseHints {
        platform: Some("win".into()),
        ..Default::default()
    };
    assert!(work.suggest_release(&releases, &hints).is_none());
    hints.title = Some("Another Collection".into());
    assert_eq!(work.suggest_release(&releases, &hints).unwrap().id, "r20");
}

#[test]
fn cover_urls_and_confirmation_are_validated_before_network_or_cache_writes() {
    let temporary = tempfile::tempdir().unwrap();
    let client = VndbClient::default();
    let cache = temporary.path().join("cache");
    let mut image = candidate(100, ImageKind::DigitalCover, Some("v1"), 800, 640);
    image.violence = Some(0.2);
    assert_eq!(image.visibility(), Visibility::Sensitive);
    assert_eq!(
        cache_vndb_image(&client, &image, false, &cache).unwrap_err(),
        MetadataError::ImageHidden
    );
    for url in [
        "file:///etc/passwd",
        "http://t.vndb.org/cv/00/100.jpg",
        "https://evil.invalid/cv/00/100.jpg",
        "https://t.vndb.org@evil.invalid/cv/00/100.jpg",
        "https://t.vndb.org/cv/00/100.jpg?value=private",
        "https://t.vndb.org/cv/01/100.jpg",
    ] {
        image.url = url.into();
        assert_eq!(
            cache_vndb_image(&client, &image, true, &cache).unwrap_err(),
            MetadataError::InvalidImageReference
        );
    }
    assert!(!cache.exists());
}

#[test]
fn unrated_cache_previews_but_partial_risk_still_requires_consent() {
    let temporary = tempfile::tempdir().unwrap();
    let source = temporary.path().join("synthetic.png");
    let cache = temporary.path().join("cache");
    RgbaImage::from_pixel(400, 500, Rgba([100, 200, 50, 255]))
        .save(&source)
        .unwrap();
    let cached = cache_local_image(&source, &cache).unwrap();
    let client = VndbClient::default();
    for (id, votes, sexual, violence, expected) in [
        (100, Some(12), Some(0.5), Some(0.0), Visibility::Sensitive),
        (101, None, Some(0.0), Some(0.0), Visibility::Unknown),
        (102, Some(0), None, None, Visibility::Unknown),
        (103, None, None, Some(0.5), Visibility::Sensitive),
        (104, Some(12), Some(0.5), None, Visibility::Sensitive),
    ] {
        let mut image = candidate(id, ImageKind::WorkCover, Some("v1"), 400, 500);
        image.votes = votes;
        image.sexual = sexual;
        image.violence = violence;
        let record = serde_json::json!({
            "url": image.url,
            "digest": cached.digest,
            "extension": "png",
            "width": image.width,
            "height": image.height,
        });
        fs::write(
            cache.join(format!("vndb-{}", image.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        assert_eq!(image.visibility(), expected);
        let preview = cache_vndb_image(&client, &image, false, &cache);
        if expected == Visibility::Sensitive {
            assert_eq!(preview.unwrap_err(), MetadataError::ImageHidden);
        } else {
            assert_eq!(preview.unwrap().source, image.source());
        }
    }
    assert!(Visibility::Spoiler.requires_consent());
}

#[test]
fn local_image_keeps_original_bytes_and_creates_small_reusable_thumbnail() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("private.png");
    let cache = temporary.path().join("cache");
    let png = DynamicImage::ImageRgba8(RgbaImage::from_pixel(960, 640, Rgba([66, 254, 8, 255])));
    let mut bytes = Cursor::new(Vec::new());
    png.write_to(&mut bytes, ImageFormat::Png).unwrap();
    fs::write(&path, bytes.get_ref()).unwrap();
    let first = cache_local_image(&path, &cache).unwrap();
    assert_eq!(first, cache_local_image(&path, &cache).unwrap());
    assert_eq!(first.source, ImageSource::Local);
    assert_eq!((first.width, first.height), (960, 640));
    assert_eq!(fs::read(&first.original).unwrap(), *bytes.get_ref());
    let thumbnail = image::open(&first.thumbnail).unwrap();
    assert_eq!((thumbnail.width(), thumbnail.height()), (384, 256));
    fs::write(&path, b"#!/bin/sh").unwrap();
    let error = cache_local_image(&path, &cache).unwrap_err();
    assert_eq!(error, MetadataError::InvalidImage);
    assert!(!error.to_string().contains("private"));
    assert!(image::open(first.thumbnail).is_ok());
}

#[test]
fn one_request_worker_returns_sanitized_errors() {
    let temporary = tempfile::tempdir().unwrap();
    let request = WorkerRequest::InspectPe {
        path: temporary.path().join("PrivatePath"),
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_wdeck-metadata-worker"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&request).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let response = serde_json::from_slice::<WorkerResponse>(&output.stdout).unwrap();
    assert!(matches!(
        response,
        WorkerResponse::Error {
            error: MetadataError::LocalFileUnavailable
        }
    ));
    assert!(!String::from_utf8(output.stdout)
        .unwrap()
        .contains("PrivatePath"));
}

#[test]
#[ignore = "requires explicit permission to query public VNDB metadata"]
fn live_public_vndb_search_ids_releases_and_artwork_catalogue() {
    let route =
        std::env::var("WDECK_TEST_METADATA_PROXY").map_or(wdeck_proxy::Route::default(), |url| {
            wdeck_proxy::Route::Http {
                endpoint: url.parse().expect("test proxy"),
                no_proxy: String::new(),
            }
        });
    let client = VndbClient::with_route(route);
    let results = client
        .lookup(&ApprovedQuery::new("v2002").unwrap())
        .unwrap();
    assert_eq!(results.len(), 1);
    let work = &results[0];
    assert_eq!(work.id, "v2002");
    assert!(work.title.replace(' ', "").contains("STEINS;GATE"));
    assert!(!work.developers.is_empty());
    assert!(!work.artwork(None).portrait.is_empty());
    assert!(work.artwork(None).screenshots.is_empty());
    let title = ApprovedQuery::new("STEINS;GATE").unwrap();
    let first_page = client.lookup_page(&title, 1).unwrap();
    assert!((4..=6).contains(&first_page.works.len()));
    assert!(first_page.works.iter().any(|work| work.id == "v2002"));
    assert!(first_page.more);
    let second_page = client.lookup_page(&title, 2).unwrap();
    assert!((1..=6).contains(&second_page.works.len()));
    assert!(second_page
        .works
        .iter()
        .any(|candidate| { first_page.works.iter().all(|item| item.id != candidate.id) }));
    let release = client
        .lookup(&ApprovedQuery::new("https://vndb.org/r3930").unwrap())
        .unwrap();
    let release = release.iter().find(|work| work.id == "v2002").unwrap();
    assert_eq!(release.selected_release.as_ref().unwrap().id, "r3930");
    assert!(!release.archive_developers(None).is_empty());
    let first = client.releases("v2002", 1).unwrap();
    assert!(first.more);
    let another = client.releases("v2002", 2).unwrap();
    assert_ne!(first.releases[0].id, another.releases[0].id);
}

#[test]
fn standalone_worker_rejects_broken_proxy_before_any_lookup() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("wdeck");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("proxy.json"),
        br#"{"wdeck_mode":"custom","wdeck_endpoint":"http://secret@bad:88"}"#,
    )
    .unwrap();
    let request = WorkerRequest::Lookup {
        query: "v123".into(),
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_wdeck-metadata-worker"))
        .env("XDG_CONFIG_HOME", root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&request).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(matches!(
        serde_json::from_slice::<WorkerResponse>(&output.stdout).unwrap(),
        WorkerResponse::Error {
            error: MetadataError::ProxyInvalid
        }
    ));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret"));
}
