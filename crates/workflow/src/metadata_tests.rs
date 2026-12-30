use super::*;
use wdeck_metadata::{
    CachedImage, ImageCandidate, ImageKind, MatchBasis, Release, ReleasePage, ReleaseWork,
    WorkCandidate, WorkPage,
};

struct Fixture {
    workflow: Workflow,
    db: Connection,
    key: String,
    requests: Receiver<(String, u64, Action)>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        let mut workflow = Workflow::open(&db, "/library".into(), "/cache".into())?;
        let (sender, requests) = unbounded();
        workflow.test_metadata_requests = Some(sender);
        let key = shown_task(workflow.add_from(
            &db,
            PickedPath {
                entry_hint: None,
                path: "/fixtures/星の記憶　简体中文版/setup.exe".into(),
                directory: false,
            },
        )?);
        workflow.transition(&db, &key, Step::Metadata)?;
        Ok(Self {
            workflow,
            db,
            key,
            requests,
        })
    }

    fn field(&mut self, field: &str, value: &str) -> Result<()> {
        let page = self.page();
        assert!(page.accepts(page.revision, field, value), "{field}");
        self.workflow.field(
            &self.db,
            &self.key,
            page.revision,
            field,
            value.into(),
            |_, _, _| unreachable!("fixture does not publish"),
        )?;
        Ok(())
    }

    fn page(&self) -> Page {
        self.workflow.page(&self.key).unwrap()
    }

    fn no_request(&self) {
        assert!(self.requests.try_recv().is_err());
    }

    fn request(&self) -> (u64, Action) {
        let (key, token, action) = self.requests.try_recv().unwrap();
        assert_eq!(key, self.key);
        (token, action)
    }

    fn reply(&mut self, token: u64, result: Result<Metadata>) -> Result<()> {
        self.reply_for(&self.key.clone(), token, result)
    }

    fn reply_for(&mut self, key: &str, token: u64, result: Result<Metadata>) -> Result<()> {
        self.workflow.handle(
            &self.db,
            WorkerEvent {
                key: key.into(),
                completion: Completion::Metadata(token, result, None),
            },
            |_, _, _| unreachable!("fixture does not publish"),
        )?;
        Ok(())
    }
}

#[test]
fn metadata_transport_feedback_expires_with_the_business_request() -> Result<()> {
    for stale in [false, true] {
        let mut f = Fixture::new()?;
        f.workflow.task(&f.key)?.editor.native_steam = Some(2492660);
        f.field("tab-prev", "")?;
        f.field("tab-prev", "")?;
        f.field("library-assets", "")?;
        let (token, _) = f.request();
        if stale {
            f.workflow
                .network_epoch
                .fetch_add(2, std::sync::atomic::Ordering::AcqRel);
        }
        let mut receipt = |token| {
            f.workflow.handle(
                &f.db,
                WorkerEvent {
                    key: f.key.clone(),
                    completion: Completion::Metadata(
                        token,
                        Err(wdeck_metadata::MetadataError::NetworkUnavailable.into()),
                        Some(("proxy.test:3128".into(), false)),
                    ),
                },
                |_, _, _| unreachable!(),
            )
        };
        assert!(receipt(token + 1)?.is_empty());
        let returned = receipt(token)?;
        if stale {
            assert!(returned.is_empty());
        } else {
            assert!(matches!(returned.as_slice(),
                [Outcome::ProxyEvidence(endpoint, false)] if endpoint == "proxy.test:3128"));
        }
        assert!(receipt(token)?.is_empty());
    }
    Ok(())
}

#[test]
fn network_epoch_rejects_late_lookup_even_after_returning_to_original_network() -> Result<()> {
    let mut f = Fixture::new()?;
    f.workflow.task(&f.key)?.editor.native_steam = Some(2492660);
    f.field("tab-prev", "")?;
    f.field("tab-prev", "")?;
    f.field("library-assets", "")?;
    let (token, _) = f.request();
    // The worker reply may be dequeued before the network notification.
    f.workflow
        .network_epoch
        .fetch_add(2, std::sync::atomic::Ordering::AcqRel);
    f.reply(
        token,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![work(9, vec![])],
                more: false,
            },
        )),
    )?;
    let t = f.workflow.task(&f.key)?;
    assert!(t.pending_meta.is_none() && t.work.is_none());
    assert!(t.message.contains("网络已变化"));
    f.field("library-assets", "")?;
    assert_ne!(f.request().0, token);
    Ok(())
}

#[test]
fn steam_library_images_require_an_explicit_request_and_never_bind_metadata() -> Result<()> {
    let mut f = Fixture::new()?;
    let t = f.workflow.task(&f.key)?;
    t.editor.native_steam = Some(2492660);
    t.query = "2048".into();
    f.field("tab-prev", "")?;
    f.field("tab-prev", "")?;
    f.no_request();
    f.field("library-assets", "")?;
    let (token, action) = f.request();
    assert!(matches!(action,Action::Lookup(q,1) if q.text()=="steamcmd:2492660"));
    let candidate = ImageCandidate {
        id: "steamcmd:2492660:5148b10f26f7629a0ca35ba26138e9fa205a7469d24dc988bc01fe261cc70fc6"
            .into(),
        url: "https://shared.steamstatic.com/store_item_assets/steam/apps/2492660/logo_2x.png"
            .into(),
        kind: ImageKind::Logo,
        work_id: Some("steamcmd:2492660".into()),
        ..image(17, Visibility::Unknown)
    };
    let mut w = work(4, vec![candidate.clone()]);
    w.id = "steamcmd:2492660".into();
    w.matched_by = MatchBasis::ExplicitWorkId;
    f.reply(
        token,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![w],
                more: false,
            },
        )),
    )?;
    let (token, action) = f.request();
    assert!(matches!(action,Action::Vndb(_,ref i,false,_) if i==&candidate));
    f.reply(token, Ok(image_reply(Slot::Cover, &candidate)))?;
    f.field("picture-0", "")?;
    f.field("as-logo", "")?;
    f.field("remove-library-assets", "")?;
    assert!(f.page().field("picture-0").is_none());
    let t = f.workflow.task(&f.key)?;
    assert!(t.details.sources.is_empty() && t.editor.other.is_empty() && t.work.is_none());
    assert!(!t.art.logo.is_empty());
    f.no_request();
    f.field("tab-next", "")?;
    f.field("tab-next", "")?;
    f.field("query", "620")?;
    f.field("source-steam", "")?;
    f.field("library-assets", "")?;
    assert!(matches!(f.request().1,Action::Lookup(q,1) if q.text()=="steamcmd:620"));
    Ok(())
}

#[test]
fn stale_metadata_cannot_complete_a_pending_import_save() -> Result<()> {
    let mut f = Fixture::new()?;
    let task = f.workflow.task(&f.key)?;
    task.editor.frozen = true;
    f.workflow.saving.insert(f.key.clone(), (4, None));
    f.workflow.metadata_workers.insert(f.key.clone(), 3);
    let private_error = || anyhow!("private data from an image helper");
    for completion in [
        Completion::Submission(2, Err(private_error())),
        Completion::Metadata(3, Ok(Metadata::Committed(vec![String::new(); 4])), None),
    ] {
        let result = f.workflow.handle(
            &f.db,
            WorkerEvent {
                key: f.key.clone(),
                completion,
            },
            |_, _, _| unreachable!(),
        )?;
        assert!(result.is_empty() && f.workflow.submitting(&f.key));
    }
    let failure = f.workflow.handle(
        &f.db,
        WorkerEvent {
            key: f.key.clone(),
            completion: Completion::Submission(4, Err(private_error())),
        },
        |_, _, _| unreachable!(),
    )?;
    assert!(matches!(failure.as_slice(), [Outcome::Inform(_)]));
    assert!(!f.workflow.submitting(&f.key));
    assert!(!serde_json::to_string(&f.page())?.contains("private data"));
    Ok(())
}

fn work(number: u32, images: Vec<ImageCandidate>) -> WorkCandidate {
    WorkCandidate {
        id: format!("v{number}"),
        title: "星の記憶".into(),
        titles: Vec::new(),
        aliases: Vec::new(),
        original_language: "ja".into(),
        released: Some(format!("200{number}-01-01")),
        platforms: Vec::new(),
        developers: Vec::new(),
        matched_by: MatchBasis::Title,
        selected_release: None,
        images,
    }
}

fn image(number: u32, visibility: Visibility) -> ImageCandidate {
    let kind = if visibility == Visibility::Spoiler {
        ImageKind::Screenshot
    } else {
        ImageKind::WorkCover
    };
    let prefix = if kind == ImageKind::Screenshot {
        "sf"
    } else {
        "cv"
    };
    ImageCandidate {
        id: format!("{prefix}{number}"),
        url: format!(
            "https://t.vndb.org/{prefix}/{:02}/{number}.jpg",
            number % 100
        ),
        width: 400,
        height: 900 - number,
        kind,
        work_id: Some("v4".into()),
        release_id: None,
        languages: None,
        photo: false,
        sexual: Some(if visibility == Visibility::Sensitive {
            0.2
        } else {
            0.0
        }),
        violence: Some(0.0),
        votes: (visibility != Visibility::Unknown).then_some(10),
    }
}

fn image_reply(slot: Slot, candidate: &ImageCandidate) -> Metadata {
    Metadata::Artwork(
        slot,
        CachedImage {
            digest: "fixture".into(),
            source: candidate.source(),
            width: candidate.width,
            height: candidate.height,
            original: format!("/cache/{}/original.png", candidate.id).into(),
            thumbnail: format!("/cache/{}/preview.png", candidate.id).into(),
        },
    )
}

fn release(number: u32, work_id: &str, mut images: Vec<ImageCandidate>) -> Release {
    let id = format!("r{number}");
    for candidate in &mut images {
        candidate.kind = ImageKind::DigitalCover;
        candidate.work_id = Some(work_id.into());
        candidate.release_id = Some(id.clone());
    }
    Release {
        id,
        title: "发行版".into(),
        alttitle: None,
        released: "2024-01-01".into(),
        platforms: Vec::new(),
        languages: Vec::new(),
        vns: vec![ReleaseWork {
            id: work_id.into(),
            rtype: "complete".into(),
        }],
        official: true,
        patch: false,
        producers: Vec::new(),
        images,
    }
}

#[test]
fn gallery_loads_vndb_editions_from_bound_import_and_continues_after_a_missing_cover() -> Result<()>
{
    let mut fixture = Fixture::new()?;
    let source = tempfile::tempdir()?;
    let local = source.path().join("game.exe");
    let library = source.path().join("library");
    std::fs::create_dir(&library)?;
    std::fs::write(&local, b"fixture")?;
    let task = fixture.workflow.task(&fixture.key)?;
    let plan = ImportPlan {
        source: local,
        mode: ImportMode::Copy,
        library_root: library,
        destination: None,
    };
    task.mode = Some(ImportMode::Copy);
    task.prepared = Some(std::sync::Arc::new(storage::create_idempotent(
        &fixture.db,
        task.id,
        &plan,
    )?));
    task.step = Step::Preparing;
    task.details.sources.insert("vndb".into(), "v62721".into());
    fixture.field("tab-prev", "")?;
    fixture.field("tab-prev", "")?;
    fixture.field("reload-vndb", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(query, 1) if query.text() == "v62721"));
    let cover = |id: u32| ImageCandidate {
        id: format!("cv{id}"),
        url: format!("https://t.vndb.org/cv/{:02}/{id}.jpg", id % 100),
        work_id: Some("v62721".into()),
        ..image(10, Visibility::Unknown)
    };
    let original = cover(128609);
    let newer = cover(136197);
    fixture.reply(
        token,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![work(62721, vec![original.clone()])],
                more: false,
            },
        )),
    )?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Vndb(_, candidate, false, _) if candidate == original));
    fixture.reply(token, Ok(image_reply(Slot::Cover, &original)))?;

    fixture.field("releases", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Releases(id, 1) if id == "v62721"));
    assert!(fixture.page().field("releases").unwrap().disabled);
    fixture.reply(
        token + 1,
        Ok(Metadata::Releases(
            1,
            ReleasePage {
                releases: Vec::new(),
                more: false,
            },
        )),
    )?;
    assert!(fixture.page().field("releases").unwrap().disabled);
    fixture.reply(
        token,
        Ok(Metadata::Releases(
            1,
            ReleasePage {
                releases: vec![
                    release(149759, "v62721", vec![newer.clone()]),
                    release(150049, "v62721", vec![original.clone()]),
                    release(160001, "v1", vec![cover(99999)]),
                ],
                more: true,
            },
        )),
    )?;
    let (token, next) = fixture.request();
    assert!(
        matches!(next, Action::Vndb(_, candidate, false, _) if candidate.id == newer.id
        && candidate.release_id.as_deref() == Some("r149759"))
    );
    fixture.reply(
        token,
        Err(wdeck_metadata::MetadataError::ProviderResponseInvalid.into()),
    )?;
    fixture.no_request();
    assert!(fixture.page().field("picture-2").is_none());
    fixture.field("more-releases", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Releases(id, 2) if id == "v62721"));
    let later = cover(140000);
    fixture.reply(
        token,
        Ok(Metadata::Releases(
            2,
            ReleasePage {
                releases: vec![release(160002, "v62721", vec![later.clone()])],
                more: false,
            },
        )),
    )?;
    let (token, next) = fixture.request();
    let Action::Vndb(_, candidate, false, _) = next else {
        panic!("later cover not scheduled")
    };
    assert_eq!(candidate.id, later.id);
    fixture.reply(token, Ok(image_reply(Slot::Cover, &candidate)))?;
    fixture.no_request();
    assert_eq!(fixture.workflow.tasks[&fixture.key].step, Step::Preparing);
    Ok(())
}

#[test]
fn invalid_cover_skips_to_the_next_unrated_candidate_then_allows_retry() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let first = image(10, Visibility::Unknown);
    let second = image(11, Visibility::Unknown);
    fixture
        .workflow
        .task(&fixture.key)?
        .match_work(work(4, vec![first.clone(), second.clone()]));
    fixture.field("tab-prev", "")?;
    fixture.field("tab-prev", "")?;
    let (token, request) = fixture.request();
    assert!(matches!(request, Action::Vndb(_, candidate, false, _) if candidate == first));
    fixture.reply(
        token,
        Err(wdeck_metadata::MetadataError::InvalidImage.into()),
    )?;
    let (token, request) = fixture.request();
    assert!(matches!(request, Action::Vndb(_, candidate, false, _) if candidate == second));
    fixture.reply(token, Ok(image_reply(Slot::Cover, &second)))?;
    fixture.no_request();
    assert!(fixture
        .page()
        .field("picture-0")
        .unwrap()
        .detail
        .contains("重试"));
    fixture.field("picture-0", "")?;
    assert!(
        matches!(fixture.request().1, Action::Vndb(_, candidate, false, _) if candidate == first)
    );
    Ok(())
}

#[test]
fn refreshing_releases_resets_gallery_and_upgraded_rating_hides_cached_thumbnail() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let unknown = image(10, Visibility::Unknown);
    let mut pictures = vec![unknown.clone()];
    pictures.extend((11..22).map(|id| image(id, Visibility::Sensitive)));
    fixture
        .workflow
        .task(&fixture.key)?
        .match_work(work(4, pictures));
    fixture.field("tab-prev", "")?;
    fixture.field("tab-prev", "")?;
    let (token, request) = fixture.request();
    assert!(matches!(request, Action::Vndb(_, candidate, false, _) if candidate == unknown));
    fixture.reply(token, Ok(image_reply(Slot::Cover, &unknown)))?;
    fixture.field("next-vndb", "")?;
    fixture.field("releases", "")?;
    let (token, _) = fixture.request();
    let stronger = ImageCandidate {
        sexual: Some(0.4),
        violence: None,
        ..unknown
    };
    fixture.reply(
        token,
        Ok(Metadata::Releases(
            1,
            ReleasePage {
                releases: vec![release(9, "v4", vec![stronger])],
                more: false,
            },
        )),
    )?;
    fixture.no_request();
    assert!(fixture.page().field("prev-vndb").unwrap().disabled);
    assert!(fixture
        .page()
        .field("picture-0")
        .unwrap()
        .detail
        .contains("敏感"));
    fixture.field("picture-0", "")?;
    assert!(fixture.page().field("reveal-preview").is_some());
    fixture.no_request();
    Ok(())
}

#[test]
fn local_candidate_requires_query_action_and_fourth_work_is_selectable() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let directory = "星の記憶 简体中文版";
    fixture.field("source-local", "")?;
    assert!(fixture
        .page()
        .fields
        .iter()
        .any(|field| field.label == directory));
    fixture.no_request();
    fixture.field("term-0", "")?;
    fixture.field("source-vndb", "")?;
    fixture.no_request();
    fixture.field("search-vndb", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(query, 1) if query.text() == "星の記憶 简体中文版"));
    fixture.reply(
        token,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: (1..=6).map(|number| work(number, Vec::new())).collect(),
                more: true,
            },
        )),
    )?;
    fixture.field("tab-next", "")?;
    fixture.field("name", "原有手填标题")?;
    fixture.field("maker", "原有手填制作组")?;
    fixture.field("tab-prev", "")?;
    fixture.workflow.task(&fixture.key)?.art.cover = "/cache/authorized.png".into();
    fixture.field("work-3", "")?;
    let t = &fixture.workflow.tasks[&fixture.key];
    assert_eq!(t.name, "原有手填标题");
    assert_eq!(t.maker, "原有手填制作组");
    assert_eq!(t.work.as_ref().unwrap().id, "v4");
    assert!(t.details.sources.is_empty());
    assert_eq!(t.art.cover, "/cache/authorized.png");
    fixture.field("chosen-vndb", "")?;
    fixture.field("bind-vndb", "")?;
    fixture.field("tab-next", "")?;
    fixture.field("pick-name", "")?;
    fixture.field("value-0", "")?;
    assert_eq!(fixture.workflow.tasks[&fixture.key].name, "星の記憶");
    fixture.field("tab-prev", "")?;
    fixture.field("chosen-vndb", "")?;
    fixture.field("undo-fields", "")?;
    assert_eq!(fixture.workflow.tasks[&fixture.key].name, "原有手填标题");
    fixture.field("chosen-vndb", "")?;
    fixture.field("remove-vndb", "")?;
    assert!(fixture.workflow.tasks[&fixture.key].work.is_none());
    fixture.field("search-vndb", "")?;
    let (retry, _) = fixture.request();
    fixture.reply(
        retry,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![work(4, vec![])],
                more: true,
            },
        )),
    )?;
    assert_eq!(
        fixture.workflow.tasks[&fixture.key].details.sources["vndb"],
        "v4"
    );
    fixture.field("works-next", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(_, 2)));
    fixture.field("query", "自訂資料、てすと！")?;
    fixture.reply(
        token,
        Ok(Metadata::Works(
            2,
            WorkPage {
                works: vec![work(7, Vec::new())],
                more: false,
            },
        )),
    )?;
    assert_eq!(
        fixture.workflow.tasks[&fixture.key]
            .current_results()
            .unwrap()
            .works[0]
            .id,
        "v4"
    );
    assert!(fixture.page().field("work-0").unwrap().disabled);
    assert!(fixture.page().field("prior-query").is_some());

    fixture.field("query", "https://vndb.org/r812/?from=fixture")?;
    fixture.field("search-vndb", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(query, 1) if query.text() == "r812"));
    fixture.reply(
        token,
        Err(wdeck_metadata::MetadataError::NetworkUnavailable.into()),
    )?;
    fixture.field("tab-next", "")?;
    fixture.field("name", "手工填写・星の物語！")?;
    assert_eq!(
        fixture.workflow.tasks[&fixture.key].name,
        "手工填写・星の物語！"
    );
    fixture.no_request();
    Ok(())
}

#[test]
fn metadata_dropdowns_preserve_progress_and_keep_manual_management() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut w = work(2, vec![]);
    w.aliases = vec!["别名一".into(), "别名二".into()];
    f.workflow.task(&f.key)?.match_work(w);
    f.field("step-1", "")?;
    let old = f.page();
    f.workflow.task(&f.key)?.bump();
    let next = f.page();
    for key in ["category", "name", "released", "aliases"] {
        assert!(old.preserves_edit(&next, key), "{key}");
    }
    f.field("pick-aliases", "")?;
    f.field("value-1", "")?;
    assert!(!next.preserves_edit(&f.page(), "aliases"));
    f.field("pick-aliases", "")?;
    f.field("value-1", "")?;
    assert_eq!(
        f.workflow.tasks[&f.key].details.aliases,
        ["别名一", "别名二"]
    );
    f.field("pick-aliases", "")?;
    f.field("drop-alias-0", "")?;
    f.field("back", "")?;
    f.field("aliases", "别名二 / 手动 / 手动")?;
    assert_eq!(f.workflow.tasks[&f.key].details.aliases, ["别名二", "手动"]);
    f.field("pick-released", "")?;
    f.field("value-0", "")?;
    assert_eq!(f.workflow.tasks[&f.key].details.released, "2002-01-01");
    Ok(())
}

#[test]
fn import_preview_omits_empty_metadata_and_confirmation_keeps_install_details() -> Result<()> {
    let mut f = Fixture::new()?;
    f.field("step-1", "")?;
    let fields = f.page();
    let title = fields.field("name").unwrap();
    assert!(title.details.is_empty());
    assert!(fields.accepts(fields.revision, "name", "手工标题"));
    assert!(fields.candidate_action(&fields.field("maker").unwrap().details));
    assert!(matches!(
        fields.field("category").unwrap().control,
        wdeck_protocol::Control::Choice { .. }
    ));
    assert!(fields.field("category").unwrap().details.is_empty());
    f.field("name", "手工标题")?;
    f.field("step-3", "")?;
    let preview = f.page();
    assert_eq!(preview.game_preview.unwrap().title, "手工标题");
    for key in [
        "aliases",
        "makers",
        "released",
        "art-cover",
        "art-hero",
        "art-logo",
        "art-icon",
    ] {
        assert!(!preview.fields.iter().any(|f| f.key == key), "{key}");
    }
    f.field("step-1", "")?;
    f.field("released", "2024")?;
    f.field("step-3", "")?;
    assert_eq!(f.page().field("released").unwrap().value, "2024");

    let task = f.workflow.task(&f.key)?;
    task.mode = Some(ImportMode::Copy);
    task.entry = Some("setup.exe".into());
    f.workflow.transition(&f.db, &f.key, Step::Confirm)?;
    let confirmation = f.page();
    assert_eq!(confirmation.field("final-name").unwrap().value, "手工标题");
    assert!(confirmation.field("target-0").is_some());
    assert!(confirmation.field("entry-final-0").is_some());
    assert!(confirmation.accepts(confirmation.revision, "confirm", ""));
    Ok(())
}

#[test]
fn parked_gallery_waits_for_actual_resume_before_requesting_more_images() -> Result<()> {
    let mut f = Fixture::new()?;
    f.workflow.task(&f.key)?.match_work(work(
        4,
        vec![
            image(10, Visibility::Unknown),
            image(11, Visibility::Unknown),
        ],
    ));
    f.field("tab-prev", "")?;
    f.field("tab-prev", "")?;
    let (token, Action::Vndb(_, first, false, _)) = f.request() else {
        panic!("first preview")
    };
    assert!(matches!(
        f.workflow.back(&f.db, &f.key)?.as_slice(),
        [Outcome::Dismiss(_)]
    ));
    f.reply(token, Ok(image_reply(Slot::Cover, &first)))?;
    f.no_request();
    f.workflow.resume_gallery(&f.key)?;
    assert!(matches!(f.request().1,Action::Vndb(_,next,false,_) if next!=first));
    f.workflow.resume_gallery(&f.key)?;
    f.no_request();
    Ok(())
}

#[test]
fn gallery_timeout_leaves_local_actions_available_until_explicit_retry() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.workflow.task(&fixture.key)?.match_work(work(
        4,
        vec![
            image(10, Visibility::Visible),
            image(11, Visibility::Visible),
        ],
    ));
    fixture.field("tab-prev", "")?;
    fixture.field("tab-prev", "")?;
    let (token, action) = fixture.request();
    let Action::Vndb(_, first, false, _) = action else {
        panic!("auto preview")
    };
    fixture.reply(token, Err(wdeck_metadata::MetadataError::TimedOut.into()))?;
    fixture.no_request();
    let page = fixture.page();
    assert!(page.error.contains("图片下载超时"));
    assert!(page.accepts(page.revision, "local-cover", ""));
    fixture.field("picture-0", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Vndb(_, ref image, false, _) if image == &first));
    fixture.reply(token, Ok(image_reply(Slot::Cover, &first)))?;
    assert!(fixture.page().field("as-cover").is_some());
    fixture.field("as-cover", "")?;
    assert!(matches!(fixture.request().1, Action::Vndb(_, ref image, false, _) if image != &first));
    Ok(())
}

#[test]
fn hidden_candidates_require_individual_consents_and_preview_remains_reversible() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let sensitive = image(10, Visibility::Sensitive);
    let unknown = image(11, Visibility::Unknown);
    let screenshot = image(12, Visibility::Spoiler);
    fixture.workflow.task(&fixture.key)?.match_work(work(
        4,
        vec![sensitive.clone(), unknown.clone(), screenshot],
    ));
    fixture.field("tab-prev", "")?;
    fixture.field("tab-prev", "")?;
    assert!(fixture.page().field("picture-2").is_none());
    let (token, action) = fixture.request();
    assert!(
        matches!(action, Action::Vndb(Slot::Cover, candidate, false, _) if candidate == unknown)
    );
    fixture.reply(token, Ok(image_reply(Slot::Cover, &unknown)))?;
    fixture.no_request();
    fixture.field("picture-0", "")?;
    assert!(fixture.page().field("as-cover").is_some());
    assert!(fixture.page().field("reveal-preview").is_none());
    fixture.field("back", "")?;
    fixture.field("picture-1", "")?;
    assert!(fixture.page().field("reveal-preview").is_some());
    assert!(fixture.page().field("tab-prev").is_none());
    fixture.field("reveal-cancel", "")?;
    assert!(fixture.workflow.tasks[&fixture.key]
        .editor
        .loading
        .is_none());
    fixture.no_request();
    fixture.field("picture-1", "")?;
    fixture.field("reveal-preview", "")?;
    let (token, action) = fixture.request();
    let Action::Vndb(_, candidate, true, _) = action else {
        panic!("consent was not scoped")
    };
    fixture.reply(token + 1, Ok(image_reply(Slot::Cover, &candidate)))?;
    assert!(fixture.workflow.tasks[&fixture.key].preview.is_none());
    fixture.reply(token, Ok(image_reply(Slot::Cover, &candidate)))?;
    assert!(fixture.page().field("as-cover").is_some());
    fixture.field("as-cover", "")?;
    fixture.field("picture-1", "")?;
    fixture.no_request();
    fixture.field("as-hero", "")?;
    let art = &fixture.workflow.tasks[&fixture.key].art;
    assert!(!art.cover.is_empty());
    assert_eq!(art.cover, art.hero);
    for key in ["as-logo", "as-icon"] {
        fixture.field("picture-1", "")?;
        fixture.field(key, "")?;
    }
    let art = &fixture.workflow.tasks[&fixture.key].art;
    assert_eq!(art.cover, art.logo);
    assert_eq!(art.cover, art.icon);
    fixture.field("picture-1", "")?;
    fixture.field("unset-hero", "")?;
    assert!(fixture.workflow.tasks[&fixture.key].art.hero.is_empty());
    assert!(!fixture.workflow.tasks[&fixture.key].art.cover.is_empty());
    fixture.field("step-3", "")?;
    assert!(fixture.page().game_preview.unwrap().art.hero.is_empty());
    fixture.field("step-2", "")?;
    fixture.field("undo-art", "")?;
    assert!(!fixture.workflow.tasks[&fixture.key].art.hero.is_empty());
    let before = fixture.workflow.tasks[&fixture.key].art.clone();
    let origins = fixture.workflow.tasks[&fixture.key]
        .details
        .provenance
        .clone();
    fixture.field("picture-1", "")?;
    fixture.field("unset-all", "")?;
    assert!(
        fixture.workflow.tasks[&fixture.key].art.cover.is_empty()
            && fixture.workflow.tasks[&fixture.key].art.hero.is_empty()
    );
    fixture.field("undo-art", "")?;
    assert_eq!(fixture.workflow.tasks[&fixture.key].art, before);
    assert_eq!(
        fixture.workflow.tasks[&fixture.key].details.provenance,
        origins
    );
    let data: String = fixture.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key=?",
        [&fixture.key],
        |r| r.get(0),
    )?;
    assert!(!data.contains("preview.png") && !data.contains("t.vndb.org"));
    Ok(())
}

#[test]
fn lookup_page_one_failed_return_retains_page_two_until_retry_succeeds() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.field("search-vndb", "")?;
    for (page, first, more) in [(1, 1, true), (2, 7, false)] {
        let (token, action) = fixture.request();
        assert!(matches!(action, Action::Lookup(_, requested) if requested == page));
        fixture.reply(
            token,
            Ok(Metadata::Works(
                page,
                WorkPage {
                    works: vec![work(first, Vec::new())],
                    more,
                },
            )),
        )?;
        if more {
            fixture.field("works-next", "")?;
        }
    }
    fixture.field("works-prev", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(_, 1)));
    fixture.reply(
        token,
        Err(wdeck_metadata::MetadataError::NetworkUnavailable.into()),
    )?;
    let task = &fixture.workflow.tasks[&fixture.key];
    assert_eq!(task.current_results().unwrap().page, 2);
    assert_eq!(task.current_results().unwrap().works[0].id, "v7");
    fixture.field("works-prev", "")?;
    let (token, _) = fixture.request();
    fixture.reply(
        token,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![work(1, Vec::new())],
                more: true,
            },
        )),
    )?;
    assert_eq!(
        fixture.workflow.tasks[&fixture.key]
            .current_results()
            .unwrap()
            .works[0]
            .id,
        "v1"
    );
    assert!(fixture.page().field("works-next").is_some());
    Ok(())
}

#[test]
fn a_blocked_metadata_worker_stays_with_its_original_task() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.field("search-vndb", "")?;
    let (blocked, _) = fixture.request();
    let assert_blocked = |fixture: &mut Fixture| -> Result<()> {
        let page = fixture.page();
        assert!(page.field("search-vndb").unwrap().disabled);
        assert!(page.field("query-id").is_none());
        fixture.workflow.field(
            &fixture.db,
            &fixture.key,
            page.revision,
            "search-vndb",
            String::new(),
            |_, _, _| unreachable!(),
        )?;
        fixture.no_request();
        Ok(())
    };
    for index in 0..12 {
        fixture.field("query", &format!("更正 {index}"))?;
        assert_blocked(&mut fixture)?;
    }
    fixture
        .workflow
        .transition(&fixture.db, &fixture.key, Step::Source)?;
    fixture.workflow.cancel(&fixture.db, &fixture.key)?;
    assert!(fixture.workflow.busy());
    assert!(fixture.workflow.page(&fixture.key).is_none());
    let next = shown_task(fixture.workflow.add(&fixture.db)?);
    let old = std::mem::replace(&mut fixture.key, next);
    fixture
        .workflow
        .transition(&fixture.db, &fixture.key, Step::Metadata)?;
    fixture.field("query", "新草稿")?;
    fixture.field("search-vndb", "")?;
    let (later, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(query, 1) if query.text() == "新草稿"));
    assert_ne!(blocked, later);
    assert_blocked(&mut fixture)?;
    let revision = fixture.page().revision;
    fixture.reply_for(
        &old,
        blocked,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![work(1, Vec::new())],
                more: true,
            },
        )),
    )?;
    assert_eq!(fixture.page().revision, revision);
    assert!(fixture.workflow.busy());
    assert!(fixture.page().field("work-0").is_none());
    fixture.reply(later, Ok(Metadata::Works(1, WorkPage::default())))?;
    assert!(!fixture.workflow.busy());
    Ok(())
}

#[test]
fn blocked_workers_reserve_at_most_four_global_slots() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let mut workers = Vec::new();
    for index in 0..=MAX_METADATA_WORKERS {
        let key = format!("import:fixture-{index}");
        fixture
            .workflow
            .tasks
            .insert(key.clone(), Task::new("/library".into()));
        let query = ApprovedQuery::new("fixture request").unwrap();
        fixture.workflow.metadata(&key, Action::Lookup(query, 1))?;
        if index < MAX_METADATA_WORKERS {
            let (owner, token, _) = fixture.requests.try_recv()?;
            assert_eq!(owner, key);
            workers.push((key, token));
        } else {
            fixture.no_request();
            assert_eq!(
                fixture.workflow.metadata_workers.len(),
                MAX_METADATA_WORKERS
            );
            assert!(fixture.workflow.tasks[&key].message.contains("已满"));
            let (owner, token) = &workers[0];
            fixture.reply_for(&key, *token, Ok(Metadata::Works(1, WorkPage::default())))?;
            assert_eq!(
                fixture.workflow.metadata_workers.len(),
                MAX_METADATA_WORKERS
            );
            fixture.reply_for(owner, *token, Ok(Metadata::Works(1, WorkPage::default())))?;
            let retry = ApprovedQuery::new("fixture retry").unwrap();
            fixture.workflow.metadata(&key, Action::Lookup(retry, 1))?;
            assert_eq!(fixture.requests.try_recv()?.0, key);
        }
    }
    Ok(())
}

#[test]
fn draft_geometry_and_private_terms_are_not_part_of_the_restart_plan() -> Result<()> {
    let mut f = Fixture::new()?;
    f.field("query", "private lookup")?;
    f.field("step-1", "")?;
    f.field("name", "specific private name")?;
    f.field("category", "1")?;
    f.field("released", "2023-02-29")?;
    assert!(f.page().field("released").is_some());
    f.field("released", "2024-02-29")?;
    assert_eq!(f.workflow.tasks[&f.key].details.released, "2024-02-29");
    f.workflow.task(&f.key)?.mode = Some(ImportMode::Copy);
    f.field("step-3", "")?;
    assert!(f.page().field("use-title").is_none());
    assert!(f.page().field("confirm").is_some());
    let data: String = f.db.query_row(
        "SELECT data FROM workflow_tasks WHERE task_key=?",
        [&f.key],
        |r| r.get(0),
    )?;
    assert!(!data.contains("private") && !data.contains("RPG") && !data.contains("2024-02-29"));
    let live = &f.workflow.tasks[&f.key];
    assert_eq!(live.destination_name, "specific private name");
    assert_eq!(live.category, "RPG");
    Ok(())
}
#[test]
fn maker_clear_is_sticky_and_bad_lookup_cannot_relabel_results() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut candidate = work(2, vec![]);
    candidate.developers.push(wdeck_metadata::Developer {
        id: "p7".into(),
        name: "Team".into(),
        original: None,
        developer: true,
        publisher: false,
    });
    let t = f.workflow.task(&f.key)?;
    t.match_work(candidate);
    t.maker = "old".into();
    assert_eq!(t.destination_name, "setup");
    f.field("step-1", "")?;
    f.field("pick-maker", "")?;
    f.field("add-maker", "")?;
    f.field("value-0", "")?;
    assert_eq!(f.workflow.tasks[&f.key].details.makers.len(), 2);
    f.field("step-0", "")?;
    f.field("chosen-vndb", "")?;
    f.field("undo-fields", "")?;
    f.field("step-1", "")?;
    f.field("pick-maker", "")?;
    f.field("clear-field", "")?;
    f.field("step-0", "")?;
    f.field("chosen-vndb", "")?;
    f.field("fill-preview", "")?;
    f.field("fill", "")?;
    assert!(f.workflow.tasks[&f.key].maker.is_empty());
    assert_eq!(f.workflow.tasks[&f.key].name, "星の記憶");
    assert_eq!(f.workflow.tasks[&f.key].destination_name, "星の記憶");
    f.field("query", "steam:620")?;
    let t = f.workflow.task(&f.key)?;
    t.editor.provider = Some(wdeck_metadata::Provider::Steam);
    t.editor
        .searches
        .entry(wdeck_metadata::Provider::Steam)
        .or_default()
        .works
        .push(work(3, vec![]));
    f.field("source-bangumi", "")?;
    f.field("search-bangumi", "")?;
    assert!(f.workflow.tasks[&f.key]
        .current_results()
        .is_none_or(|r| r.works.is_empty()));
    assert!(f.workflow.tasks[&f.key].work.is_some());
    Ok(())
}

#[test]
fn resume_source_and_refill_after_undo() -> Result<()> {
    let mut f = Fixture::new()?;
    f.workflow.transition(&f.db, &f.key, Step::Source)?;
    f.workflow = Workflow::open(&f.db, "/library".into(), "/cache".into())?;
    let draft = f.workflow.task(&f.key)?;
    let before = draft.name.clone();
    assert!(!before.is_empty() && draft.editor.auto_title);
    assert_eq!(draft.query, before);
    f.workflow.transition(&f.db, &f.key, Step::Metadata)?;
    f.workflow.task(&f.key)?.match_work(work(1, vec![]));
    f.field("chosen-vndb", "")?;
    f.field("fill-preview", "")?;
    f.field("fill", "")?;
    assert_eq!(f.workflow.tasks[&f.key].name, "星の記憶");
    f.field("chosen-vndb", "")?;
    f.field("undo-fields", "")?;
    assert_eq!(f.workflow.tasks[&f.key].name, before);
    assert!(f.workflow.tasks[&f.key].editor.auto_title);
    f.field("chosen-vndb", "")?;
    f.field("fill-preview", "")?;
    f.field("fill", "")?;
    assert_eq!(f.workflow.tasks[&f.key].name, "星の記憶");
    Ok(())
}

#[test]
fn undoing_fill_keeps_later_manual_text_and_bindings() -> Result<()> {
    let mut f = Fixture::new()?;
    let draft = f.workflow.task(&f.key)?;
    draft.editor.auto_title = true;
    draft.match_work(work(1, vec![]));
    f.field("chosen-vndb", "")?;
    f.field("fill-preview", "")?;
    f.field("fill", "")?;
    assert_eq!(f.workflow.tasks[&f.key].details.released, "2001-01-01");
    f.field("step-1", "")?;
    f.field("name", "保留手动修改")?;
    f.field("aliases", "甲 / 乙")?;
    f.field("step-0", "")?;
    f.field("chosen-vndb", "")?;
    f.field("bind-vndb", "")?;
    f.field("chosen-vndb", "")?;
    f.field("undo-fields", "")?;
    let draft = &f.workflow.tasks[&f.key];
    assert_eq!(draft.name, "保留手动修改");
    assert!(!draft.editor.auto_title);
    assert_eq!(draft.details.aliases, ["甲", "乙"]);
    assert_eq!(draft.details.sources["vndb"], "v1");
    assert!(draft.details.released.is_empty());
    assert!(!draft.details.provenance.contains_key("released"));
    Ok(())
}

#[test]
fn bad_proxy_is_distinct_from_local_file_errors() -> Result<()> {
    let mut f = Fixture::new()?;
    f.field("source-local", "")?;
    f.field("term-0", "")?;
    f.field("source-steam", "")?;
    f.field("search-steam", "")?;
    let (token, _) = f.request();
    f.reply(
        token,
        Err(wdeck_metadata::MetadataError::ProxyInvalid.into()),
    )?;
    let message = &f.page().field("search-status").unwrap().value.clone();
    assert!(message.contains("代理配置") && !message.contains("本地"));
    Ok(())
}

#[test]
fn package_reply_preserves_edit_buffers_and_offers_candidates() -> Result<()> {
    for (tab, field) in [(0, "query"), (1, "name"), (1, "aliases")] {
        let mut f = Fixture::new()?;
        let t = f.workflow.task(&f.key)?;
        t.select_entry("Game.nup".into(), Some(wdeck_storage::EntryKind::Nup));
        t.editor.auto_title = true;
        t.switch(tab);
        t.probe = entry::Probe::Reading(42);
        let original = f.page();
        f.workflow.inspected(
            &f.key,
            42,
            Ok(Metadata::Nup(wdeck_metadata::NupEvidence {
                native_id: 0x0400_0000_0000_0000,
                title: Some("Package title".into()),
                aliases: vec!["Package alias".into()],
                publisher: None,
                icon: None,
            })),
        );
        let after = f.page();
        assert!(original.preserves_edit(&after, field), "{field}");
        if tab == 0 {
            assert!(after.field("package-title").is_some());
        } else {
            assert!(after.accepts(after.revision, &format!("pick-{field}"), ""));
        }
        f.field(field, "当前输入")?;
        assert_eq!(f.page().field(field).unwrap().value, "当前输入");
        f.no_request();
    }
    Ok(())
}

#[test]
fn platform_fill_never_falls_back_to_first_release_date() -> Result<()> {
    for (platform, date, eligible) in [
        (None, "2024", false),
        (Some("Switch 2"), "", false),
        (Some("Switch 2"), "unknown", false),
        (Some("PC"), "2024", false),
        (Some(""), "2024", false),
        (Some("Nintendo Switch 2"), "2024-02", true),
    ] {
        let mut f = Fixture::new()?;
        let mut candidate = work(1, vec![]);
        candidate.platforms = vec!["Switch 2".into()];
        if let Some(platform) = platform {
            let mut edition = release(1, &candidate.id, vec![]);
            if !platform.is_empty() {
                edition.platforms.push(platform.into());
            }
            edition.released = date.into();
            candidate.selected_release = Some(edition);
        }
        let t = f.workflow.task(&f.key)?;
        t.runner = Runner::Emulated(wdeck_protocol::PlatformId::Switch2);
        t.editor.auto_title = true;
        t.match_work(candidate);
        f.field("chosen-vndb", "")?;
        f.field("fill-preview", "")?;
        assert_eq!(f.page().field("released").is_some(), eligible);
        f.field("fill", "")?;
        assert_eq!(
            f.workflow.tasks[&f.key].details.released,
            if eligible { date } else { "" }
        );
    }
    Ok(())
}
