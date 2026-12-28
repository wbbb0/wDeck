use super::*;
use std::{cmp::Reverse, sync::OnceLock};

const WINDOW: usize = 96;

struct Candidate {
    install: Uuid,
    game: Game,
    root: PathBuf,
    reason: String,
    index: OnceLock<SearchIndex>,
}

pub(super) struct Candidates(Vec<Candidate>);

impl Candidates {
    pub(super) fn capture(core: &Core) -> Self {
        Self(
            core.games
                .iter()
                .filter(|record| {
                    record.steam.is_some()
                        && !record.hidden
                        && record.install.runner == Runner::Steam
                        && core.monitor.catalog.ready(record)
                })
                .map(|record| {
                    let mut game = record.game(false);
                    core.apply_maker_aliases(&mut game);
                    Candidate {
                        install: record.install.id,
                        game,
                        root: record.install.root.clone(),
                        reason: core
                            .check_patch_candidate(record)
                            .err()
                            .map(|e| e.to_string())
                            .unwrap_or_default(),
                        index: OnceLock::new(),
                    }
                })
                .collect(),
        )
    }

    pub(super) fn page(
        &self,
        query: &PatchQuery,
        cursor: usize,
        live: &dyn Fn() -> bool,
    ) -> Result<Games> {
        let key = search_key(&query.text);
        let mut order = Vec::new();
        for row in &self.0 {
            ensure!(live(), "选择已失效");
            let game = &row.game;
            if (!query.favorites || game.favorite)
                && (key.is_empty() || row.index.get_or_init(|| game.search_index()).contains(&key))
            {
                order.push(row);
            }
        }
        order.sort_by_cached_key(|row| {
            let game = &row.game;
            let time = match query.sort {
                PatchSort::Recent => game.access_key(),
                PatchSort::Added => Reverse(game.added),
                PatchSort::Name => Reverse(0),
            };
            (time, game.name.to_lowercase(), row.install)
        });
        let total = order.len();
        let start = cursor
            .saturating_sub(WINDOW / 2)
            .min(total.saturating_sub(WINDOW));
        let games = order
            .iter()
            .skip(start)
            .take(WINDOW)
            .map(|row| {
                let game = &row.game;
                (
                    row.install,
                    PatchGame {
                        id: game.id.clone(),
                        name: game.name.clone(),
                        cover: game.art.cover.clone(),
                        favorite: game.favorite,
                        detail: row.root.display().to_string(),
                        unavailable: row.reason.clone(),
                    },
                )
            })
            .collect();
        Ok(Games {
            start,
            total,
            games,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_is_global_order_is_stable_and_only_the_requested_window_leaves_session() -> Result<()>
    {
        let items = Candidates(
            (1u128..=203)
                .map(|i| {
                    let install = Uuid::from_u128(i);
                    Candidate {
                        install,
                        game: Game {
                            id: install.to_string(),
                            name: format!("Case {i:03}"),
                            favorite: i % 2 == 0,
                            added: i as i64,
                            last_played: if i == 1 { 999 } else { 0 },
                            aliases: vec![format!("tag {i}")],
                            ..Default::default()
                        },
                        root: "/library/game".into(),
                        reason: String::new(),
                        index: OnceLock::new(),
                    }
                })
                .collect(),
        );
        let mut query = PatchQuery::default();
        let page = items.page(&query, 0, &|| true)?;
        assert_eq!((page.total, page.start, page.games.len()), (203, 0, WINDOW));
        assert_eq!(page.games[0].0.as_u128(), 1);
        query.sort = PatchSort::Added;
        let page = items.page(&query, usize::MAX, &|| true)?;
        assert_eq!(page.start + page.games.len(), 203);
        assert_eq!(page.games.last().unwrap().0.as_u128(), 1);
        query.favorites = true;
        query.text = "TAG-202".into();
        let page = items.page(&query, 0, &|| true)?;
        assert_eq!(page.total, 1);
        assert_eq!(page.games[0].0.as_u128(), 202);
        assert!(items.page(&query, 0, &|| false).is_err());
        Ok(())
    }
}
