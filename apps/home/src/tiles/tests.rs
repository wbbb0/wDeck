use super::*;
use wdeck_protocol::{Game, Nav};
use wdeck_ui::game_grid::{cover, GameGrid};
use wdeck_ui::{model, Cover};

fn games(total: usize) -> Vec<Game> {
    (0..total)
        .map(|i| Game {
            id: format!("00000000-0000-0000-0000-{i:012}"),
            name: format!("游戏 {i}"),
            ..Game::default()
        })
        .collect()
}

#[test]
fn every_window_declares_art_in_order_and_releases_departed_rows() {
    let mut games = games(1000);
    for (i, game) in games.iter_mut().enumerate() {
        game.art.cover = i.to_string();
    }
    for slots in [Slots::Grid, Slots::Linear] {
        let mut rows = ModelRc::<Cover>::default();
        for window in [
            0..0,
            0..7,
            0..20,
            0..33,
            7..56,
            7..56,
            14..63,
            14..70,
            7..56,
            987..1000,
            0..0,
        ] {
            let mut requests = Vec::new();
            let mut builds = 0;
            slots.sync(
                rows.clone(),
                window.clone(),
                |i, old| {
                    let tile = cover(i as i32, &games[i], old, |path, _| {
                        requests.push(path.parse::<usize>().unwrap());
                        Default::default()
                    });
                    builds += usize::from(tile.is_some());
                    tile
                },
                |new| rows = new,
            );
            assert!(requests.into_iter().eq(window.clone()));
            assert_eq!(rows.row_count(), window.len());
            for i in window.clone() {
                let slot = match slots {
                    Slots::Grid => i % window.len(),
                    Slots::Linear => i - window.start,
                };
                let row = rows.row_data(slot).unwrap();
                assert_eq!(row.index, i as i32);
                assert_eq!(row.id, games[i].id.as_str());
            }
            if window == (14..63) {
                assert_eq!(
                    builds,
                    match slots {
                        Slots::Grid => 7,
                        Slots::Linear => 49,
                    }
                );
            }
        }
    }
}

#[test]
fn replacing_or_clearing_a_model_cannot_reuse_the_previous_window() {
    let mut games = games(200);
    let mut rows = ModelRc::<Cover>::default();
    let refresh = |rows: &mut ModelRc<Cover>, games: &[Game]| {
        let mut builds = 0;
        Slots::Grid.sync(
            rows.clone(),
            21..70,
            |i, old| {
                let item = cover(i as i32, &games[i], old, |_, _| Default::default());
                builds += usize::from(item.is_some());
                item
            },
            |model| *rows = model,
        );
        builds
    };
    assert_eq!(refresh(&mut rows, &games), 49);
    assert_eq!(refresh(&mut rows, &games), 0);
    games.swap(23, 45);
    games[55].state.running = true;
    assert_eq!(refresh(&mut rows, &games), 3);
    assert_eq!(rows.row_data(23).unwrap().id, games[23].id.as_str());
    rows = ModelRc::default();
    assert_eq!(refresh(&mut rows, &games), 49);
}

/// Isolate projection and Slint model updates from decode, layout and paint.
/// Compare both paths on identical windows in alternating order.
#[test]
#[ignore = "local projection timing"]
fn compare_tile_projection() {
    use std::time::Instant;
    let games = games(1000);
    let mut grid = GameGrid::default();
    grid.resize(960., 426.);
    let mut keys = vec![grid.window(200)];
    for _ in 0..28 {
        grid.navigate(200, Nav::Down);
        grid.reveal(200);
        keys.push(grid.window(200));
    }
    let mut reverse = keys.clone();
    reverse.extend(keys.iter().rev().cloned());
    let inertia = |hz: f32| {
        let mut grid = GameGrid::default();
        grid.resize(960., 426.);
        grid.scroll = 10.;
        let mut windows = vec![grid.window(200)];
        // Fixed input trace, 3000 px/s, exponential decay to 100 px/s.
        let mut speed = 3000.;
        while speed >= 100. {
            let next = speed * (-7.5 / hz).exp();
            grid.scroll_by(200, (speed - next) / 7.5);
            speed = next;
            windows.push(grid.window(200));
        }
        windows
    };
    for (case, path) in [
        ("first", keys[..1].to_vec()),
        ("keys", keys[..21].to_vec()),
        ("end", keys),
        ("reverse", reverse),
        ("60", inertia(60.)),
        ("120", inertia(120.)),
    ] {
        let mut samples = [const { Vec::new() }; 4];
        let mut built = [0; 4];
        for pass in 0..20 {
            let variant = [0, 1, 2, 3, 3, 2, 1, 0][pass % 8];
            let start = Instant::now();
            for _ in 0..25 {
                // Simulate the two alternatives only at the model boundary.
                // Seven columns, three visible rows, 2 + 2 overscan, 1 partial.
                let capacity = if variant >= 2 { 56 } else { 0 };
                let rows = model(vec![Cover::default(); capacity]);
                let mut active = [false; 56];
                let mut count = 0;
                for window in &path {
                    let mut project = |i: usize, old: Option<&Cover>| {
                        let next = cover(i as i32, &games[i], old, |_, _| Default::default());
                        count += usize::from(next.is_some());
                        next
                    };
                    if variant == 0 {
                        let full = grid_slots(window.clone(), |i| project(i, None).unwrap());
                        sync_rows(rows.clone(), full, |_| unreachable!());
                    } else if variant == 1 {
                        Slots::Grid.sync(rows.clone(), window.clone(), project, |_| unreachable!());
                    } else {
                        let mut next = [false; 56];
                        for i in window.clone() {
                            let slot = i % capacity;
                            assert!(!next[slot]);
                            next[slot] = true;
                            let old = active[slot].then(|| rows.row_data(slot).unwrap());
                            if let Some(tile) = project(i, old.as_ref()) {
                                rows.set_row_data(slot, tile);
                            }
                        }
                        if variant == 2 {
                            for slot in 0..capacity {
                                if active[slot] && !next[slot] {
                                    rows.set_row_data(slot, Cover::default());
                                }
                            }
                        }
                        active = next;
                    }
                }
                built[variant] = count - path[0].len();
                std::hint::black_box(rows);
            }
            samples[variant].push(start.elapsed().as_micros() / 25);
        }
        eprintln!("{case} builds after first={built:?}, us including first={samples:?}");
    }
}
