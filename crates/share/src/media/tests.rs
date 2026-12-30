use super::*;
use std::{
    fs,
    io::{Seek, SeekFrom},
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use wdeck_storage::media::{Format, Game, Shot};

const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[derive(Default)]
struct Policy {
    changed: AtomicUsize,
    recycled: AtomicUsize,
    thumbs: AtomicUsize,
    deny: AtomicBool,
}

impl Authority for Policy {
    fn thumbnail(&self, _: &Entry, _: &Cancellation) -> Result<Vec<u8>> {
        self.thumbs.fetch_add(1, Ordering::SeqCst);
        Ok(vec![255, 216, 255, 1, 255, 217])
    }
    fn validate(&self, file: &File, _: MediaType, _: &Cancellation) -> Result<()> {
        if file.metadata()?.len() < PNG.len() as u64 {
            return Err(Failure::Invalid);
        }
        Ok(())
    }
    fn commit(&self) -> Result<()> {
        if self.deny.load(Ordering::SeqCst) {
            Err(Failure::Expired)
        } else {
            Ok(())
        }
    }
    fn changed(&self) {
        self.changed.fetch_add(1, Ordering::SeqCst);
    }
    fn trash(&self, entries: Vec<Entry>) -> Result<String> {
        self.commit()?;
        for entry in entries {
            entry.verify_selection().unwrap();
            self.recycled.fetch_add(1, Ordering::SeqCst);
        }
        Ok("已回收".into())
    }
}

fn fixture() -> (tempfile::TempDir, Library, Arc<Policy>, Media) {
    let temp = tempfile::tempdir().unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let library = Library::new(temp.path().join("gallery"), temp.path().to_owned());
    library.open_root().unwrap();
    let policy = Arc::new(Policy::default());
    let media = Media::new(library.clone(), policy.clone(), Arc::default());
    (temp, library, policy, media)
}
fn api(media: &Media, q: Value) -> Result<Value> {
    media.request(serde_json::from_value(q).unwrap())
}
fn list(media: &Media) -> Value {
    api(
        media,
        json!({"op":"list","id":if media.library.is_some(){"media"}else{"root"}}),
    )
    .unwrap()
}
fn first(page: &Value) -> &str {
    page["items"][0]["id"].as_str().unwrap()
}
fn upload(media: &Media, name: &str, mut data: &[u8]) -> String {
    let group = api(
        media,
        json!({"op":"begin","parent":"media","request":Uuid::new_v4(),"name":name,"directory":false,
            "count":1,"bytes":data.len()}),
    )
    .unwrap()["group"]
        .as_str()
        .unwrap()
        .to_owned();
    api(
        media,
        json!({"op":"manifest","group":group,"offset":0,"files":[{"path":name,"size":data.len()}]}),
    )
    .unwrap();
    api(media, json!({"op":"seal","group":group})).unwrap();
    let slot = api(media, json!({"op":"slot","group":group,"index":0})).unwrap();
    media
        .upload(
            slot["ticket"].as_str().unwrap(),
            data.len() as u64,
            &mut data,
        )
        .unwrap();
    group
}
fn finish(media: &Media, group: &str) -> Value {
    api(media, json!({"op":"finish","group":group})).unwrap()
}

#[test]
fn paired_shot_and_untrusted_copy_have_distinct_identities_and_no_private_labels() {
    let (temp, library, policy, media) = fixture();
    let source = temp.path().join("capture.png");
    fs::write(&source, PNG).unwrap();
    let job = Uuid::new_v4();
    let shot = Shot {
        captured_ms: 1_700_000_000_000,
        game: Some(Game {
            title: "Private title".into(),
            platform: None,
            game_id: None,
            installation: Some(job),
        }),
    };
    let cancel = Cancellation::default();
    let entry = library
        .prepare(&source, shot, Format::Png, &cancel)
        .unwrap()
        .commit_with_check(|| Ok(()))
        .unwrap();
    let page = list(&media);
    let json = page.to_string();
    assert!(
        !json.contains("Private") && !json.contains(&job.to_string()) && !json.contains(&entry.id)
    );
    let mut download = media.download(Resource::File, first(&page)).unwrap();
    assert!(!download.name.contains("Private"));
    let mut bytes = Vec::new();
    download.reader.read_to_end(&mut bytes).unwrap();
    assert!(entry.bytes > bytes.len() as u64);
    assert_eq!(page["items"][0]["size"], bytes.len());
    let group = upload(&media, &format!("wDeck-{}.png", entry.id), &bytes);
    assert_eq!(list(&media)["items"].as_array().unwrap().len(), 1);
    assert_eq!(finish(&media, &group)["state"], "done");
    assert_eq!(finish(&media, &group)["state"], "done");
    assert_eq!(policy.changed.load(Ordering::SeqCst), 1);
    let entries = library.scan(&cancel).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|e| e.matches(&entry)));
    let foreign = entries.iter().find(|e| e.id != entry.id).unwrap();
    assert!(foreign.title.starts_with("upload-"));
    assert_eq!(
        foreign.open().unwrap().metadata().unwrap().mode() & 0o111,
        0
    );
    let edit = json!({"op":"edit","action":"trash","request":Uuid::new_v4(),"ids":[first(&page)]});
    assert_eq!(
        api(&media, edit.clone()).unwrap(),
        api(&media, edit).unwrap()
    );
    assert_eq!(policy.recycled.load(Ordering::SeqCst), 1);
    assert_eq!(policy.changed.load(Ordering::SeqCst), 2);
    let package = temp
        .path()
        .join("gallery")
        .join(format!("wDeck-{}", entry.id));
    let held = temp.path().join("held");
    fs::rename(&package, &held).unwrap();
    assert!(download.reader.rewind().is_err());
    fs::rename(&held, &package).unwrap();
    assert!(media.download(Resource::File, first(&page)).is_err());
}

#[test]
fn selected_versions_reject_replacements_cached_thumbnails_and_partial_zip() {
    let (temp, library, policy, media) = fixture();
    let root = temp.path().join("gallery");
    let path = root.join("private.png");
    fs::write(&path, PNG).unwrap();
    let selected = Media::selection(
        library.scan(&Cancellation::default()).unwrap(),
        policy.clone(),
    )
    .unwrap();
    fs::write(root.join("hidden.mp4"), b"0000ftypmp42").unwrap();
    let page = list(&selected);
    assert_eq!(page["area"], "selection");
    assert_eq!(page["actions"], json!([]));
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let id = first(&page);
    let full = list(&media);
    assert_eq!(full["items"].as_array().unwrap().len(), 2);
    assert!(full["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["kind"] == "video"));
    assert!(selected.download(Resource::File, first(&full)).is_err());
    assert!(api(&selected, json!({"op":"list","id":"media"})).is_err());
    assert!(api(
        &selected,
        json!({"op":"edit","action":"trash","request":Uuid::new_v4(),"ids":[id]})
    )
    .is_err());
    assert!(api(&selected,json!({"op":"begin","parent":"root","request":Uuid::new_v4(),"name":"a.png","directory":false,"count":1,"bytes":10})).is_err());
    let mut preview = selected.download(Resource::Preview, id).unwrap();
    assert_eq!(preview.content, Some(MediaType::Png));
    preview.reader.seek(SeekFrom::Start(3)).unwrap();
    let mut buf = [0; 4];
    preview.reader.read_exact(&mut buf).unwrap();
    assert_eq!(buf, PNG[3..7]);
    let mut cached = selected.download(Resource::Thumb, id).unwrap();
    selected.download(Resource::Thumb, id).unwrap();
    assert_eq!(policy.thumbs.load(Ordering::SeqCst), 1);
    let ticket = api(&selected, json!({"op":"zip","ids":[],"all":true})).unwrap();
    let archive = selected
        .archive(ticket["ticket"].as_str().unwrap())
        .unwrap();
    fs::rename(&path, temp.path().join("original")).unwrap();
    fs::write(&path, PNG).unwrap();
    assert!(archive.write(&mut Vec::new()).is_err());
    assert!(preview.reader.read(&mut buf).is_err());
    assert!(cached.reader.read(&mut buf).is_err());
    for kind in [Resource::File, Resource::Preview, Resource::Thumb] {
        assert!(selected.download(kind, id).is_err());
    }
    let stale = list(&selected);
    assert_eq!(first(&stale), id);
    assert_eq!(stale["items"][0]["actions"], json!([]));
    assert_ne!(stale["items"][0]["note"], Value::Null);
}

#[test]
fn zip_all_pages_is_not_limited_by_recycle_batch() {
    let (temp, library, policy, media) = fixture();
    let root = temp.path().join("gallery");
    for i in 0..=MAX_BATCH {
        fs::write(root.join(format!("pic{i}.png")), PNG).unwrap();
    }
    let entries = library.scan(&Cancellation::default()).unwrap();
    let selected = Media::selection(entries, policy).unwrap();
    let first_page = list(&selected);
    let second = api(
        &selected,
        json!({"op":"list","id":"root","cursor":first_page["next"]}),
    )
    .unwrap();
    assert_ne!(first(&first_page), first(&second));
    let zip = json!({"op":"zip","ids":[],"all":true});
    assert!(api(&media, zip.clone()).is_err());
    let ticket = api(&selected, zip).unwrap();
    let mut bytes = Vec::new();
    selected
        .archive(ticket["ticket"].as_str().unwrap())
        .unwrap()
        .write(&mut bytes)
        .unwrap();
    assert_eq!(
        bytes.windows(4).filter(|w| *w == b"PK\x01\x02").count(),
        MAX_BATCH + 1
    );
    let cursor = list(&media)["next"].clone();
    fs::write(root.join("more.png"), PNG).unwrap();
    list(&media);
    assert!(api(&media, json!({"op":"list","id":"media","cursor":cursor})).is_err());
}

#[test]
fn validated_single_file_only_revoke_stops_streams_and_discards_rooms() {
    let (temp, library, policy, media) = fixture();
    let root = temp.path().join("gallery");
    fs::write(root.join("photo.png"), PNG).unwrap();
    let page = list(&media);
    let mut original = media.download(Resource::File, first(&page)).unwrap();
    for (name, data) in [("false.mp4", PNG), ("invalid.png", &PNG[..8])] {
        let group = upload(&media, name, data);
        assert_eq!(finish(&media, &group)["state"], "failed");
    }
    policy.deny.store(true, Ordering::SeqCst);
    let group = upload(&media, "photo.png", PNG);
    assert_eq!(finish(&media, &group)["state"], "failed");
    let active = upload(&media, "photo.png", PNG);
    media.revoke();
    media.sweep();
    assert!(api(&media, json!({"op":"finish","group":active})).is_err());
    assert!(original.reader.rewind().is_err());
    assert_eq!(policy.changed.load(Ordering::SeqCst), 0);
    assert_eq!(library.scan(&Cancellation::default()).unwrap().len(), 1);
    assert_eq!(
        fs::read_dir(root.join(".wdeck-staging")).unwrap().count(),
        0
    );
}

#[test]
fn stream_pins_only_one_version_and_never_follows_a_new_file() {
    let (temp, _, _, media) = fixture();
    let root = temp.path().join("gallery");
    let path = root.join("video.mp4");
    fs::write(&path, b"0000ftypmp42payload").unwrap();
    let page = list(&media);
    let id = first(&page);
    let mut preview = media.download(Resource::Preview, id).unwrap();
    assert_eq!(preview.content, Some(MediaType::Mp4));
    let mut buf = [0; 4];
    preview.reader.read_exact(&mut buf).unwrap();
    fs::write(root.join("unrelated.png"), PNG).unwrap();
    preview.reader.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ftyp");
    fs::rename(&path, temp.path().join("old")).unwrap();
    fs::write(&path, b"0000ftypmp42changed").unwrap();
    assert!(preview.reader.read(&mut buf).is_err());
    assert!(media.download(Resource::File, id).is_err());
    list(&media);
    assert!(media.download(Resource::File, id).is_err());
}
