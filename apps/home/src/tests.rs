use super::*;
use wdeck_protocol::{
    ManagementNavigation, SettingsCategory, SettingsMove as Move, SettingsNavigation, SettingsRoute,
};

const A: &str = "app:00000000-0000-4000-8000-000000000001";
const B: &str = "app:00000000-0000-4000-8000-000000000002";

fn sheet(task: &str, revision: u64, entry: u64, movement: Move) -> Page {
    let mut page = Page::new("details", "详情");
    page.revision = revision;
    page.management_navigation = Some(ManagementNavigation {
        task: task.into(),
        entry,
        movement,
    });
    page
}

#[test]
fn interrupted_switch_keeps_each_instances_draft_until_its_own_projection() {
    for kind in [ManagementKind::Game, ManagementKind::Saves] {
        let mut live = HashMap::<&str, Instance<&str>>::new();
        for (task, draft) in [(A, "first"), (B, "second")] {
            let state = live.entry(task).or_default();
            let first = sheet(task, 7, 1, Move::Replay);
            assert!(matches!(
                state.project(kind, task, &first, false, false, || unreachable!()),
                Projection::Restore(None)
            ));
            state.park(true, || draft);
            state.park(false, || unreachable!());
            assert!(state.back(kind, 7).is_none());
        }
        let state = live.get_mut(B).unwrap();
        for late in [
            sheet(A, 99, 1, Move::Replay),
            sheet(B, 6, 1, Move::Replay),
            sheet(B, 7, 2, Move::Push),
            Page::new("details", ""),
        ] {
            assert!(matches!(
                state.project(kind, B, &late, false, false, || unreachable!()),
                Projection::Reject
            ));
        }
        assert!(matches!(
            state.project(
                kind,
                B,
                &sheet(B, 8, 1, Move::Replay),
                false,
                false,
                || unreachable!()
            ),
            Projection::Restore(Some("second"))
        ));
        assert!(matches!(
            state.project(
                kind,
                B,
                &sheet(B, 8, 1, Move::Open),
                false,
                false,
                || unreachable!()
            ),
            Projection::Refresh
        ));
        live.remove(B);
        let state = live.get_mut(A).unwrap();
        assert!(matches!(
            state.project(
                kind,
                A,
                &sheet(A, 7, 1, Move::Replay),
                false,
                false,
                || unreachable!()
            ),
            Projection::Restore(Some("first"))
        ));
        assert!(!live.contains_key(B));
    }
}

#[test]
fn explicit_game_reentry_drops_the_prompt_only_when_the_frame_commits() {
    let kind = ManagementKind::Game;
    let mut state = Instance::<&str>::default();
    state.project(
        kind,
        A,
        &sheet(A, 1, 10, Move::Push),
        false,
        false,
        || unreachable!(),
    );
    state.project(kind, A, &sheet(A, 2, 11, Move::Push), false, false, || {
        "install"
    });
    for commit in [false, true] {
        state.park(false, || "prompt");
        assert!(matches!(
            state.project(
                kind,
                A,
                &sheet(A, 3, 10, Move::Back),
                true,
                false,
                || unreachable!()
            ),
            Projection::Restore(Some("install"))
        ));
        assert_eq!(state.finish(commit, || "install"), !commit);
        if !commit {
            assert!(matches!(
                state.project(
                    kind,
                    A,
                    &sheet(A, 2, 11, Move::Replay),
                    false,
                    false,
                    || unreachable!()
                ),
                Projection::Restore(Some("prompt"))
            ));
        }
    }
    assert!(matches!(
        state.back(kind, 3),
        Some(Command::ManagementReturn { target: None, .. })
    ));
}

#[test]
fn only_the_service_projection_applies_a_return_to_a_parked_page() {
    for kind in [
        ManagementKind::Game,
        ManagementKind::Saves,
        ManagementKind::Layouts,
        ManagementKind::Storage,
        ManagementKind::Updates,
        ManagementKind::SteamList,
    ] {
        let mut state = Instance::<&str>::default();
        state.project(
            kind,
            A,
            &sheet(A, 1, 14, Move::Open),
            false,
            false,
            || unreachable!(),
        );
        state.park(true, || "draft");
        assert!(matches!(
            state.project(
                kind,
                A,
                &sheet(A, 2, 15, Move::Push),
                false,
                false,
                || unreachable!()
            ),
            Projection::Restore(None)
        ));
        assert!(state.back(kind, 1).is_none());
        for _ in 0..2 {
            assert!(matches!(
                state.back(kind, 2),
                Some(Command::ManagementReturn {
                    revision: 2,
                    target: Some(14)
                })
            ));
        }
        assert!(matches!(
            state.project(
                kind,
                A,
                &sheet(A, 3, 14, Move::Back),
                false,
                false,
                || unreachable!()
            ),
            Projection::Restore(Some("draft"))
        ));
        assert!(matches!(
            state.back(kind, 3),
            Some(Command::ManagementReturn { target: None, .. })
        ));
    }
}

#[test]
fn a_declined_push_never_discards_the_current_draft_or_reactivates_its_permit() {
    let mut state = Instance::<u64>::default();
    let kind = ManagementKind::Game;
    for id in 1..=32 {
        let page = sheet(A, id, id, Move::Push);
        assert!(matches!(
            state.project(kind, A, &page, false, true, || id - 1),
            Projection::Restore(None)
        ));
    }
    let overflow = sheet(A, 33, 33, Move::Push);
    assert!(matches!(
        state.project(kind, A, &overflow, false, true, || 32),
        Projection::Full
    ));
    assert_eq!(state.declined, Some(33));
    assert_eq!(state.history.current, Some(Route::Entry(32)));
    assert!(state.back(kind, 32).is_none());
    let stale = sheet(A, 32, 32, Move::Replay);
    assert!(matches!(
        state.project(kind, A, &stale, false, false, || unreachable!()),
        Projection::Reject
    ));
    let fresh = sheet(A, 34, 32, Move::Back);
    assert!(matches!(
        state.project(kind, A, &fresh, false, false, || unreachable!()),
        Projection::Restore(Some(32))
    ));
    assert_eq!(state.declined, None);
}

#[test]
fn cancelled_frame_restores_each_draft_and_does_not_commit_the_temporary_entry() {
    let mut state = Instance::<&str>::default();
    let kind = ManagementKind::Game;
    state.project(
        kind,
        A,
        &sheet(A, 1, 10, Move::Open),
        false,
        false,
        || unreachable!(),
    );
    state.project(kind, A, &sheet(A, 2, 11, Move::Push), false, true, || {
        "first"
    });
    state.park(true, || "second");
    assert!(matches!(
        state.project(
            kind,
            A,
            &sheet(A, 3, 10, Move::Open),
            true,
            false,
            || unreachable!()
        ),
        Projection::Restore(Some("first"))
    ));
    assert_eq!(state.history.current, Some(Route::Entry(11)));
    assert!(state.back(kind, 3).is_none());
    // A replacement projection of the same target retains the original movement.
    assert!(matches!(
        state.project(
            kind,
            A,
            &sheet(A, 4, 10, Move::Replay),
            true,
            false,
            || unreachable!()
        ),
        Projection::Refresh
    ));
    assert!(state.finish(false, || "first"));
    assert_eq!(state.history.current, Some(Route::Entry(11)));
    assert_eq!(state.revision, 2);
    assert!(state.back(kind, 2).is_none());
    assert!(matches!(
        state.project(
            kind,
            A,
            &sheet(A, 5, 11, Move::Replay),
            true,
            false,
            || unreachable!()
        ),
        Projection::Restore(Some("second"))
    ));
    assert!(!state.finish(true, || unreachable!()));
    assert!(matches!(
        state.project(kind, A, &sheet(A, 6, 10, Move::Open), true, true, || {
            "second"
        }),
        Projection::Restore(Some("first"))
    ));
    assert!(!state.finish(true, || unreachable!()));
    assert_eq!(state.history.current, Some(Route::Entry(10)));
    assert!(matches!(
        state.back(kind, 6),
        Some(Command::ManagementReturn {
            target: Some(11),
            ..
        })
    ));
}

#[test]
fn a_failed_settings_reposition_waits_for_a_fresh_sheet_before_restoring_the_source() {
    let mut state = Instance::<u32>::default();
    let kind = ManagementKind::Settings;
    let mut page = Page::new(SettingsCategory::Display.page_id(), "系统设置");
    page.revision = 1;
    page.settings_navigation = Some(SettingsNavigation {
        route: SettingsRoute::Category(SettingsCategory::Display),
        movement: Move::Open,
    });
    state.project(kind, A, &page, false, false, || unreachable!());
    page.revision = 2;
    page.cursor_request = 2;
    assert!(matches!(
        state.project(kind, A, &page, true, false, || 42),
        Projection::Restore(None)
    ));
    assert!(state.finish(false, || unreachable!()));
    assert!(state.back(kind, 1).is_none());
    page.revision = 3;
    page.cursor_request = 0;
    assert!(matches!(
        state.project(kind, A, &page, true, false, || unreachable!()),
        Projection::Restore(Some(42))
    ));
}

#[test]
fn device_categories_refresh_in_place_and_reject_late_projections() {
    use SettingsCategory::*;
    let kind = ManagementKind::Settings;
    let mut state = Instance::<()>::default();
    let page = |id: SettingsCategory, revision| {
        let mut page = Page::new(id.page_id(), "系统设置");
        page.revision = revision;
        page.settings_navigation = Some(SettingsNavigation {
            route: SettingsRoute::Category(id),
            movement: Move::Category,
        });
        page
    };
    for (id, revision) in [(Network, 1), (Display, 2), (Audio, 3), (Input, 4)] {
        assert!(matches!(
            state.project(
                kind,
                A,
                &page(id, revision),
                false,
                false,
                || unreachable!()
            ),
            Projection::Refresh
        ));
        assert!(matches!(
            state.back(kind, revision),
            Some(Command::SettingsReturn { target: None, .. })
        ));
    }
    assert!(matches!(
        state.project(kind, A, &page(Audio, 3), false, false, || unreachable!()),
        Projection::Reject
    ));
    assert_eq!(
        state.history.current,
        Some(Route::Settings(SettingsRoute::Category(Input)))
    );
}

#[test]
fn settings_returns_a_typed_parent_even_on_a_cold_deep_link() {
    let mut state = Instance::<()>::default();
    let mut page = Page::new("theme", "");
    page.revision = 8;
    page.settings_navigation = Some(SettingsNavigation {
        route: SettingsRoute::Theme,
        movement: Move::Open,
    });
    let kind = ManagementKind::Settings;
    state.project(kind, A, &page, false, false, || unreachable!());
    assert!(matches!(
        state.back(kind, 8),
        Some(Command::SettingsReturn {
            revision: 8,
            target: Some(SettingsRoute::Category(SettingsCategory::Appearance))
        })
    ));
}

#[test]
fn dialogs_borrow_only_committed_history_and_back_still_requires_a_fresh_revision() {
    for kind in [ManagementKind::Game, ManagementKind::Updates] {
        let mut state = Instance::<&str>::default();
        let open = sheet(A, 1, 10, Move::Open);
        state.project(kind, A, &open, false, false, || unreachable!());
        let dialog =
            |rev, entry| sheet(A, rev, entry, Move::Push).style(wdeck_protocol::Style::Confirm);
        for (rev, saved) in [(2, "committed"), (3, "uncommitted")] {
            assert!(matches!(
                state.project(kind, A, &dialog(rev, rev + 10), true, false, || saved),
                Projection::Restore(None)
            ));
            assert_eq!(state.history.committed_source(), Some(&"committed"));
            assert!(state.back(kind, rev).is_none());
        }
        assert!(state.finish(false, || unreachable!()));
        assert!(state.history.committed_source().is_none());
        assert!(state.back(kind, 1).is_none());
        assert!(matches!(
            state.project(
                kind,
                A,
                &sheet(A, 4, 10, Move::Replay),
                false,
                false,
                || unreachable!()
            ),
            Projection::Restore(Some("committed"))
        ));
        state.project(kind, A, &dialog(5, 20), false, false, || "renewed");
        assert_eq!(state.history.committed_source(), Some(&"renewed"));
        assert!(state.back(kind, 4).is_none());
        assert!(matches!(
            state.back(kind, 5),
            Some(Command::ManagementReturn {
                revision: 5,
                target: Some(10)
            })
        ));
        assert!(matches!(
            state.project(
                kind,
                A,
                &sheet(A, 6, 10, Move::Back),
                false,
                true,
                || unreachable!()
            ),
            Projection::Restore(Some("renewed"))
        ));
        assert!(state.back(kind, 5).is_none());
    }
}
