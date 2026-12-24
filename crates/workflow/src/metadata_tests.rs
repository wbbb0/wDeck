use super::*;
use wdeck_metadata::{CachedImage, ImageCandidate, ImageKind, MatchBasis, WorkCandidate, WorkPage};

struct Fixture {
    workflow: Workflow,
    db: Connection,
    requests: Receiver<(String, u64, Action)>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        let mut workflow = Workflow::open(&db, "/library".into(), "/cache".into())?;
        let (sender, requests) = unbounded();
        workflow.test_metadata_requests = Some(sender);
        workflow.add_from(
            &db,
            PickedPath {
                path: "/fixtures/星の記憶　简体中文版/setup.exe".into(),
                directory: false,
            },
        )?;
        workflow.transition(&db, DRAFT_TASK, Step::Metadata)?;
        Ok(Self {
            workflow,
            db,
            requests,
        })
    }

    fn field(&mut self, field: &str, value: &str) -> Result<()> {
        let page = self.page();
        assert!(page.accepts(page.revision, field, value), "{field}");
        self.workflow.field(
            &self.db,
            DRAFT_TASK,
            page.revision,
            field,
            value.into(),
            |_, _, _| unreachable!("fixture does not publish"),
        )?;
        Ok(())
    }

    fn page(&self) -> Page {
        self.workflow.page(DRAFT_TASK).unwrap()
    }

    fn no_request(&self) {
        assert!(self.requests.try_recv().is_err());
    }

    fn request(&self) -> (u64, Action) {
        let (key, token, action) = self.requests.try_recv().unwrap();
        assert_eq!(key, DRAFT_TASK);
        (token, action)
    }

    fn reply(&mut self, key: &str, token: u64, result: Result<Metadata>) -> Result<()> {
        self.workflow.handle(
            &self.db,
            WorkerEvent {
                key: key.into(),
                completion: Completion::Metadata(token, result),
            },
            |_, _, _| unreachable!("fixture does not publish"),
        )?;
        Ok(())
    }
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
            original: "/cache/original.png".into(),
            thumbnail: "/cache/preview.png".into(),
        },
    )
}

#[test]
fn local_candidate_requires_query_action_and_fourth_work_is_selectable() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let directory = "星の記憶 简体中文版";
    assert!(fixture
        .page()
        .fields
        .iter()
        .any(|field| field.label == directory));
    fixture.no_request();
    fixture.field("term-0", "")?;
    fixture.no_request();
    fixture.field("lookup", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(query, 1) if query.text() == "星の記憶 简体中文版"));
    fixture.reply(
        DRAFT_TASK,
        token,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: (1..=6).map(|number| work(number, Vec::new())).collect(),
                more: true,
            },
        )),
    )?;
    fixture.field("name", "原有手填标题")?;
    fixture.field("maker", "原有手填制作组")?;
    fixture.workflow.task(DRAFT_TASK)?.art.cover = "/cache/authorized.png".into();
    fixture.field("work-3", "")?;
    assert_eq!(
        fixture.workflow.tasks[DRAFT_TASK].work.as_ref().unwrap().id,
        "v4"
    );
    fixture.field("undo-metadata", "")?;
    assert_eq!(fixture.workflow.tasks[DRAFT_TASK].name, "原有手填标题");
    assert_eq!(fixture.workflow.tasks[DRAFT_TASK].maker, "原有手填制作组");
    assert_eq!(
        fixture.workflow.tasks[DRAFT_TASK].art.cover,
        "/cache/authorized.png"
    );
    assert!(fixture.workflow.tasks[DRAFT_TASK].work.is_none());
    fixture.field("work-3", "")?;
    fixture.field("maker", "手工覆盖制作组")?;
    assert!(fixture.workflow.tasks[DRAFT_TASK].metadata_undo.is_none());
    fixture.field("works-next", "")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(_, 2)));
    fixture.field("query", "自訂資料、てすと！")?;
    fixture.reply(
        DRAFT_TASK,
        token,
        Ok(Metadata::Works(
            2,
            WorkPage {
                works: vec![work(7, Vec::new())],
                more: false,
            },
        )),
    )?;
    assert!(fixture.workflow.tasks[DRAFT_TASK].works.is_empty());

    fixture.field("query-id", "https://vndb.org/r812/?from=fixture")?;
    let (token, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(query, 1) if query.text() == "r812"));
    fixture.reply(
        DRAFT_TASK,
        token,
        Err(wdeck_metadata::MetadataError::NetworkUnavailable.into()),
    )?;
    fixture.field("name", "手工填写・星の物語！")?;
    fixture.field("metadata-next", "")?;
    assert_eq!(
        fixture.workflow.tasks[DRAFT_TASK].name,
        "手工填写・星の物語！"
    );
    fixture.no_request();
    Ok(())
}

#[test]
fn hidden_candidates_require_individual_consents_and_preview_remains_reversible() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let sensitive = image(10, Visibility::Sensitive);
    let unknown = image(11, Visibility::Unknown);
    let spoiler = image(12, Visibility::Spoiler);
    let mut images: Vec<_> = (1..=9)
        .map(|number| image(number, Visibility::Visible))
        .collect();
    images.extend([sensitive.clone(), unknown.clone(), spoiler.clone()]);
    let task = fixture.workflow.task(DRAFT_TASK)?;
    task.work = Some(work(4, images));
    task.art.cover = "/cache/existing.png".into();
    fixture.field("metadata-next", "")?;
    fixture.field("cover-next", "")?;

    for (field, candidate) in [
        ("art-cover-0", &sensitive),
        ("art-cover-1", &unknown),
        ("art-hero-0", &spoiler),
    ] {
        fixture.field(field, "")?;
        assert!(fixture.page().art.is_empty());
        assert_eq!(
            fixture.workflow.tasks[DRAFT_TASK]
                .reveal
                .as_ref()
                .unwrap()
                .1
                .id,
            candidate.id,
        );
        fixture.no_request();
        fixture.field("reveal-cancel", "")?;
        fixture.no_request();
    }

    fixture.field("art-cover-0", "")?;
    fixture.field("reveal-preview", "")?;
    let (token, action) = fixture.request();
    assert!(
        matches!(action, Action::Vndb(Slot::Cover, candidate, true, _) if candidate == sensitive)
    );
    fixture.reply(
        "import:another",
        token,
        Ok(image_reply(Slot::Cover, &sensitive)),
    )?;
    assert_eq!(fixture.page().art, "/cache/existing.png");
    fixture.reply(DRAFT_TASK, token, Ok(image_reply(Slot::Hero, &sensitive)))?;
    assert_eq!(fixture.page().art, "/cache/existing.png");

    fixture.field("art-cover-0", "")?;
    fixture.field("reveal-preview", "")?;
    let (token, _) = fixture.request();
    fixture.reply(DRAFT_TASK, token, Ok(image_reply(Slot::Cover, &sensitive)))?;
    assert_eq!(fixture.page().art, "/cache/preview.png");
    assert_eq!(
        fixture.workflow.tasks[DRAFT_TASK].art.cover,
        "/cache/existing.png"
    );
    fixture.field("discard-preview", "")?;
    assert_eq!(fixture.page().art, "/cache/existing.png");
    fixture.field("art-cover-0", "")?;
    fixture.field("reveal-preview", "")?;
    let (token, _) = fixture.request();
    fixture.reply(DRAFT_TASK, token, Ok(image_reply(Slot::Cover, &sensitive)))?;
    fixture.field("adopt-preview", "")?;
    assert_eq!(
        fixture.workflow.tasks[DRAFT_TASK].art.cover,
        "/cache/preview.png"
    );
    fixture.field("undo-art", "")?;
    assert_eq!(
        fixture.workflow.tasks[DRAFT_TASK].art.cover,
        "/cache/existing.png"
    );

    fixture.field("art-cover-0", "")?;
    fixture.field("reveal-preview", "")?;
    let (old_token, _) = fixture.request();
    fixture.workflow.back(&fixture.db, DRAFT_TASK)?;
    fixture.field("metadata-next", "")?;
    assert!(fixture.page().field("art-cover-0").unwrap().disabled);
    fixture.reply(
        DRAFT_TASK,
        old_token,
        Ok(image_reply(Slot::Cover, &sensitive)),
    )?;
    assert_eq!(fixture.page().art, "/cache/existing.png");
    fixture.field("cover-prev", "")?;
    fixture.field("art-cover-0", "")?;
    let (new_token, action) = fixture.request();
    assert!(matches!(action, Action::Vndb(Slot::Cover, _, false, _)));
    fixture.workflow.task(DRAFT_TASK)?.work = Some(work(5, Vec::new()));
    fixture.reply(
        DRAFT_TASK,
        new_token,
        Ok(image_reply(Slot::Cover, &image(1, Visibility::Visible))),
    )?;
    assert_eq!(fixture.page().art, "/cache/existing.png");
    Ok(())
}

#[test]
fn lookup_page_one_failed_return_retains_page_two_until_retry_succeeds() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.field("lookup", "")?;
    for (page, first, more) in [(1, 1, true), (2, 7, false)] {
        let (token, action) = fixture.request();
        assert!(matches!(action, Action::Lookup(_, requested) if requested == page));
        fixture.reply(
            DRAFT_TASK,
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
        DRAFT_TASK,
        token,
        Err(wdeck_metadata::MetadataError::NetworkUnavailable.into()),
    )?;
    let task = &fixture.workflow.tasks[DRAFT_TASK];
    assert_eq!(task.works_page, 2);
    assert_eq!(task.works[0].id, "v7");
    fixture.field("works-prev", "")?;
    let (token, _) = fixture.request();
    fixture.reply(
        DRAFT_TASK,
        token,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![work(1, Vec::new())],
                more: true,
            },
        )),
    )?;
    assert_eq!(fixture.workflow.tasks[DRAFT_TASK].works[0].id, "v1");
    assert!(fixture.page().field("works-next").is_some());
    Ok(())
}

#[test]
fn editing_and_replacing_draft_cannot_dispatch_past_its_blocked_worker() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.field("lookup", "")?;
    let (blocked, _) = fixture.request();
    let assert_blocked = |fixture: &mut Fixture| -> Result<()> {
        let page = fixture.page();
        assert!(page.field("lookup").unwrap().disabled);
        assert!(page.field("query-id").unwrap().disabled);
        fixture.workflow.field(
            &fixture.db,
            DRAFT_TASK,
            page.revision,
            "lookup",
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
    fixture.workflow.cancel(&fixture.db, DRAFT_TASK)?;
    assert!(fixture.workflow.busy());
    let old_page_exists = fixture.workflow.page(DRAFT_TASK).is_some();
    assert!(!old_page_exists);
    fixture.workflow.add(&fixture.db)?;
    fixture
        .workflow
        .transition(&fixture.db, DRAFT_TASK, Step::Metadata)?;
    fixture.field("query", "新草稿")?;
    assert_blocked(&mut fixture)?;
    let revision = fixture.page().revision;
    fixture.reply(
        DRAFT_TASK,
        blocked,
        Ok(Metadata::Works(
            1,
            WorkPage {
                works: vec![work(1, Vec::new())],
                more: true,
            },
        )),
    )?;
    assert!(fixture.page().revision > revision);
    assert!(!fixture.workflow.busy());
    assert!(fixture.page().field("work-0").is_none());
    fixture.field("lookup", "")?;
    let (later, action) = fixture.request();
    assert!(matches!(action, Action::Lookup(query, 1) if query.text() == "新草稿"));
    assert_ne!(blocked, later);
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
            fixture.reply(&key, *token, Ok(Metadata::Works(1, WorkPage::default())))?;
            assert_eq!(
                fixture.workflow.metadata_workers.len(),
                MAX_METADATA_WORKERS
            );
            fixture.reply(owner, *token, Ok(Metadata::Works(1, WorkPage::default())))?;
            let retry = ApprovedQuery::new("fixture retry").unwrap();
            fixture.workflow.metadata(&key, Action::Lookup(retry, 1))?;
            assert_eq!(fixture.requests.try_recv()?.0, key);
        }
    }
    Ok(())
}
