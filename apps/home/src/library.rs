use crate::catalog::SharedCatalog;
use std::{
    cell::Ref,
    cmp::{Ordering, Reverse},
    collections::{BTreeMap, BinaryHeap},
    time::{Duration, Instant},
};
use wdeck_protocol::{name_key, search_key, Game, GameAction, GameState, Nav, PlatformId, Runner};
use wdeck_ui::game_grid::{cell, GameGrid};
use wdeck_ui::scroll::{Axis, Drag, Pan, Surface};
use wdeck_ui::LibraryView;

#[derive(Debug, PartialEq)]
pub enum Gesture {
    Navigate(Nav),
    Fling(Surface, f32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeroAction {
    Play,
    Options,
    Stop,
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub struct Target {
    pub featured: bool,
    pub item: usize,
}
#[derive(Debug, PartialEq)]
pub struct GameTarget {
    id: String,
    action: GameAction,
    state: GameState,
}

impl GameTarget {
    pub fn new(game: &Game) -> Self {
        Self {
            id: game.id.clone(),
            action: game.primary_action(),
            state: game.state,
        }
    }

    pub fn matches(&self, game: &Game) -> bool {
        self.id == game.id && self.action == game.primary_action() && self.state == game.state
    }
}

#[derive(Debug, PartialEq)]
struct Hit {
    target: Target,
    slot: usize,
    input_context: i32,
    // The overflow entry has no installation or game command.
    game: Option<GameTarget>,
}
struct Press {
    pan: Pan,
    painted: Position,
    planned: Position,
    hit: Option<Hit>,
}
#[derive(Clone, Copy)]
struct Position {
    offset: f32,
    shift: f32,
    scroll: f32,
}
struct GridMark {
    id: String,
    index: usize,
    scroll: f32,
}
struct Bookmark {
    featured: Option<String>,
    grid: Option<GridMark>,
    featured_index: usize,
    top: bool,
}

#[derive(Default)]
pub struct Library {
    pub games: SharedCatalog,
    pub pending: bool,
    pub featured: Vec<usize>,
    pub grid: Vec<usize>,
    pub featured_index: usize,
    featured_game_index: usize,
    pub view: GameGrid,
    pub shift: f32,
    pub snap: f32,
    pub top: bool,
    hero: Option<HeroAction>,
    pub favorite: bool,
    pub sort: usize,
    pub filter: usize,
    pub platform: Option<PlatformId>,
    pub query: String,
    pub category: String,
    pub maker: Option<(String, String)>,
    last: Option<(Hit, Instant, f32, f32)>,
    pointer: Option<Press>,
    pub dragged: bool,
    pub direct: bool,
    lock: Option<(Nav, Instant)>,
    pub initial: bool,
    last_grid: Option<GridMark>,
    unfiltered: Option<Bookmark>,
    pending_view: Option<Bookmark>,
}
const BY_ACCESS: usize = 1;
const FEATURED_LIMIT: usize = 32;
pub const SORTS: [&str; 4] = ["游戏名称", "最后访问", "最近添加", "制作组"];
pub const FILTERS: [&str; 4] = ["全部", "已安装", "本地游戏", "Steam"];

pub fn can_stop(game: &Game) -> bool {
    game.state.stoppable && game.state.running && !game.state.starting
}

fn access_order(a: &Game, b: &Game) -> Ordering {
    a.access_key()
        .cmp(&b.access_key())
        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        .then_with(|| a.id.cmp(&b.id))
}

fn featured_games(games: &[Game], grid: &[usize]) -> Vec<usize> {
    let mut best = BinaryHeap::with_capacity(FEATURED_LIMIT.min(grid.len()));
    for &index in grid {
        let game = &games[index];
        let at = game.access_key();
        if best.len() == FEATURED_LIMIT && best.peek().is_some_and(|&(time, _, _, _)| at > time) {
            continue;
        }
        let rank = (at, game.name.to_lowercase(), game.id.as_str(), index);
        if best.len() < FEATURED_LIMIT {
            best.push(rank);
        } else if let Some(mut last) = best.peek_mut() {
            if rank < *last {
                *last = rank;
            }
        }
    }
    best.into_sorted_vec()
        .into_iter()
        .map(|(_, _, _, index)| index)
        .collect()
}

// An access can only promote an item. Anything after its old position is
// still in order, including the entries outside the featured window.
fn promote_access(
    order: &mut Vec<usize>,
    games: &[Game],
    index: usize,
    previous: Option<usize>,
    limit: usize,
) -> bool {
    let position = order[..previous.unwrap_or(order.len())]
        .partition_point(|&other| access_order(&games[other], &games[index]).is_lt());
    if previous == Some(position) || position >= limit {
        return false;
    }
    if let Some(previous) = previous {
        order.remove(previous);
    } else if order.len() == limit {
        order.pop();
    }
    order.insert(position, index);
    true
}

fn keep_index(order: &[usize], old_index: usize, selected: Option<usize>) -> usize {
    selected
        .and_then(|game| order.iter().position(|&index| index == game))
        .unwrap_or(old_index.min(order.len().saturating_sub(1)))
}

fn category(game: &Game) -> &str {
    if game.category.is_empty() {
        "OTHER"
    } else {
        &game.category
    }
}

// Legacy credits without a local ID are deliberately kept separate from
// homonyms. A creator filter includes all credited makers, not just the first.
fn credits(game: &Game) -> impl Iterator<Item = (String, &str)> {
    game.makers
        .iter()
        .map(|m| {
            (
                if m.id.is_empty() {
                    format!("name:{}", name_key(&m.name))
                } else {
                    m.id.clone()
                },
                m.name.as_str(),
            )
        })
        .chain(game.makers.is_empty().then(|| {
            if game.developer.is_empty() {
                ("unknown".to_owned(), "未填写制作组")
            } else {
                (
                    format!("name:{}", name_key(&game.developer)),
                    game.developer.as_str(),
                )
            }
        }))
}

impl Library {
    pub fn featured_len(&self) -> usize {
        self.featured.len() + usize::from(self.grid.len() > FEATURED_LIMIT && !self.favorite)
    }

    pub fn library_entry(&self) -> bool {
        self.top
            && self.featured_index == self.featured.len()
            && self.featured_len() > self.featured.len()
    }

    pub fn open_grid(&mut self) {
        self.cancel();
        if let Some(mark) = self.last_grid.take() {
            self.restore_grid(mark);
        }
        self.top = false;
        self.hero = None;
        self.reveal();
    }

    fn grid_mark(&self, scroll: f32) -> Option<GridMark> {
        Some(GridMark {
            id: self.games.borrow().rows[*self.grid.get(self.view.index)?]
                .id
                .clone(),
            index: self.view.index,
            scroll,
        })
    }

    fn restore_grid(&mut self, mark: GridMark) {
        self.view.index = self.anchor(&self.grid, Some(&mark.id), mark.index);
        self.view.column = self.view.index % self.view.cols();
        self.view.scroll = mark.scroll;
        self.view.reveal(self.grid.len());
    }

    fn first_row(&mut self) {
        let column = self
            .featured_index
            .saturating_sub(self.shift.round() as usize)
            .min(self.view.cols() - 1);
        self.view.scroll = 0.;
        self.view.focus(self.grid.len(), column);
    }

    pub fn hero_action(&self) -> Option<HeroAction> {
        self.hero.filter(|_| self.top)
    }

    pub fn can_jump_featured(&self) -> bool {
        !self.featured.is_empty() && (!self.top || self.featured_index != 0 || self.hero.is_some())
    }

    pub fn select(&self) -> Option<Ref<'_, Game>> {
        let i = if self.top {
            self.featured.get(self.featured_index)
        } else {
            self.grid.get(self.view.index)
        }?;
        Some(Ref::map(self.games.borrow(), |catalog| &catalog.rows[*i]))
    }

    #[cfg(test)]
    pub fn set_state(&mut self, id: &str, state: GameState) {
        if self.games.borrow_mut().set_state(id, state) {
            self.state_changed(id);
        }
    }
    pub fn state_changed(&mut self, id: &str) {
        // A transient change (for example start, then cancel) also
        // invalidates a pending command. Keep active pans intact.
        let changed = |hit: &Hit| hit.game.as_ref().is_some_and(|old| old.id == id);
        if self.last.as_ref().is_some_and(|(hit, ..)| changed(hit)) {
            self.last = None;
        }
        if let Some(p) = self.pointer.as_mut() {
            if p.hit.as_ref().is_some_and(changed) {
                p.hit = None;
                self.last = None;
            }
        }
        self.adjust_hero();
    }

    #[cfg(test)]
    fn visit(&mut self, id: &str, at: i64) -> bool {
        let index = self.games.borrow_mut().visit(id, at);
        index.is_some_and(|i| self.promote(i))
    }

    pub fn promote(&mut self, index: usize) -> bool {
        if self.favorite && self.sort != BY_ACCESS {
            return false;
        }
        let Some(grid_position) = self.grid.iter().position(|&i| i == index) else {
            return false;
        };
        let selected_grid = self.grid.get(self.view.index).copied();
        let selected_featured = self.featured.get(self.featured_index).copied();
        let remembered_game = self.featured.get(self.featured_game_index).copied();
        let grid_changed = self.sort == BY_ACCESS
            && promote_access(
                &mut self.grid,
                &self.games.borrow().rows,
                index,
                Some(grid_position),
                usize::MAX,
            );
        let featured_position = self.featured.iter().position(|&i| i == index);
        let featured_changed = !self.favorite
            && promote_access(
                &mut self.featured,
                &self.games.borrow().rows,
                index,
                featured_position,
                FEATURED_LIMIT,
            );
        if !grid_changed && !featured_changed {
            return false;
        }
        if grid_changed {
            self.view.index = keep_index(&self.grid, self.view.index, selected_grid);
        }
        if featured_changed {
            self.featured_game_index =
                keep_index(&self.featured, self.featured_game_index, remembered_game);
            if selected_featured.is_some() {
                self.featured_index =
                    keep_index(&self.featured, self.featured_index, selected_featured);
                if self.featured.get(self.featured_index).copied() != selected_featured {
                    self.hero = None;
                    self.direct |= self.top;
                }
            }
        }
        let moving = self.pointer.is_some() || self.dragged;
        let interrupted = moving
            && ((self.tracking(true) && featured_changed)
                || (self.tracking(false) && grid_changed));
        if !moving || interrupted {
            self.cancel();
            self.reveal();
        }
        interrupted
    }

    fn adjust_hero(&mut self) {
        if self.hero.is_some() && self.select().as_deref().is_some_and(Game::importing) {
            self.hero = Some(HeroAction::Play);
        } else if self.hero == Some(HeroAction::Stop)
            && !self.select().as_deref().is_some_and(can_stop)
        {
            self.hero = Some(HeroAction::Options);
        }
    }

    pub fn filtered(&self) -> bool {
        !self.query.is_empty()
            || self.filter != 0
            || self.platform.is_some()
            || !self.category.is_empty()
            || self.maker.is_some()
    }

    pub fn clear_conditions(&mut self) {
        self.apply_conditions(String::new(), 0, None, String::new(), None);
    }

    pub fn maker_options(&self) -> Vec<(String, String)> {
        let mut names = BTreeMap::new();
        for game in self
            .games
            .borrow()
            .rows
            .iter()
            .filter(|g| !g.hidden && (!self.favorite || g.favorite))
        {
            for (key, name) in credits(game) {
                names.entry(key).or_insert_with(|| name.to_owned());
            }
        }
        let mut sorted: Vec<_> = names.into_iter().collect();
        sorted.sort_by_cached_key(|(_, name)| name_key(name));
        sorted
    }

    pub fn platform_condition(&mut self, platform: Option<PlatformId>) {
        self.apply_conditions(
            self.query.clone(),
            self.filter,
            platform,
            self.category.clone(),
            self.maker.clone(),
        );
    }

    pub fn category_condition(&mut self, category: String) {
        self.apply_conditions(
            self.query.clone(),
            self.filter,
            self.platform,
            category,
            self.maker.clone(),
        );
    }

    pub fn maker_condition(&mut self, maker: Option<(String, String)>) {
        self.apply_conditions(
            self.query.clone(),
            self.filter,
            self.platform,
            self.category.clone(),
            maker,
        );
    }

    pub fn filter_label(&self) -> String {
        let mut words = Vec::new();
        if self.filter != 0 {
            words.push(FILTERS[self.filter]);
        }
        if let Some(platform) = self.platform {
            words.push(platform.label());
        }
        if !self.category.is_empty() {
            words.push(&self.category);
        }
        if let Some((_, name)) = &self.maker {
            words.push(name);
        }
        if words.is_empty() {
            return FILTERS[0].to_owned();
        }
        let label = words.join(" · ");
        if label.chars().count() > 14 {
            format!("{}…", label.chars().take(13).collect::<String>())
        } else {
            label
        }
    }

    pub fn conditions(&mut self, query: String, filter: usize) {
        self.apply_conditions(
            query,
            filter,
            self.platform,
            self.category.clone(),
            self.maker.clone(),
        );
    }

    fn bookmark(&mut self) -> Bookmark {
        Bookmark {
            featured: self
                .featured
                .get(self.featured_index)
                .map(|&i| self.games.borrow().rows[i].id.clone()),
            grid: self
                .last_grid
                .take()
                .or_else(|| self.grid_mark(self.view.scroll)),
            featured_index: self.featured_index,
            top: self.top,
        }
    }

    fn restore_bookmark(&mut self, saved: Bookmark) {
        self.featured_index = self.anchor(
            &self.featured,
            saved.featured.as_deref(),
            saved.featured_index,
        );
        self.top = saved.top && !self.featured.is_empty();
        if let Some(mark) = saved.grid {
            self.restore_grid(mark);
            if self.top {
                self.last_grid = self.grid_mark(self.view.scroll);
            }
        }
    }

    fn apply_conditions(
        &mut self,
        query: String,
        filter: usize,
        platform: Option<PlatformId>,
        category: String,
        maker: Option<(String, String)>,
    ) {
        let query = query.trim();
        let active = !query.is_empty()
            || filter != 0
            || platform.is_some()
            || !category.is_empty()
            || maker.is_some();
        self.cancel();
        self.pending_view = None;
        if !self.filtered() && active {
            self.unfiltered = Some(self.bookmark());
        }
        self.query = query.to_owned();
        self.filter = filter;
        self.platform = platform;
        self.category = category;
        self.maker = maker;
        self.project(None);
        self.last_grid = None;
        if active {
            self.top = false;
            self.view.index = 0;
            self.view.scroll = 0.;
        } else if let Some(saved) = self.unfiltered.take() {
            self.restore_bookmark(saved);
        }
        self.view.column = self.view.index % self.view.cols();
        self.reveal();
    }

    fn anchor(&self, list: &[usize], id: Option<&str>, old: usize) -> usize {
        id.and_then(|id| self.games.borrow().by_id.get(id).copied())
            .and_then(|row| list.iter().position(|&i| i == row))
            .unwrap_or(old.min(list.len().saturating_sub(1)))
    }

    #[cfg(test)]
    pub fn reconcile(&mut self, games: Option<Vec<Game>>) -> bool {
        let next = games.map(|rows| self.games.borrow().replace(rows));
        self.project(next)
    }

    pub fn project(&mut self, next: Option<SharedCatalog>) -> bool {
        let q = search_key(&self.query);
        let pending = !q.is_empty() && next.as_ref().unwrap_or(&self.games).borrow().cold();
        // A replacement may temporarily remove all selectable rows. Keep
        // each view's last complete position across consecutive replacements.
        if pending && next.is_some() && !self.pending && !self.grid.is_empty() {
            self.pending_view = Some(self.bookmark());
        }
        self.pending = pending;
        let previous = next.map(|next| std::mem::replace(&mut self.games, next));
        let current = self.games.clone();
        let catalog = current.borrow();
        let games = &catalog.rows;
        let old = previous.as_ref().unwrap_or(&current).borrow();
        let old_games = &old.rows;
        if previous.is_some() {
            let changed = |hit: &Hit| {
                hit.game.as_ref().is_some_and(|target| {
                    catalog
                        .by_id
                        .get(&target.id)
                        .is_none_or(|&i| !target.matches(&games[i]))
                })
            };
            if self.last.as_ref().is_some_and(|(hit, ..)| changed(hit)) {
                self.last = None;
            }
            if let Some(press) = &mut self.pointer {
                if press.hit.as_ref().is_some_and(changed) {
                    press.hit = None;
                }
            }
        }
        let old_featured = self
            .featured
            .get(self.featured_index)
            .map(|i| old_games[*i].id.as_str());
        let old_entry = self.library_entry();
        let old_game = self
            .featured
            .get(self.featured_game_index)
            .map(|&i| old_games[i].id.as_str());
        let old_grid = self
            .grid
            .get(self.view.index)
            .map(|i| old_games[*i].id.as_str());
        let mut grid: Vec<_> = games
            .iter()
            .take(if self.pending { 0 } else { games.len() })
            .enumerate()
            .filter(|(i, g)| {
                !g.hidden
                    && (!self.favorite || g.favorite)
                    && match self.filter {
                        1 => g.available,
                        2 => g.runner != Runner::Steam,
                        3 => g.runner == Runner::Steam,
                        _ => true,
                    }
                    && self
                        .platform
                        .is_none_or(|platform| g.runner.platform() == Some(platform))
                    && (self.category.is_empty() || category(g) == self.category)
                    && self
                        .maker
                        .as_ref()
                        .is_none_or(|(key, _)| credits(g).any(|(k, _)| &k == key))
                    && (q.is_empty()
                        || catalog.search[*i]
                            .get_or_init(|| g.search_index())
                            .contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
        grid.sort_by_cached_key(|&i| {
            let g = &games[i];
            (
                match self.sort {
                    BY_ACCESS => g.access_key(),
                    2 => Reverse(g.added),
                    _ => Reverse(0),
                },
                if self.sort == 3 {
                    g.developer.to_lowercase()
                } else {
                    String::new()
                },
                g.name.to_lowercase(),
                g.id.as_str(),
            )
        });
        let featured = if self.favorite {
            Vec::new()
        } else if self.sort == BY_ACCESS {
            grid[..grid.len().min(FEATURED_LIMIT)].to_vec()
        } else {
            featured_games(games, &grid)
        };
        let moving = self.pointer.is_some() || self.dragged;
        let changed = |old: &[usize], new: &[usize]| {
            !old.iter()
                .map(|&i| &old_games[i].id)
                .eq(new.iter().map(|&i| &games[i].id))
        };
        // Both lists are on-screen while crossing between the two pages.
        let interrupted = moving
            && (self.featured.is_empty() != featured.is_empty()
                || (self.grid.len() > FEATURED_LIMIT) != (grid.len() > FEATURED_LIMIT)
                || (self.tracking(true) && changed(&self.featured, &featured))
                || (self.tracking(false) && changed(&self.grid, &grid)));

        self.view.index = self.anchor(&grid, old_grid, self.view.index);
        self.featured_game_index = self.anchor(&featured, old_game, self.featured_game_index);
        self.featured_index = if old_entry && grid.len() > FEATURED_LIMIT {
            featured.len()
        } else {
            self.anchor(&featured, old_featured, self.featured_index)
        };
        if featured
            .get(self.featured_index)
            .map(|&i| games[i].id.as_str())
            != old_featured
        {
            self.hero = None;
        }
        self.direct |= (old_entry && grid.len() <= FEATURED_LIMIT)
            || (self.top
                && !old_entry
                && old_featured.is_some()
                && featured
                    .get(self.featured_index)
                    .map(|&i| games[i].id.as_str())
                    != old_featured)
            || (!self.top
                && old_grid.is_some()
                && grid.get(self.view.index).map(|&i| games[i].id.as_str()) != old_grid);
        self.grid = grid;
        self.featured = featured;
        if !self.initial && !self.grid.is_empty() {
            self.top = !self.featured.is_empty();
            self.initial = true;
        }
        self.top &= !self.featured.is_empty();
        if !self.pending {
            if let Some(saved) = self.pending_view.take() {
                self.restore_bookmark(saved);
            }
        }
        self.adjust_hero();
        if !moving || interrupted {
            self.cancel();
            self.reveal();
        }
        interrupted
    }
    pub fn resize(&mut self, w: f32, h: f32) {
        if self.view.resize(w, h) {
            self.direct = true;
            self.cancel();
            self.view.column = self.view.index % self.view.cols();
            self.reveal();
        }
    }
    fn strip(&self) -> Axis {
        Axis::new(self.featured_len(), self.view.cols() as f32)
    }
    pub fn window(&self) -> std::ops::Range<usize> {
        self.view.window(self.grid.len())
    }
    pub fn featured_window(&self) -> std::ops::Range<usize> {
        self.strip().window(self.shift, 5)
    }
    fn remember_featured(&mut self) {
        if self.top && self.featured_index < self.featured.len() {
            self.featured_game_index = self.featured_index;
        }
    }
    pub fn reveal(&mut self) {
        self.remember_featured();
        if !self.top {
            self.hero = None;
        }
        self.snap = if self.top { 0. } else { 1. };
        self.view.reveal(self.grid.len());
        self.shift = self.strip().centered(self.featured_index);
    }
    pub fn cancel(&mut self) {
        self.last = None;
        if let Some(p) = self.pointer.take() {
            self.shift = p.planned.shift;
            self.snap = p.planned.offset;
            self.view.scroll = p.planned.scroll;
        }
        self.dragged = false;
        self.lock = None;
    }
    // During a page animation snap already names the destination, but a
    // finger can still be holding a card on the outgoing page.
    fn tracking(&self, featured: bool) -> bool {
        let visible = if featured {
            self.snap < 1.
        } else {
            self.snap > 0.
        };
        visible
            || self
                .pointer
                .as_ref()
                .and_then(|p| p.hit.as_ref())
                .is_some_and(|hit| hit.target.featured == featured)
    }
    pub fn nav(&mut self, nav: Nav) {
        self.navigate(nav, false);
    }
    pub fn navigate(&mut self, nav: Nav, reversing: bool) {
        let now = Instant::now();
        if self.lock.is_some_and(|(old, t)| old == nav && now < t) {
            return;
        }
        self.cancel();
        if nav == Nav::Lt && !self.can_jump_featured() {
            return;
        }
        self.direct = false;
        let n = self.grid.len();
        let was = self.top;
        if nav == Nav::Lt {
            self.hero = None;
            self.top = true;
            if was {
                // A long jump replaces the strip's visible window. Snap both
                // the viewport and ring instead of crossing unloaded tiles.
                self.direct = !self.featured_window().contains(&0);
                self.featured_index = 0;
            } else if self.library_entry() {
                self.featured_index = self
                    .featured_game_index
                    .min(self.featured.len().saturating_sub(1));
            }
        }
        if self.top {
            match nav {
                Nav::Up if !self.library_entry() => {
                    self.hero.get_or_insert(HeroAction::Play);
                }
                Nav::Left if self.hero.is_some() => {
                    self.hero = Some(if self.hero == Some(HeroAction::Stop) {
                        HeroAction::Options
                    } else {
                        HeroAction::Play
                    });
                }
                Nav::Right
                    if self.hero.is_some()
                        && self.select().as_deref().is_some_and(Game::importing) => {}
                Nav::Right if self.hero.is_some() => {
                    self.hero = Some(
                        if self.hero != Some(HeroAction::Play)
                            && self.select().as_deref().is_some_and(can_stop)
                        {
                            HeroAction::Stop
                        } else {
                            HeroAction::Options
                        },
                    );
                }
                Nav::Down | Nav::B if self.hero.is_some() => self.hero = None,
                Nav::Left => self.featured_index = self.featured_index.saturating_sub(1),
                Nav::Right => {
                    self.featured_index =
                        (self.featured_index + 1).min(self.featured_len().saturating_sub(1))
                }
                Nav::Down | Nav::Rt => {
                    if reversing {
                        self.view.follow(n);
                    } else {
                        self.first_row();
                    }
                    self.top = false;
                }
                _ => {}
            }
        } else if self.view.navigate(n, nav) && !self.featured.is_empty() {
            self.top = true;
            self.view.scroll = 0.;
        }
        if was != self.top {
            self.last_grid = if self.top {
                self.grid_mark(self.view.scroll)
            } else {
                None
            };
            if nav != Nav::Rt {
                self.lock = Some((nav, now + Duration::from_millis(240)));
            }
        }
        self.reveal();
    }
    fn coord(&self, view: &LibraryView, x: f32, y: f32) -> Option<Hit> {
        if !(0.0..view.grid.width).contains(&x) || !(0.0..view.grid.height).contains(&y) {
            return None;
        }
        let (featured, item, slot, index) = if y < view.grid.clip_y {
            if !(0.0..view.grid.th).contains(&(y - view.featured_y)) {
                return None;
            }
            let item = cell(x - view.featured_x, view.grid.pitch, view.grid.tw)?;
            let slot = item.checked_sub(view.featured_first as usize)?;
            let window = self.featured_window();
            if slot >= view.featured_count as usize
                || !window.contains(&item)
                || slot != item - window.start
            {
                return None;
            }
            (true, item, slot, self.featured.get(item))
        } else {
            let (item, slot) = self.view.hit(self.grid.len(), &view.grid, x, y)?;
            (false, item, slot, Some(self.grid.get(item)?))
        };
        let game = index.map(|&i| GameTarget::new(&self.games.borrow().rows[i]));
        Some(Hit {
            target: Target { featured, item },
            slot,
            input_context: view.input_context,
            game,
        })
    }
    fn focus(&mut self, t: Target) {
        self.direct = false;
        self.hero = None;
        if t.featured && !self.top {
            self.last_grid = self.grid_mark(self.view.scroll);
        }
        self.top = t.featured;
        self.snap = if self.top { 0. } else { 1. };
        if self.top {
            self.featured_index = t.item;
            self.shift = self.strip().reveal(self.shift, t.item);
        } else {
            self.last_grid = None;
            self.view.focus(self.grid.len(), t.item);
        }
        self.remember_featured();
    }
    pub fn wheel(&mut self, dx: f32, dy: f32, reversing: bool) {
        self.cancel();
        self.hero = None;
        if self.top && dy > 0. && dy.abs() >= dx.abs() {
            return;
        }
        if self.top && dx.abs() > dy.abs() {
            self.nav(if dx > 0. { Nav::Left } else { Nav::Right });
        } else if dy.abs() > 0. {
            if self.top || (self.view.scroll == 0. && dy > 0.) {
                self.navigate(if dy < 0. { Nav::Down } else { Nav::Up }, reversing);
            } else {
                self.view.wheel(self.grid.len(), dy);
            }
        }
    }
    pub fn scroll(&mut self, surface: Surface, pixels: f32) -> bool {
        match surface {
            Surface::LibraryFeatured if self.top => {
                let old = self.shift;
                let axis = self.strip();
                self.shift = axis.clamp(old + pixels / self.view.pitch());
                self.featured_index = axis.follow(self.shift, self.featured_index);
                self.remember_featured();
                self.shift != old
            }
            Surface::LibraryGrid if !self.top => self.view.scroll_by(self.grid.len(), pixels),
            _ => false,
        }
    }
    pub fn finish_scroll(&mut self, surface: Surface) {
        self.dragged = false;
        if surface == Surface::LibraryFeatured {
            let axis = self.strip();
            self.shift = axis.snap(self.shift);
            self.featured_index = axis.follow(self.shift, self.featured_index);
            self.remember_featured();
        }
    }
    fn vertical_pan(&mut self, start: Position, dy: f32) {
        let height = self.view.height;
        let line = self.view.line();
        self.shift = start.shift;
        // A partially visible grid moves with its page. Consume its depth
        // before moving the page only when starting within the open grid.
        let depth = if start.offset == 1. {
            start.scroll * line
        } else {
            0.
        };
        let distance = start.offset * height + depth + dy;
        self.snap = (distance / height).clamp(if self.featured.is_empty() { 1. } else { 0. }, 1.);
        let pixels = if start.offset == 0. {
            0.
        } else if start.offset < 1. {
            start.scroll * line + (distance - height).max(0.)
        } else {
            distance - height
        };
        self.view.drag_to(self.grid.len(), pixels);
    }

    pub fn pointer_input(
        &mut self,
        view: &LibraryView,
        mode: &str,
        x: f32,
        y: f32,
        now: Instant,
    ) -> Option<Gesture> {
        // ScrollPress has already stopped a fling. Until a matching frame
        // exists, do not move focus, arm a tap, or guess a drag origin.
        let continuing_pan = self.dragged && matches!(mode, "move" | "up");
        if !continuing_pan && (!view.valid || view.favorites != self.favorite) {
            self.cancel();
            return None;
        }
        match mode {
            "context" => {
                self.cancel();
                let hit = self.coord(view, x, y)?;
                self.focus(hit.target);
                Some(Gesture::Navigate(Nav::Y))
            }
            "down" | "brake" => {
                self.direct = true;
                self.hero = None;
                let hit = if mode == "down" {
                    self.coord(view, x, y)
                } else {
                    None
                };
                if hit.is_none() {
                    self.last = None;
                }
                self.pointer = Some(Press {
                    pan: Pan::new_at(x, y, now),
                    painted: Position {
                        offset: view.progress,
                        shift: view.shift,
                        scroll: view.grid.scroll,
                    },
                    planned: Position {
                        offset: self.snap,
                        shift: self.shift,
                        scroll: self.view.scroll,
                    },
                    hit,
                });
                None
            }
            "move" | "up" => {
                let mut p = self.pointer.take()?;
                let release = mode == "up";
                let drag = p.pan.update_at(x, y, now);
                self.dragged = !release && drag.is_some();
                if let Some(drag) = drag {
                    self.last = None;
                    p.hit = None;
                    match drag {
                        Drag::Horizontal(dx) if self.top => {
                            let axis = self.strip();
                            let page = if release { p.planned } else { p.painted };
                            self.snap = page.offset;
                            self.view.scroll = page.scroll;
                            self.shift = axis.clamp(p.painted.shift + dx / self.view.pitch());
                            if release {
                                let speed = p.pan.velocity(now);
                                if speed != 0. {
                                    return Some(Gesture::Fling(Surface::LibraryFeatured, speed));
                                }
                                self.finish_scroll(Surface::LibraryFeatured);
                            }
                        }
                        Drag::Horizontal(_) => {}
                        Drag::Vertical(dy) => {
                            let start = p.painted;
                            self.vertical_pan(start, dy);
                            if release {
                                let quick = p.pan.quick(now)
                                    && dy.abs() > 40.
                                    && (start.offset < 1. || start.scroll <= 0.1);
                                let was = self.top;
                                self.top = !self.featured.is_empty()
                                    && (self.snap < 1. || self.view.scroll < 0.01)
                                    && if quick { dy < 0. } else { self.snap < 0.5 };
                                self.snap = if self.top { 0. } else { 1. };
                                if self.top {
                                    if !was {
                                        self.last_grid = self.grid_mark(p.planned.scroll);
                                    }
                                } else if start.offset == 0. {
                                    self.first_row();
                                    self.last_grid = None;
                                } else {
                                    self.last_grid = None;
                                    self.view.follow(self.grid.len());
                                    let speed = p.pan.velocity(now);
                                    if start.offset == 1. && speed != 0. {
                                        return Some(Gesture::Fling(Surface::LibraryGrid, speed));
                                    }
                                }
                            }
                        }
                    }
                    if !release {
                        self.pointer = Some(p);
                    }
                    return None;
                }
                if !release {
                    self.pointer = Some(p);
                    return None;
                }
                let hit = p.hit?;
                if !p.pan.tap(now) || self.coord(view, x, y).as_ref() != Some(&hit) {
                    self.last = None;
                    return None;
                }
                self.focus(hit.target);
                if self.library_entry() {
                    self.open_grid();
                    return None;
                }
                if self.last.as_ref().is_some_and(|(prev, end, sx, sy)| {
                    hit == *prev
                        && now.duration_since(*end).as_millis() <= 365
                        && (x - sx).hypot(y - sy) < 14.
                }) {
                    self.last = None;
                    return Some(Gesture::Navigate(Nav::A));
                }
                self.last = Some((hit, now, x, y));
                None
            }
            _ => {
                self.cancel();
                None
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    impl Library {
        fn settled(&self) -> LibraryView {
            let grid_clip = if self.featured.is_empty() {
                69.
            } else {
                (1. - self.snap) * self.view.height + 69.
            };
            LibraryView {
                valid: true,
                favorites: self.favorite,
                progress: self.snap,
                shift: self.shift,
                featured_x: 36. - self.shift * self.view.pitch(),
                featured_y: self.view.height
                    - self.view.tile_height()
                    - 28.
                    - self.snap * self.view.height,
                featured_first: self.featured_window().start as i32,
                featured_count: self.featured_window().len() as i32,
                grid: wdeck_ui::GridViewport {
                    width: self.view.cols() as f32 * self.view.pitch() + 56.,
                    height: self.view.height,
                    pitch: self.view.pitch(),
                    line: self.view.line(),
                    tw: self.view.pitch() - 16.,
                    th: self.view.tile_height(),
                    x: 36.,
                    y: grid_clip + 5. - self.view.scroll * self.view.line(),
                    clip_y: grid_clip,
                    scroll: self.view.scroll,
                    first: self.window().start as i32,
                    count: self.window().len() as i32,
                },
                ..Default::default()
            }
        }
        fn gesture(&mut self, mode: &str, x: f32, y: f32) -> Option<Gesture> {
            self.gesture_at(mode, x, y, Instant::now())
        }
        fn gesture_at(&mut self, mode: &str, x: f32, y: f32, now: Instant) -> Option<Gesture> {
            self.pointer_input(&self.settled(), mode, x, y, now)
        }
    }
    fn lib(n: usize) -> Library {
        let mut l = Library::default();
        l.resize(960., 426.);
        l.reconcile(Some(
            (0..n)
                .map(|i| Game {
                    id: i.to_string(),
                    name: format!("item {i:04}"),
                    last_played: if i < 12 { (16 - i) as i64 } else { 0 },
                    ..Default::default()
                })
                .collect(),
        ));
        l
    }
    fn back_from_depth() -> Library {
        let mut l = lib(200);
        for _ in 0..6 {
            l.nav(Nav::Right);
        }
        l.nav(Nav::Down);
        l.cancel();
        for _ in 0..11 {
            l.nav(Nav::Down);
        }
        assert!(l.view.scroll > 9.);
        l.nav(Nav::Lt);
        l
    }

    #[test]
    #[ignore = "local library update timing"]
    fn compare_library_updates() {
        // Keep catalog replacement and filtering out of the navigation sample.
        for count in [200, 1_000, 5_000] {
            let mut l = lib(count);
            let mut favorites = Library {
                favorite: true,
                ..Library::default()
            };
            favorites.resize(960., 426.);
            for (i, g) in l.games.borrow_mut().rows.iter_mut().enumerate() {
                g.favorite = i % 3 == 0;
            }
            let mut updates = Vec::new();
            let mut searches = Vec::new();
            let mut indexer = None;
            let mut turns = Vec::new();
            for _ in 0..31 {
                let items = l.games.borrow().rows.clone();
                let start = Instant::now();
                let shared = l.games.borrow().replace(items);
                l.project(Some(shared.clone()));
                favorites.project(Some(shared));
                updates.push(start.elapsed().as_micros());
                assert_eq!(favorites.grid.len(), count.div_ceil(3));
                let start = Instant::now();
                l.conditions("item 000".into(), 0);
                if l.pending {
                    let dispatch = start.elapsed().as_micros();
                    indexer
                        .get_or_insert_with(crate::catalog::Indexer::new)
                        .request(&l.games.borrow());
                    let submit = start.elapsed().as_micros();
                    while l
                        .games
                        .borrow()
                        .search
                        .iter()
                        .any(|index| index.get().is_none())
                    {
                        assert!(start.elapsed() < Duration::from_secs(30));
                        std::thread::sleep(Duration::from_micros(100));
                    }
                    l.project(None);
                    eprintln!(
                        "count={count} cold_dispatch_us={dispatch} submit_us={submit} result_us={}",
                        start.elapsed().as_micros()
                    );
                }
                assert_eq!(l.grid.len(), 10);
                l.clear_conditions();
                searches.push(start.elapsed().as_micros());
                let start = Instant::now();
                for _ in 0..100 {
                    l.nav(Nav::Down);
                    l.nav(Nav::Lt);
                }
                turns.push(start.elapsed().as_micros());
                assert!(l.top);
            }
            for (name, mut times) in [
                ("catalog", updates),
                ("filter", searches),
                ("100 round trips", turns),
            ] {
                let first = times.remove(0);
                times.sort_unstable();
                println!(
                    "{count} {name} in us: first {first}, p50 {}, p95 {}",
                    times[14], times[28]
                );
            }
        }
    }

    #[test]
    fn featured_swipe_starts_at_zero_and_commits_the_same_column_as_down() {
        let mut l = back_from_depth();
        l.gesture("down", 370., 310.);
        l.gesture("move", 372., 300.);
        assert!((l.snap - 10. / 426.).abs() < 0.001, "progress {}", l.snap);
        assert_eq!(l.view.scroll, 0.);
        l.gesture("up", 370., 34.);
        assert!(!l.top);
        assert_eq!((l.view.index, l.view.column, l.view.scroll), (3, 3, 0.));
    }

    #[test]
    fn featured_tiny_drag_cancel_and_horizontal_leave_the_deep_link_intact() {
        for horizontal in [false, true] {
            let mut l = back_from_depth();
            let depth = l.view.scroll;
            l.gesture("down", 370., 310.);
            if horizontal {
                l.gesture("move", 289., 300.);
                l.gesture("up", 289., 300.);
            } else {
                l.gesture("move", 370., 220.);
                l.cancel();
                l.gesture("down", 370., 310.);
                l.gesture("up", 370., 300.);
            }
            assert!(l.top);
            for _ in 0..32 {
                l.nav(Nav::Right);
            }
            assert!(l.library_entry());
            l.open_grid();
            assert_eq!((l.view.index, l.view.scroll), (80, depth));
        }
    }

    #[test]
    fn overflow_reanchors_after_catalog_filter_and_column_changes() {
        let mut l = back_from_depth();
        l.conditions("missing".into(), 0);
        assert!(l.grid.is_empty());
        let mut games = l.games.borrow().rows.clone();
        games.push(Game {
            id: "new".into(),
            name: "first".into(),
            ..Default::default()
        });
        l.reconcile(Some(games));
        l.clear_conditions();
        l.resize(840., 426.);
        assert_eq!(l.view.cols(), 6);
        l.open_grid();
        assert_eq!(l.select().unwrap().id, "80");
        assert_eq!((l.view.index, l.view.column), (81, 3));
        assert!(l.window().contains(&81));
        l.nav(Nav::Lt);
        let games = l
            .games
            .borrow()
            .rows
            .iter()
            .filter(|g| g.id != "80")
            .cloned()
            .collect();
        l.reconcile(Some(games));
        l.open_grid();
        assert_eq!(l.select().unwrap().id, "81");
        assert_eq!(l.view.index, 81);
        l.nav(Nav::Lt);
        let rows = l.games.borrow().rows[..40].to_vec();
        l.reconcile(Some(rows));
        l.open_grid();
        assert_eq!(l.view.index, 39);
        assert!(l.window().contains(&39));
        l.reconcile(Some(vec![]));
        l.nav(Nav::Rt);
        assert_eq!((l.view.index, l.view.scroll), (0, 0.));
    }

    #[test]
    fn deep_reversal_preserves_the_visible_grid_but_reentry_starts_at_the_top() {
        let mut l = back_from_depth();
        let depth = l.view.scroll;
        l.navigate(Nav::Down, true);
        assert_eq!((l.view.index, l.view.scroll), (80, depth));
        l.nav(Nav::Lt);
        l.nav(Nav::Rt);
        assert_eq!((l.view.index, l.view.scroll), (3, 0.));
        l.nav(Nav::Rt);
        assert_eq!(l.view.index, 17);
        l.nav(Nav::Lt);
        l.wheel(0., -100., false);
        assert_eq!((l.view.index, l.view.scroll), (3, 0.));
    }

    #[test]
    fn wheel_reverses_the_visible_return_without_replacing_the_grid() {
        let mut l = back_from_depth();
        let visible = (l.view.index, l.view.scroll, l.window());
        l.wheel(0., -100., true);
        assert!(!l.top);
        assert_eq!((l.view.index, l.view.scroll, l.window()), visible);
        l.nav(Nav::Lt);
        l.wheel(0., -100., false);
        assert_eq!((l.view.index, l.view.scroll), (3, 0.));
    }

    #[test]
    fn pan_takes_the_painted_transition_and_cancel_restores_the_planned_target() {
        let mut l = back_from_depth();
        let depth = l.view.scroll;
        l.snap = 0.44;
        l.shift = 2.5;
        l.view.scroll = depth - 0.25;
        let painted = l.settled();
        l.reveal();
        l.view.scroll = depth;
        let now = Instant::now();
        l.pointer_input(&painted, "down", 370., 310., now);
        l.pointer_input(&painted, "move", 370., 300., now);
        assert!((l.snap - (0.44 + 10. / 426.)).abs() < 0.001);
        assert!((l.view.scroll - (depth - 0.25)).abs() < 0.001);
        assert_eq!(l.shift, 2.5);
        l.cancel();
        assert_eq!((l.snap, l.shift, l.view.scroll), (0., 3., depth));
    }

    #[test]
    fn platform_filter_composes_and_invalidation_preserves_the_selected_installation() {
        let mut library = lib(4);
        let mut games = library.games.borrow().rows.clone();
        for game in &mut games[..2] {
            game.runner = Runner::Emulated(PlatformId::Switch2);
            game.category = "RPG".into();
        }
        games[1].available = true;
        games[2].runner = Runner::Steam;
        library.reconcile(Some(games.clone()));
        library.conditions("ns2".into(), 2);
        assert_eq!(library.grid.len(), 2);
        library.platform_condition(Some(PlatformId::Switch2));
        library.category_condition("RPG".into());
        library.conditions("Switch2".into(), 1);
        assert_eq!(library.select().unwrap().id, "1");
        games.reverse();
        library.reconcile(Some(games.clone()));
        assert_eq!(library.select().unwrap().id, "1");
        games[2].runner = Runner::Native;
        library.reconcile(Some(games));
        assert!(library.grid.is_empty());
        library.platform_condition(None);
        assert!(
            library.grid.is_empty(),
            "stale search hit for a native game"
        );
        library.clear_conditions();
        assert!(!library.filtered());
        assert_eq!(library.grid.len(), 4);
    }

    #[test]
    fn type_and_credit_filters_compose_with_search_and_survive_reordering() {
        let mut l = lib(5);
        let mut games = l.games.borrow().rows.clone();
        let am = wdeck_protocol::Maker {
            id: "studio-a".into(),
            name: "同名".into(),
            aliases: vec!["ほしぞら".into()],
            ..Default::default()
        };
        let mut bm = am.clone();
        bm.id = "studio-b".into();
        bm.aliases.clear();
        games[0].category = "VN".into();
        games[0].name = "雾港来信".into();
        games[0].aliases = vec!["Mist Port".into()];
        games[0].makers = vec![bm.clone(), am.clone()];
        games[1].category = "VN".into();
        games[1].makers = vec![bm];
        games[2].category = "RPG".into();
        games[2].makers = vec![am];
        games[3].developer = "Legacy Studio".into();
        games[4].developer = "Hidden".into();
        games[4].hidden = true;
        l.reconcile(Some(games.clone()));
        let options = l.maker_options();
        assert_eq!(options.len(), 3);
        l.conditions("hoshizora".into(), 0);
        assert_eq!(l.grid.len(), 2);
        l.category_condition("VN".into());
        assert_eq!(l.grid.len(), 1);
        l.conditions(String::new(), 0);
        assert_eq!(l.grid.len(), 2);
        l.maker_condition(options.into_iter().find(|(id, _)| id == "studio-a"));
        assert_eq!(l.grid.len(), 1);
        assert_eq!(l.select().unwrap().name, "雾港来信");
        l.conditions("wglx".into(), 0);
        assert_eq!(l.grid.len(), 1);
        l.conditions("mist-port".into(), 0);
        assert_eq!(l.grid.len(), 1);
        games.reverse();
        l.reconcile(Some(games.clone()));
        assert_eq!(l.select().unwrap().name, "雾港来信");
        games[4].aliases.clear();
        l.reconcile(Some(games));
        assert!(l.grid.is_empty());
        l.clear_conditions();
        assert_eq!(l.grid.len(), 4);
        assert!(!l.filtered());
    }

    #[test]
    fn featured_contains_unplayed_games_and_a_separate_overflow_entry() {
        for count in [0, 1, 32, 33, 2_000] {
            let mut l = lib(count);
            for g in &mut l.games.borrow_mut().rows {
                g.last_played = 0;
            }
            l.reconcile(None);
            assert_eq!(l.featured.len(), count.min(32));
            assert_eq!(l.featured_len(), count.min(32) + usize::from(count > 32));
            assert_eq!(l.games.borrow().rows.len(), count);
            assert_eq!(l.top, count > 0);
            assert!(l.featured_window().len() <= 33);
            if count > 32 {
                l.featured_index = 31;
                l.reveal();
                let id = l.select().unwrap().id.clone();
                l.nav(Nav::Right);
                assert!(l.library_entry());
                assert!(l.select().is_none());
                l.nav(Nav::Up);
                assert_eq!(l.hero_action(), None);
                l.view.index = 18;
                l.view.scroll = 1.;
                l.open_grid();
                assert_eq!(l.view.index, 18);
                assert_eq!(l.view.scroll, 1.);
                l.nav(Nav::Lt);
                assert_eq!(l.select().unwrap().id, id);
            }
        }
    }

    #[test]
    fn lt_rewinds_featured_cards_buttons_and_the_overflow_entry() {
        let mut l = lib(40);
        assert!(!l.can_jump_featured());
        l.nav(Nav::Up);
        assert!(l.can_jump_featured());
        l.nav(Nav::Lt);
        assert_eq!(l.hero_action(), None);
        assert!(!l.can_jump_featured());

        for _ in 0..5 {
            l.nav(Nav::Right);
        }
        assert!(l.shift > 0.);
        l.nav(Nav::Lt);
        assert_eq!((l.featured_index, l.shift), (0, 0.));
        assert!(!l.direct);

        for _ in 0..FEATURED_LIMIT {
            l.nav(Nav::Right);
        }
        assert!(l.library_entry() && !l.featured_window().contains(&0));
        l.nav(Nav::Lt);
        assert_eq!((l.featured_index, l.shift), (0, 0.));
        assert!(l.direct && !l.can_jump_featured());
        l.nav(Nav::Lt);
        assert!(l.direct);
        assert_eq!(l.select().unwrap().id, "0");
    }

    #[test]
    fn lt_from_grid_restores_the_anchor_before_rewinding_the_strip() {
        let mut l = lib(40);
        for _ in 0..12 {
            l.nav(Nav::Right);
        }
        l.nav(Nav::Down);
        assert!(!l.top && l.can_jump_featured());
        l.nav(Nav::Lt);
        assert!(l.top && l.can_jump_featured());
        assert_eq!(l.featured_index, 12);
        l.nav(Nav::Up);
        l.nav(Nav::Lt);
        assert_eq!(l.hero_action(), None);
        assert_eq!((l.featured_index, l.shift), (0, 0.));
        assert!(!l.can_jump_featured());
        l.conditions("missing".into(), 0);
        assert!(!l.can_jump_featured());
        l.nav(Nav::Lt);
        assert!(!l.top && l.select().is_none());
    }

    #[test]
    fn featured_order_is_independent_and_restores_ids_and_entry() {
        let mut l = lib(40);
        for g in &mut l.games.borrow_mut().rows {
            g.last_played = 0;
            g.added = 5;
        }
        l.games.borrow_mut().rows[7].last_played = 10;
        l.games.borrow_mut().rows[8].last_played = 10;
        let name = l.games.borrow().rows[7].name.clone();
        l.games.borrow_mut().rows[8].name = name;
        l.games.borrow_mut().rows[9].added = 20;
        l.reconcile(None);
        let ids = |l: &Library| {
            l.featured
                .iter()
                .map(|&i| l.games.borrow().rows[i].id.clone())
                .collect::<Vec<_>>()
        };
        let expected = ids(&l);
        assert_eq!(&expected[..3], &["9", "7", "8"]);
        l.featured_index = 0;
        l.reveal();
        l.sort = 2;
        let rows = l.games.borrow().rows.iter().rev().cloned().collect();
        l.reconcile(Some(rows));
        assert_eq!(ids(&l), expected);
        assert_eq!(l.select().unwrap().id, "9");
        l.featured_index = 32;
        l.reconcile(None);
        assert!(l.library_entry());
        // Removing the overflow restores the nearest real card.
        let games = l
            .games
            .borrow()
            .rows
            .iter()
            .filter(|g| g.id != "9")
            .take(32)
            .cloned()
            .collect();
        l.reconcile(Some(games));
        assert!(!l.library_entry());
        assert!(l.select().is_some());
        assert!(l.direct);
        l.conditions("missing".into(), 0);
        assert_eq!(l.featured_len(), 0);
    }

    #[test]
    fn access_promotes_one_game_with_the_same_order_as_a_catalog_refresh() {
        for favorite in [false, true] {
            for sort in 0..SORTS.len() {
                let mut l = lib(40);
                l.favorite = favorite;
                l.sort = sort;
                for game in &mut l.games.borrow_mut().rows {
                    game.favorite = true;
                }
                l.games.borrow_mut().rows[39].state.starting = true;
                l.reconcile(None);
                let selected = l.select().unwrap().id.clone();
                assert!(!l.visit("39", 100));
                assert_eq!(l.select().unwrap().id, selected);
                assert!(
                    !l.games.borrow().rows[39].state.running
                        && l.games.borrow().rows[39].state.starting
                );
                let mut refreshed = Library {
                    favorite,
                    sort,
                    ..Library::default()
                };
                refreshed.reconcile(Some(l.games.borrow().rows.clone()));
                assert_eq!(l.grid, refreshed.grid);
                assert_eq!(l.featured, refreshed.featured);
            }
        }
    }

    #[test]
    fn a_single_change_reaches_both_presses_and_access_orders() {
        let mut home = crate::Home::default();
        let rows: Vec<_> = (0..40)
            .map(|i| Game {
                id: i.to_string(),
                name: format!("game-{i:02}"),
                favorite: true,
                available: true,
                ..Default::default()
            })
            .collect();
        home.lib.sort = BY_ACCESS;
        home.favorites.sort = BY_ACCESS;
        home.install_games(rows.clone());
        assert!(std::rc::Rc::ptr_eq(&home.lib.games, &home.favorites.games));
        for full in [false, true] {
            for l in [&mut home.lib, &mut home.favorites] {
                l.resize(960., 426.);
                let y = if l.favorite { 100. } else { 310. };
                l.gesture("down", 56., y);
                assert!(l.pointer.as_ref().unwrap().hit.is_some());
            }
            for starting in [true, false] {
                let state = GameState {
                    starting,
                    ..Default::default()
                };
                if full {
                    let mut next = rows.clone();
                    next[0].state = state;
                    next.reverse();
                    home.install_games(next);
                } else {
                    home.update_state("0", state);
                }
            }
            for l in [&mut home.lib, &mut home.favorites] {
                assert!(l.pointer.as_ref().is_none_or(|p| p.hit.is_none()));
                let y = if l.favorite { 100. } else { 310. };
                assert_eq!(l.gesture("up", 56., y), None);
            }
        }
        home.favorites.nav(Nav::Right);
        home.visit("39", 99);
        for l in [&home.lib, &home.favorites] {
            assert_eq!(l.games.borrow().rows[l.grid[0]].id, "39");
        }
        assert_eq!(home.lib.select().unwrap().id, "0");
        assert_eq!(home.favorites.select().unwrap().id, "1");
    }

    #[test]
    fn changing_task_during_touch_drag_keeps_the_anchor_and_motion() {
        let mut home = crate::Home::default();
        home.install_games(lib(40).games.borrow().rows.clone());
        home.lib.resize(960., 426.);
        home.lib.gesture("down", 630., 320.);
        home.lib.gesture("move", 430., 320.);
        let id = home.lib.select().unwrap().id.clone();
        let shift = home.lib.shift;
        assert!(home.lib.dragged && shift > 0.);
        for percent in 0..=100 {
            home.update_task(
                id.clone(),
                Some(wdeck_protocol::GameTask {
                    kind: wdeck_protocol::GameTaskKind::Uploading,
                    detail: "上传中".into(),
                    percent: Some(percent),
                }),
            );
        }
        assert!(home.lib.dragged && home.lib.shift == shift);
        assert_eq!(home.lib.select().unwrap().id, id);
        home.lib.gesture("move", 330., 320.);
        assert!(home.lib.shift > shift);
    }

    #[test]
    fn access_only_interrupts_drag_when_its_visible_order_changes() {
        let mut l = lib(40);
        l.gesture("down", 630., 320.);
        l.gesture("move", 430., 320.);
        let id = l.select().unwrap().id.clone();
        let shift = l.shift;
        assert!(l.dragged && shift > 0.);

        assert!(!l.visit(&id, 1));
        assert!(l.dragged && l.shift == shift && !l.select().unwrap().state.running);
        assert!(l.visit("39", 100));
        assert!(!l.dragged);
        assert_eq!(l.select().unwrap().id, id);
        assert_eq!(l.games.borrow().rows[l.featured[0]].id, "39");
    }

    #[test]
    fn removing_the_overflow_entry_cancels_a_pending_gesture() {
        let mut l = lib(33);
        l.featured_index = 32;
        l.reveal();
        let x = 36. + (32. - l.shift) * l.view.pitch() + 20.;
        l.gesture("down", x, 310.);
        let rows = l.games.borrow().rows[..32].to_vec();
        assert!(l.reconcile(Some(rows)));
        assert!(!l.library_entry());
        assert_eq!(l.featured_index, 31);
        assert_eq!(l.gesture("up", x, 310.), None);
        assert!(l.direct);
    }

    #[test]
    fn overflow_click_opens_grid_without_a_game_action() {
        let mut l = lib(50);
        l.featured_index = 32;
        l.reveal();
        assert!(l.library_entry());
        let x = 36. + (32. - l.shift) * l.view.pitch() + 20.;
        assert_eq!(l.gesture("down", x, 310.), None);
        assert_eq!(l.gesture("up", x, 310.), None);
        assert!(!l.top);
        assert_eq!(l.view.index, 0);
        assert_eq!(l.hero_action(), None);
    }

    #[test]
    fn clear_conditions_recovers_position_across_empty_and_changed_results() {
        let mut l = lib(150);
        l.nav(Nav::Down);
        l.cancel();
        for _ in 0..10 {
            l.nav(Nav::Down);
        }
        l.nav(Nav::Right);
        let id = l.select().unwrap().id.clone();
        let scroll = l.view.scroll;
        assert!(scroll > 0.);
        l.conditions("  item 000  ".into(), 0);
        assert_eq!(l.grid.len(), 10);
        l.conditions("missing".into(), 3);
        assert!(l.select().is_none());
        let rows = l.games.borrow().rows.iter().rev().cloned().collect();
        l.reconcile(Some(rows));
        l.clear_conditions();
        assert_eq!(l.select().unwrap().id, id);
        assert_eq!(l.view.scroll, scroll);
        let old = l.view.index;
        l.conditions("absent".into(), 1);
        let rows = l
            .games
            .borrow()
            .rows
            .iter()
            .filter(|g| g.id != id)
            .cloned()
            .collect();
        l.reconcile(Some(rows));
        l.clear_conditions();
        assert_eq!(l.view.index, old);
        assert!(l.select().is_some());
    }

    #[test]
    fn blank_search_restores_featured_anchor() {
        let mut l = lib(20);
        l.nav(Nav::Right);
        l.conditions("missing".into(), 0);
        assert!(!l.top);
        l.conditions("　 ".into(), 0);
        assert!(l.top);
        assert_eq!(l.select().unwrap().id, "1");
        assert!(!l.filtered());
    }

    #[test]
    fn hero_buttons_keep_game_anchor_and_return_to_featured() {
        let mut l = lib(15);
        l.nav(Nav::Right);
        l.nav(Nav::Up);
        assert_eq!(l.hero_action(), Some(HeroAction::Play));
        l.nav(Nav::Right);
        l.nav(Nav::Right);
        assert_eq!(l.hero_action(), Some(HeroAction::Options));
        assert_eq!(l.select().unwrap().id, "1");
        l.nav(Nav::Left);
        assert_eq!(l.hero_action(), Some(HeroAction::Play));
        l.nav(Nav::B);
        assert_eq!(l.hero_action(), None);
        assert!(l.top);
        l.nav(Nav::Up);
        l.nav(Nav::Down);
        assert!(l.top);
        l.nav(Nav::Down);
        assert!(!l.top);
        l.nav(Nav::Lt);
        assert!(l.top);
        assert_eq!(l.featured_index, 1);
        l.nav(Nav::Up);
        l.nav(Nav::Right);
        l.gesture("down", 56., 310.);
        l.gesture("up", 56., 310.);
        assert_eq!(l.hero_action(), None);
        assert_eq!(l.featured_index, 0);
        l.nav(Nav::Up);
        l.games.borrow_mut().rows[0].hidden = true;
        l.reconcile(None);
        assert_eq!(l.hero_action(), None);
        l.wheel(0., 1., false);
        assert_eq!(l.hero_action(), None);
    }

    #[test]
    fn stop_focus_tracks_the_selected_games_running_state() {
        let mut l = lib(4);
        l.visit("0", 100);
        assert!(!l.select().unwrap().state.running);
        l.set_state(
            "0",
            GameState {
                running: true,
                ..Default::default()
            },
        );
        l.nav(Nav::Up);
        l.nav(Nav::Right);
        l.nav(Nav::Right);
        assert_eq!(l.hero_action(), Some(HeroAction::Options));
        l.nav(Nav::Down);
        l.set_state(
            "0",
            GameState {
                running: true,
                stoppable: true,
                ..Default::default()
            },
        );
        l.nav(Nav::Up);
        l.nav(Nav::Right);
        l.nav(Nav::Right);
        assert_eq!(l.hero_action(), Some(HeroAction::Stop));
        l.nav(Nav::Left);
        assert_eq!(l.hero_action(), Some(HeroAction::Options));
        l.nav(Nav::Right);
        l.set_state(
            "0",
            GameState {
                running: true,
                starting: true,
                ..Default::default()
            },
        );
        assert_eq!(l.hero_action(), Some(HeroAction::Options));
        l.nav(Nav::Right);
        assert_eq!(l.hero_action(), Some(HeroAction::Options));
    }
    #[test]
    fn horizontal_drag_cancels_cleanly_and_snaps_without_page_change() {
        let mut l = lib(18);
        l.gesture("down", 630., 320.);
        l.gesture("move", 423., 312.);
        assert!(l.shift > 1. && l.shift < 2.);
        l.gesture("cancel", 0., 0.);
        assert_eq!(l.shift, 0.);
        l.gesture("down", 630., 320.);
        l.gesture("move", 423., 312.);
        assert_eq!(l.gesture("up", 380., 60.), None);
        assert!(l.top && !l.dragged);
        assert_eq!((l.shift, l.featured_index), (2., 2));
        assert_eq!(l.gesture("down", 60., 310.), None);
        assert_eq!(l.gesture("up", 60., 310.), None);
        assert_eq!(l.featured_index, 2);
    }

    #[test]
    fn catalog_refresh_only_interrupts_when_the_visible_game_order_changes() {
        let mut l = lib(24);
        let now = Instant::now();
        l.gesture_at("down", 630., 320., now);
        l.gesture_at("move", 430., 320., now + Duration::from_millis(20));
        let shift = l.shift;
        assert!(l.dragged && shift > 0.);

        let mut games = l.games.borrow().rows.clone();
        games[0].state.running = true;
        games.reverse();
        assert!(!l.reconcile(Some(games)));
        assert!(l.dragged && l.shift == shift && l.select().unwrap().state.running);
        l.gesture_at("move", 320., 320., now + Duration::from_millis(40));
        assert!(l.shift > shift);

        let mut games = l.games.borrow().rows.clone();
        games.iter_mut().find(|g| g.id == "11").unwrap().last_played = 99;
        assert!(l.reconcile(Some(games)));
        assert!(!l.dragged && l.shift == 0.);
        l.gesture_at("move", 220., 320., now + Duration::from_millis(60));
        assert_eq!(l.shift, 0.);
    }

    #[test]
    fn background_launch_leaves_selection_and_drag_intact() {
        let mut l = lib(24);
        l.gesture("down", 630., 320.);
        l.gesture("move", 430., 320.);
        let id = l.select().unwrap().id.clone();
        let shift = l.shift;
        for starting in [true, false] {
            l.set_state(
                &id,
                GameState {
                    running: true,
                    starting,
                    ..Default::default()
                },
            );
            assert!(l.dragged && l.shift == shift);
            let g = l.select().unwrap();
            assert_eq!(g.id, id);
            assert!(g.state.running && g.state.starting == starting);
            assert_eq!(
                l.games
                    .borrow()
                    .rows
                    .iter()
                    .filter(|g| g.state.starting)
                    .count(),
                usize::from(starting)
            );
        }
    }

    #[test]
    fn pause_update_keeps_the_library_order_and_the_current_gesture() {
        let mut l = lib(24);
        l.gesture("down", 630., 320.);
        l.gesture("move", 430., 320.);
        let id = l.select().unwrap().id.clone();
        let shift = l.shift;
        let featured = l.featured.clone();
        assert!(l.dragged && shift > 0.);

        l.set_state(
            &id,
            GameState {
                running: true,
                paused: true,
                ..Default::default()
            },
        );
        assert!(l.dragged && l.shift == shift && l.featured == featured);
        let game = l.select().unwrap();
        assert!(game.state.paused && game.state.running);
        assert_eq!(game.action(), "唤醒");
        assert_eq!(game.primary_action(), wdeck_protocol::GameAction::Play);
        drop(game);
        assert_eq!(
            l.games
                .borrow()
                .rows
                .iter()
                .filter(|g| g.state.paused)
                .count(),
            1
        );

        l.set_state(
            &id,
            GameState {
                running: true,
                paused: false,
                ..Default::default()
            },
        );
        assert_eq!(l.select().unwrap().action(), "切回");
        assert!(l.dragged && l.shift == shift && l.featured == featured);
    }

    #[test]
    fn library_fling_respects_snap_and_keeps_the_selected_card_visible() {
        let mut l = lib(48);
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        l.gesture_at("down", 620., 310., at(0));
        l.gesture_at("move", 550., 310., at(30));
        let fling = l.gesture_at("up", 520., 310., at(50));
        assert!(
            matches!(fling, Some(Gesture::Fling(Surface::LibraryFeatured, speed)) if speed > 0.)
        );
        assert!(l.scroll(Surface::LibraryFeatured, 700.));
        l.finish_scroll(Surface::LibraryFeatured);
        assert!(l.top && l.shift.fract() == 0.);
        assert!((l.shift as usize..l.shift as usize + l.view.cols()).contains(&l.featured_index));

        l.gesture_at("down", 620., 310., at(100));
        l.gesture_at("move", 620., 210., at(130));
        assert_eq!(l.gesture_at("up", 620., 160., at(150)), None);
        assert!(!l.top && l.snap == 1.);

        l.gesture_at("down", 620., 310., at(200));
        l.gesture_at("move", 620., 220., at(230));
        assert!(matches!(
            l.gesture_at("up", 620., 175., at(255)),
            Some(Gesture::Fling(Surface::LibraryGrid, speed)) if speed > 0.
        ));
        assert!(l.scroll(Surface::LibraryGrid, 100_000.));
        assert_eq!(l.view.index / l.view.cols(), l.view.scroll.ceil() as usize);
        assert!(!l.scroll(Surface::LibraryGrid, 100.));
        assert!(l.scroll(Surface::LibraryGrid, -100_000.));
        assert!(!l.scroll(Surface::LibraryGrid, -100.));
        assert!(!l.top && l.snap == 1. && l.view.scroll == 0.);
    }
    #[test]
    fn selection_snap_and_anchor() {
        let mut l = lib(16);
        assert!(l.top);
        for _ in 0..6 {
            l.nav(Nav::Right)
        }
        assert_eq!(l.featured_index, 6);
        l.nav(Nav::Down);
        assert_eq!(l.view.index, 3);
        assert!(!l.top);
        l.cancel();
        l.nav(Nav::Down);
        l.nav(Nav::Down);
        assert_eq!(l.view.index, 15);
        l.nav(Nav::Up);
        assert_eq!(l.view.index, 10);
        l.nav(Nav::Lt);
        assert!(l.top);
        assert_eq!(l.featured_index, 6);
        l.reconcile(Some(vec![]));
        assert!(!l.top);
        assert!(l.select().is_none());
    }
    #[test]
    fn fractional_strip_gap_moves_with_the_cards() {
        let mut l = lib(30);
        l.shift = 1.5;
        let gap = 36. + 0.5 * l.view.pitch() - 8.;
        assert_eq!(l.gesture("context", gap, 310.), None);
        let card = 36. + l.view.pitch() - 8.;
        assert_eq!(
            l.gesture("context", card, 310.),
            Some(Gesture::Navigate(Nav::Y))
        );
        assert_eq!(l.select().unwrap().id, "2");
    }

    #[test]
    fn moving_and_reversing_views_hit_the_painted_card_not_the_navigation_target() {
        let mut l = lib(80);
        let mut view = l.settled();
        view.featured_x -= 0.25 * view.grid.pitch;
        for _ in 0..5 {
            l.nav(Nav::Right);
        }
        assert_eq!(l.select().unwrap().id, "5");
        assert_eq!(l.shift, 2.);
        let now = Instant::now();
        l.pointer_input(&view, "down", 56., 310., now);
        l.pointer_input(&view, "up", 56., 310., now);
        assert_eq!(l.select().unwrap().id, "0");
        assert_eq!(l.shift, 0.);

        view.featured_x -= view.grid.pitch;
        assert_eq!(
            l.pointer_input(&view, "context", 56., 310., now),
            Some(Gesture::Navigate(Nav::Y))
        );
        assert_eq!(l.select().unwrap().id, "1");

        l.open_grid();
        let mut grid = l.settled();
        grid.grid.y -= 0.25 * grid.grid.line;
        l.view.scroll = 2.;
        assert!(l.coord(&grid, 56., grid.grid.clip_y - 1.).is_none());
        assert!(l.coord(&grid, 56., grid.grid.height).is_none());
        assert_eq!(
            l.pointer_input(&grid, "context", 56., 120., now),
            Some(Gesture::Navigate(Nav::Y))
        );
        assert_eq!(l.select().unwrap().id, "0");
        assert_eq!(l.view.scroll, 0.);
    }

    #[test]
    fn release_requires_the_same_visible_installation_region_slot_and_context() {
        let mut l = lib(80);
        l.nav(Nav::Right);
        let strip = l.settled();
        let now = Instant::now();
        let mut grid = strip.clone();
        grid.grid.clip_y = 260.;
        grid.grid.y = 265.;
        grid.featured_y -= l.view.height - 191.;
        for changed in [
            grid.clone(),
            LibraryView {
                valid: false,
                ..strip.clone()
            },
            LibraryView {
                input_context: 1,
                ..strip.clone()
            },
            LibraryView {
                featured_count: 0,
                ..strip.clone()
            },
            LibraryView {
                featured_x: strip.featured_x - strip.grid.pitch,
                ..strip.clone()
            },
        ] {
            l.pointer_input(&strip, "down", 56., 310., now);
            l.pointer_input(&changed, "up", 56., 310., now);
            assert_eq!(l.select().unwrap().id, "1");
            assert!(l.last.is_none());
        }
        l.pointer_input(&strip, "down", 56., 310., now);
        l.games.borrow_mut().rows[0].id = "replacement".into();
        l.pointer_input(&strip, "up", 56., 310., now);
        assert_eq!(l.select().unwrap().id, "1");
        assert!(l.last.is_none());
        l.pointer_input(&grid, "context", 56., 310., now);
        assert!(!l.top && l.snap == 1.);
        assert_eq!(l.select().unwrap().id, "replacement");
    }

    #[test]
    fn promotion_with_the_same_uuid_invalidates_the_pressed_action() {
        use wdeck_protocol::{GameTask, GameTaskKind};
        for kind in [
            GameTaskKind::Importing,
            GameTaskKind::ImportPending,
            GameTaskKind::ImportFailed,
        ] {
            let mut l = lib(80);
            let now = Instant::now();
            let strip = l.settled();
            l.games.borrow_mut().rows[0].task = Some(GameTask {
                kind,
                detail: String::new(),
                percent: None,
            });
            l.pointer_input(&strip, "down", 56., 310., now);
            assert!(l.pointer.is_some());
            l.games.borrow_mut().rows[0].task = None;
            l.games.borrow_mut().rows[0].available = true;
            assert!(l.pointer_input(&strip, "up", 56., 310., now).is_none());
            assert!(l.last.is_none());
        }
    }

    #[test]
    fn unconfirmed_frame_keeps_hero_focus_and_outgoing_reorder_cancels_press() {
        let mut l = lib(80);
        let now = Instant::now();
        l.nav(Nav::Up);
        let unknown = LibraryView::default();
        l.pointer_input(&unknown, "down", 56., 310., now);
        l.pointer_input(&l.settled(), "up", 56., 310., now);
        assert_eq!(l.hero_action(), Some(HeroAction::Play));
        assert!(l.last.is_none());

        let strip = l.settled();
        l.open_grid();
        l.pointer_input(&strip, "down", 56., 310., now);
        assert!(l.visit("39", 100));
        assert!(l.pointer.is_none());
        l.pointer_input(&strip, "up", 56., 310., now);
        assert!(!l.top);
    }

    #[test]
    fn braking_cancellation_and_relayout_never_count_as_clicks() {
        let mut l = lib(40);
        let now = Instant::now();
        for interruption in ["brake", "cancel", "resize", "changed", "drag"] {
            l.cancel();
            l.gesture_at("down", 56., 310., now);
            l.gesture_at("up", 56., 310., now);
            let op = if interruption == "brake" {
                "brake"
            } else {
                "down"
            };
            l.gesture_at(op, 56., 310., now);
            match interruption {
                "cancel" => l.cancel(),
                "resize" => {
                    l.resize(980., 426.);
                    l.resize(960., 426.);
                }
                "changed" => {
                    l.set_state(
                        "0",
                        GameState {
                            starting: true,
                            ..Default::default()
                        },
                    );
                    l.set_state("0", GameState::default());
                }
                "drag" => {
                    l.gesture_at("move", 64., 310., now);
                }
                _ => {}
            }
            assert_eq!(l.gesture_at("up", 56., 310., now), None);
            l.gesture_at("down", 56., 310., now);
            assert_eq!(l.gesture_at("up", 56., 310., now), None);
            l.gesture_at("down", 56., 310., now);
            assert_eq!(
                l.gesture_at("up", 56., 310., now),
                Some(Gesture::Navigate(Nav::A))
            );
        }
    }

    #[test]
    fn changed_action_or_a_missed_tap_breaks_a_double_click() {
        for miss in [false, true] {
            let mut l = lib(30);
            l.games.borrow_mut().rows[0].runner = Runner::Steam;
            l.gesture("down", 56., 310.);
            assert_eq!(l.gesture("up", 56., 310.), None);
            if miss {
                l.gesture("down", 35., 310.);
                l.gesture("up", 35., 310.);
            } else {
                l.set_state(
                    "0",
                    GameState {
                        running: true,
                        ..Default::default()
                    },
                );
            }
            l.gesture("down", 56., 310.);
            assert_eq!(l.gesture("up", 56., 310.), None);
            l.gesture("down", 56., 310.);
            assert_eq!(l.gesture("up", 56., 310.), Some(Gesture::Navigate(Nav::A)));
        }
    }
    #[test]
    fn click_twice_and_cancel_drag() {
        let mut l = lib(2000);
        assert_eq!(l.gesture("down", 56., 310.), None);
        assert_eq!(l.gesture("up", 56., 310.), None);
        l.gesture("down", 56., 310.);
        assert_eq!(l.gesture("up", 56., 310.), Some(Gesture::Navigate(Nav::A)));
        l.gesture("down", 56., 310.);
        l.gesture("move", 56., 150.);
        assert_eq!(l.gesture("up", 56., 150.), None);
        assert!(!l.top);
        assert!(l.window().len() < 48);
        l.gesture("down", 56., 130.);
        assert_eq!(l.gesture("up", 220., 130.), None);
    }
    #[test]
    fn unplayed_featured_row_and_no_lateral_wrap() {
        let mut l = lib(41);
        for g in &mut l.games.borrow_mut().rows {
            g.last_played = 0;
        }
        l.reconcile(None);
        assert!(l.top);
        l.nav(Nav::Down);
        l.cancel();
        for _ in 0..10 {
            l.nav(Nav::Right);
        }
        assert_eq!(l.view.index, 6);
        l.nav(Nav::Lt);
        assert!(l.top);
    }
}
