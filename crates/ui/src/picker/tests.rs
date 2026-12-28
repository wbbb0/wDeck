use super::*;

fn rows(mode: PatchMode) -> Picker {
    Picker::new(PatchPicker {
        start: 96,
        total: 300,
        cursor: 97,
        content: PatchContent::Rows {
            mode,
            current: mode != PatchMode::Members,
            rows: vec![
                PatchRow {
                    directory: true,
                    ..Default::default()
                },
                PatchRow {
                    directory: true,
                    selectable: true,
                    ..Default::default()
                },
                PatchRow {
                    selectable: true,
                    ..Default::default()
                },
            ],
            select_all: true,
            all_selected: false,
            done: false,
            hidden: false,
        },
        ..Default::default()
    })
}

#[test]
fn synthetic_rows_never_resolve_to_members_or_implicit_current() {
    let mut p = rows(PatchMode::Source);
    assert_eq!(p.choice(false), Some(PatchAction::Open(97)));
    assert_eq!(p.choice(true), Some(PatchAction::Select(97)));
    for (key, action) in [
        ("96", PatchAction::Open(96)),
        ("previous-page", PatchAction::Page(95)),
        ("next-page", PatchAction::Page(99)),
    ] {
        assert!(p.rows.locate(key));
        assert_eq!(p.choice(false), Some(action));
        assert_eq!(p.choice(true), None);
    }
    assert!(p.rows.locate("current"));
    assert_eq!(p.choice(true), Some(PatchAction::Current));
    assert_eq!(p.choice(false), Some(PatchAction::Current));
    p.rows.index = usize::MAX;
    assert_eq!(p.choice(true), None);
    assert_eq!(p.choice(false), None);
}

#[test]
fn members_use_the_authorized_layer_and_never_send_a_client_selection_set() {
    let mut p = rows(PatchMode::Members);
    assert!(!p.rows.locate("current"));
    assert_eq!(
        p.intent(Nav::Rb),
        Some(Intent::Send(PatchAction::SelectAll))
    );
    assert_eq!(p.intent(Nav::X), None);
    assert!(p.rows.locate("98"));
    assert_eq!(p.choice(false), Some(PatchAction::Select(98)));
    assert_eq!(p.choice(true), p.choice(false));
    let PatchContent::Rows {
        select_all, rows, ..
    } = &mut p.view.content
    else {
        unreachable!()
    };
    *select_all = false;
    rows[2].selectable = false;
    assert_eq!(p.intent(Nav::Rb), None);
    assert_eq!(p.choice(true), None);
    assert_eq!(p.choice(false), None);
}

fn games(start: usize) -> PatchPicker {
    PatchPicker {
        start,
        total: 300,
        cursor: start,
        content: PatchContent::Games {
            query: PatchQuery::default(),
            games: (start..start + 96)
                .map(|index| PatchGame {
                    id: index.to_string(),
                    ..Default::default()
                })
                .collect(),
        },
        ..Default::default()
    }
}

#[test]
fn virtual_game_grid_coalesces_misses_and_preserves_the_selected_installation() {
    let mut p = Picker::new(games(0));
    p.games.grid.resize(920., 410.);
    p.games.grid.focus(300, 95);
    let request = p.games.navigate(&p.view, Nav::Down);
    let index = p.games.grid.index;
    assert_eq!(request, Some(PatchAction::Page(index)));
    assert_eq!(p.games.load(&p.view), None);
    assert_eq!(p.intent(Nav::A), None);
    let mut next = Picker::new(games(index - 48));
    next.games.restore(p.games, &p.view, &next.view);
    assert_eq!(next.choice(false), Some(PatchAction::Select(index)));
    let mut moved = Picker::new(games(index - 48));
    let PatchContent::Games { games, .. } = &mut moved.view.content else {
        unreachable!()
    };
    games.swap(48, 52);
    moved.games.restore(next.games, &next.view, &moved.view);
    assert_eq!(moved.choice(false), Some(PatchAction::Select(index + 4)));
    assert_eq!(moved.intent(Nav::Y), None);
}
