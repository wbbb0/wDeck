//! The session owns launch permission, local ancestry and user decisions.
//! Workers may stage data, but only a live request can apply it.
mod association;
#[path = "save_sync/pages.rs"]
mod presentation;
mod scheduler;
mod settlement;
#[cfg(test)]
mod tests;
mod worker;
use super::*;
use crate::{library::intent::Step, pages::View};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wdeck_saves::{
    sync::{Baseline, CommitProof, Device, Operation, Outcome, Status as SyncStatus},
    Cancellation,
};
use worker::{Message, Reply};

const PARKED_LIMIT: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Review {
    Commit {
        origin: wdeck_storage::RootIdentity,
        position: u64,
        proof: Box<CommitProof>,
    },
    // Local play was allowed without a trustworthy launch snapshot.
    Compare,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Pair {
    group: Option<Uuid>,
    base: Option<Baseline>,
    last: u64,
    pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review: Option<Review>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Track {
    disabled: bool,
    target: Option<RemotePath>,
    pair: Pair,
    // Only unfinished work is kept when writing a different destination.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parked: Vec<(RemotePath, Pair)>,
}
impl Track {
    fn bind(&mut self, target: &Option<RemotePath>) {
        self.bind_preserving(target, false);
    }

    fn bind_preserving(&mut self, target: &Option<RemotePath>, unrecorded: bool) {
        if self.target == *target {
            return;
        }
        let next = self
            .parked
            .iter()
            .position(|(dir, _)| Some(dir) == target.as_ref())
            .map(|i| self.parked.swap_remove(i).1)
            .unwrap_or_default();
        if let Some(old) = self.target.take() {
            if unrecorded || self.pair.pending || self.pair.review.is_some() {
                self.parked.push((old, std::mem::take(&mut self.pair)));
            }
        }
        self.target.clone_from(target);
        self.pair = next;
    }
    fn note_exit(&mut self, dir: &RemotePath) {
        let pair = if self.target.as_ref() == Some(dir) {
            &mut self.pair
        } else if let Some(i) = self.parked.iter().position(|(d, _)| d == dir) {
            &mut self.parked[i].1
        } else {
            self.parked.push((dir.clone(), Pair::default()));
            &mut self.parked.last_mut().unwrap().1
        };
        pair.pending = true;
        pair.review.get_or_insert(Review::Compare);
    }

    fn pair_at(&self, target: &Option<RemotePath>) -> Option<&Pair> {
        if self.target == *target {
            return Some(&self.pair);
        }
        self.parked
            .iter()
            .find(|(dir, _)| Some(dir) == target.as_ref())
            .map(|(_, p)| p)
    }

    fn key(id: Uuid) -> String {
        format!("player_sync.{id}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Play,
    Local,
    Upload,
    Prefetch,
    Inspect,
    Batch,
    Manual,
    Resolve(Operation),
    Heartbeat(bool),
    Test,
}
impl Kind {
    fn silent(&self) -> bool {
        matches!(self, Self::Heartbeat(_) | Self::Prefetch)
    }
    fn can_commit(&self) -> bool {
        matches!(
            self,
            Self::Play | Self::Batch | Self::Manual | Self::Upload | Self::Resolve(_)
        )
    }
}
struct Active {
    serial: u64,
    kind: Kind,
    install: Option<wdeck_workflow::Installation>,
    login: Option<wdeck_remote::LoginRevision>,
    target: RemotePath,
    stop: Cancellation,
    started: Instant,
    committing: bool,
    denied: bool,
    intent: Option<Uuid>,
}

#[derive(Default)]
struct Detail {
    decision: Option<presentation::Decision>,
    task: Option<GameTask>,
    groups: Vec<association::Group>,
    local: Option<bool>,
    local_description: String,
    result: Option<Box<Outcome>>,
    checked: Option<Instant>,
    retry: Option<Instant>,
    notified: bool,
}

impl Detail {
    fn awaiting_user(&self) -> bool {
        self.decision.is_some()
            || !self.groups.is_empty()
            || self
                .result
                .as_ref()
                .is_some_and(|out| matches!(out.status, SyncStatus::Conflict | SyncStatus::Stale))
    }
}

pub(crate) struct State {
    tracks: HashMap<Uuid, Track>,
    details: HashMap<Uuid, Detail>,
    active: HashMap<Uuid, Active>,
    queue: VecDeque<(Uuid, Kind, Option<Uuid>)>,
    serial: u64,
    tx: Sender<Message>,
    pub(crate) rx: Receiver<Message>,
    cache: worker::Cache,
    launch: Option<(Uuid, Uuid)>,
    summary: String,
    devices: HashMap<Uuid, String>,
    last_network: Option<String>,
    heartbeat: Instant,
    retry: Instant,
    next_tick: Instant,
    initial: bool,
    launched: HashMap<Uuid, RemotePath>,
    // Only for a failed local-play/exit write. Never replaces committed facts.
    unrecorded: HashMap<Uuid, Vec<RemotePath>>,
    manual_all: Option<(HashSet<Uuid>, usize)>,
}

fn card(kind: GameTaskKind, detail: impl Into<String>) -> GameTask {
    GameTask {
        kind,
        detail: detail.into(),
        percent: None,
    }
}

impl State {
    pub(crate) fn open(db: &rusqlite::Connection) -> Result<Self> {
        let (tx, rx) = bounded(64);
        let now = Instant::now();
        let mut tracks = HashMap::new();
        let mut q =
            db.prepare("SELECT name,value FROM preferences WHERE name GLOB 'player_sync.*'")?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            if let Some(id) = key
                .strip_prefix("player_sync.")
                .and_then(|s| s.parse::<Uuid>().ok())
            {
                tracks.insert(id, serde_json::from_str(&row.get::<_, String>(1)?)?);
            }
        }
        Ok(Self {
            tracks,
            details: HashMap::new(),
            active: HashMap::new(),
            queue: VecDeque::new(),
            serial: 0,
            tx,
            rx,
            cache: Default::default(),
            launch: None,
            summary: String::new(),
            devices: HashMap::new(),
            last_network: None,
            heartbeat: now,
            retry: now,
            next_tick: now,
            initial: true,
            launched: HashMap::new(),
            unrecorded: HashMap::new(),
            manual_all: None,
        })
    }
    pub(crate) fn wake(&mut self) {
        self.initial = true;
    }
    pub(crate) fn busy(&self) -> bool {
        self.active
            .values()
            .any(|a| a.committing || !a.kind.silent() && !a.stop.is_cancelled())
    }
    pub(crate) fn locks_player(&self, id: Uuid) -> bool {
        self.active
            .get(&id)
            .is_some_and(|a| !matches!(a.kind, Kind::Test | Kind::Heartbeat(_)))
            || self.launch.is_some_and(|(game, _)| game == id)
    }
    fn cancel(&mut self, id: Uuid) {
        self.queue.retain(|(i, _, _)| *i != id);
        if let Some(a) = self.active.get(&id) {
            a.stop.cancel();
            if let Some(d) = self.details.get_mut(&id) {
                d.task = None;
            }
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        for a in self.active.values() {
            a.stop.cancel()
        }
    }
}

impl Core {
    pub(crate) fn sync_enabled(&self, id: Uuid) -> bool {
        self.save_config.enabled
            && self.save_config.target.is_some()
            && !self.sync.tracks.get(&id).is_some_and(|t| t.disabled)
    }
    fn sync_status(&self, id: Uuid) -> GameTask {
        if let Some(task) = self.sync.details.get(&id).and_then(|d| d.task.as_ref()) {
            return task.clone();
        }
        let pair = self
            .sync
            .tracks
            .get(&id)
            .and_then(|t| t.pair_at(&self.save_config.target));
        if self.missed_play(id) || pair.is_some_and(|p| p.review.is_some()) {
            return card(GameTaskKind::Failed, "存档有待核对");
        }
        if pair.is_some_and(|p| p.pending) {
            return card(GameTaskKind::PendingUpload, "等待上传");
        }
        card(GameTaskKind::Idle, "")
    }
    pub(crate) fn save_badge(&self, r: &db::Record) -> Option<GameTask> {
        self.eligible(r).then(|| self.sync_status(r.install.id))
    }
    // false means the transaction could not be committed. Keep the last
    // committed mirror intact and let the caller retain the user's decision.
    fn save_track(&mut self, id: Uuid, mut track: Track) -> Result<bool> {
        if self.track(id) == track {
            return Ok(true);
        }
        // If writes recovered on another destination, carry the missed exit
        // into this installation's next transaction without advancing its base.
        if let Some(dirs) = self.sync.unrecorded.get(&id) {
            for dir in dirs {
                if Some(dir) != track.target.as_ref() {
                    track.note_exit(dir);
                }
            }
        }
        if track.parked.len() > PARKED_LIMIT {
            return Ok(false);
        }
        let key = Track::key(id);
        if !db::save_preference(&self.db, &key, &track)? {
            return Ok(false);
        }
        self.sync.tracks.insert(id, track);
        Ok(true)
    }
    fn track(&self, id: Uuid) -> Track {
        let mut t = self.sync.tracks.get(&id).cloned().unwrap_or_default();
        t.bind(&self.save_config.target);
        t
    }
    pub(crate) fn sync_summary(&self) -> String {
        self.sync.summary.clone()
    }
    pub(crate) fn sync_devices(&self) -> Vec<(Uuid, String)> {
        let mut devices = self
            .sync
            .devices
            .iter()
            .map(|(&id, name)| (id, name.clone()))
            .collect::<Vec<_>>();
        devices.sort_by_key(|(id, _)| *id);
        devices
    }
    pub(crate) fn sync_config_changed(&mut self) -> Result<()> {
        if self.sync.launch.is_some() {
            self.cancel_launch_intent();
        }
        for a in self.sync.active.values() {
            a.stop.cancel()
        }
        self.sync.queue.clear();
        self.sync.details.retain(|id, d| {
            d.awaiting_user()
                && self
                    .sync
                    .tracks
                    .get(id)
                    .is_some_and(|t| t.target == self.save_config.target)
        });
        self.sync
            .launched
            .retain(|_, dir| Some(&*dir) == self.save_config.target.as_ref());
        for (id, track) in &mut self.sync.tracks {
            let missed = track.target.as_ref().is_some_and(|dir| {
                self.sync
                    .unrecorded
                    .get(id)
                    .is_some_and(|dirs| dirs.contains(dir))
            });
            track.bind_preserving(&self.save_config.target, missed);
        }
        self.sync.manual_all = None;
        self.sync.summary.clear();
        self.sync.devices.clear();
        self.sync.cache = Default::default();
        self.sync.initial = true;
        self.library();
        Ok(())
    }
    pub(crate) fn sync_all(&mut self, test: bool) -> Result<()> {
        ensure!(
            self.save_config.enabled && self.save_config.target.is_some(),
            "sync disabled"
        );
        if test {
            self.request_sync(Uuid::nil(), Kind::Test);
            self.sync.summary = "正在测试连接".into();
        } else {
            if self.sync.manual_all.is_some() {
                return Ok(());
            }
            self.enqueue_library(Kind::Batch);
            let ids: HashSet<_> = self
                .sync
                .queue
                .iter()
                .filter_map(|(i, op, _)| (*op == Kind::Batch).then_some(*i))
                .collect();
            let count = ids.len();
            self.sync.summary = if count == 0 {
                "没有可同步的游戏".into()
            } else {
                format!("正在同步 {count} 款游戏")
            };
            self.sync.manual_all = (count > 0).then_some((ids, 0));
        }
        self.refresh_save_settings()
    }

    pub(crate) fn sync_launch(&mut self, id: Uuid, intent: Uuid) -> Result<()> {
        self.cancel_sync_launch();
        self.sync.launch = Some((id, intent));
        if let Some(d) = self.sync.details.get_mut(&id) {
            d.decision = None;
        }
        self.queue_sync(id, Kind::Play, Some(intent));
        self.pump_sync()
    }
    pub(crate) fn cancel_sync_launch(&mut self) {
        if let Some((id, _)) = self.sync.launch.take() {
            if let Some(d) = self.sync.details.get_mut(&id) {
                d.decision = None;
            }
            self.sync.cancel(id);
            let pair = self.track(id).pair;
            if pair.pending || pair.review.is_some() || self.missed_play(id) {
                self.sync.details.entry(id).or_default().retry = Some(Instant::now());
            }
        }
    }
    fn launch_active(&self, id: Uuid, intent: Uuid) -> bool {
        self.sync.launch == Some((id, intent)) && self.current_launch_step(id, intent, Step::Sync)
    }
    fn release_sync_launch(&mut self, id: Uuid, intent: Uuid) -> Result<()> {
        if !self.launch_active(id, intent) {
            return Ok(());
        }
        self.sync.launch = None;
        if let Some(launch) = self.take_launch_step(id, intent, Step::Sync) {
            self.sync.launched.insert(
                id,
                self.save_config
                    .target
                    .clone()
                    .context("missing launch target")?,
            );
            if self.pages.view(Role::Home) == Some(View::LaunchSync(id)) {
                self.pop(Role::Home)?;
            }
            self.continue_play(launch)?;
        }
        Ok(())
    }
    pub(crate) fn game_sync_reload(&mut self, games: &[db::Record]) {
        // Called before Core.games is replaced. Compare the complete binding,
        // including volume proof and position, not just installation UUIDs.
        let prior: HashMap<_, _> = self.games.iter().map(|g| (g.install.id, g)).collect();
        let current: HashMap<_, _> = games.iter().map(|g| (g.install.id, g)).collect();
        let same = |id: &Uuid| {
            prior
                .get(id)
                .zip(current.get(id))
                .is_some_and(|(a, b)| a.install == b.install)
        };
        let live: HashSet<_> = games
            .iter()
            .filter(|g| self.eligible(g))
            .map(|g| g.install.id)
            .collect();
        self.sync
            .details
            .retain(|id, d| same(id) && (live.contains(id) || d.awaiting_user()));
        self.sync
            .unrecorded
            .retain(|id, _| current.contains_key(id));
        self.sync
            .queue
            .retain(|(id, _, _)| id.is_nil() || live.contains(id) && same(id));
        for (id, a) in &self.sync.active {
            if !id.is_nil()
                && (!live.contains(id) || current.get(id).map(|g| &g.install) != a.install.as_ref())
            {
                a.stop.cancel();
            }
        }
        if !self.sync.initial {
            let mut changed = games
                .iter()
                .filter(|g| {
                    let id = g.install.id;
                    live.contains(&id)
                        && (!same(&id) || !prior.get(&id).is_some_and(|old| self.eligible(old)))
                })
                .map(|g| (g.last_played, g.install.id))
                .collect::<Vec<_>>();
            changed.sort_unstable_by(|a, b| b.cmp(a));
            self.resume_library(&changed);
        }
    }

    pub(crate) fn sync_exit(&mut self, id: Uuid) -> Result<()> {
        if self.sync.launched.remove(&id).is_none() {
            return Ok(());
        }
        let mut track = self.track(id);
        track.pair.pending = true;
        if self.missed_play(id) {
            track.pair.review.get_or_insert(Review::Compare);
        }
        if !self.save_track(id, track)? {
            self.remember_play(id);
            self.sync_notify(id, "暂时无法记录存档状态，将重新核对")?;
            return self.sync_refresh(id);
        }
        self.forget_play(id);
        if self
            .games
            .iter()
            .any(|g| g.install.id == id && self.eligible(g))
        {
            self.resume_sync(id, false);
        }
        self.sync_refresh(id)
    }

    fn switch_updates(&self, target: &Option<RemotePath>) -> Option<Vec<(Uuid, Track)>> {
        // Binding can add at most one parked pair unless there are missed
        // exits. Project full tracks too, even when all exits were recorded.
        for track in self
            .sync
            .tracks
            .values()
            .filter(|t| t.parked.len() >= PARKED_LIMIT)
        {
            let mut projected = track.clone();
            projected.bind(target);
            if projected.parked.len() > PARKED_LIMIT {
                return None;
            }
        }
        self.sync
            .unrecorded
            .iter()
            .map(|(&id, dirs)| {
                let mut track = self.sync.tracks.get(&id).cloned().unwrap_or_default();
                for dir in dirs {
                    track.note_exit(dir);
                }
                track.bind(target);
                (track.parked.len() <= PARKED_LIMIT).then_some((id, track))
            })
            .collect()
    }

    pub(crate) fn save_sync_config(&mut self, next: crate::save_settings::Config) -> Result<bool> {
        if next == self.save_config {
            return Ok(true);
        }
        let switching = next.target != self.save_config.target;
        let updates = if switching {
            let Some(updates) = self.switch_updates(&next.target) else {
                self.inform("待处理的同步目录已满，请先核对已有存档");
                return Ok(false);
            };
            updates
        } else {
            Vec::new()
        };
        let rows = updates
            .iter()
            .map(|(id, track)| Ok((Track::key(*id), serde_json::to_string(track)?)))
            .collect::<Result<Vec<_>>>()?;
        if !next.store_with_tracks(&self.db, &rows)? {
            self.inform("暂时无法保存同步设置，请重试");
            return Ok(false);
        }
        if switching {
            // No decision or retry from the old target belongs to the new one.
            self.sync.details.clear();
            self.sync.tracks.extend(updates);
            self.sync.unrecorded.clear();
        }
        self.save_config = next;
        if self.sync_config_changed().is_err() {
            self.inform("设置已保存，无法刷新同步状态");
        }
        Ok(true)
    }

    fn missed_play(&self, id: Uuid) -> bool {
        self.sync.unrecorded.get(&id).is_some_and(|dirs| {
            self.save_config
                .target
                .as_ref()
                .is_some_and(|t| dirs.contains(t))
        })
    }

    fn forget_play(&mut self, id: Uuid) {
        if let Some(dirs) = self.sync.unrecorded.get_mut(&id) {
            dirs.retain(|dir| Some(dir) != self.save_config.target.as_ref());
            if dirs.is_empty() {
                self.sync.unrecorded.remove(&id);
            }
        }
    }

    fn remember_play(&mut self, id: Uuid) {
        if let Some(dir) = &self.save_config.target {
            let dirs = self.sync.unrecorded.entry(id).or_default();
            if !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        let d = self.sync.details.entry(id).or_default();
        d.retry = Some(Instant::now() + scheduler::RETRY);
        d.task = Some(card(
            GameTaskKind::Failed,
            "暂时无法记录存档状态，将重新核对",
        ));
    }

    pub(crate) fn shared_save_changed(&mut self, id: Uuid) -> Result<bool> {
        if self.sync_enabled(id) {
            let mut track = self.track(id);
            track.pair.pending = true;
            if !self.save_track(id, track)? {
                return Ok(false);
            }
        }
        self.sync.details.remove(&id);
        if self.sync_enabled(id) {
            self.resume_sync(id, false);
        }
        self.sync_refresh(id)?;
        Ok(true)
    }
    pub(crate) fn sync_notice_game(&self, route: &str) -> Option<db::Record> {
        let id = route.strip_prefix("save-sync:")?.parse::<Uuid>().ok()?;
        self.games
            .iter()
            .find(|g| g.install.id == id && g.steam.is_none() && !g.hidden && self.sync_enabled(id))
            .cloned()
    }
    fn sync_notify(&mut self, id: Uuid, detail: &str) -> Result<()> {
        let Some(game) = self.games.iter().find(|g| g.install.id == id && !g.hidden) else {
            return Ok(());
        };
        let state = self.sync.details.entry(id).or_default();
        if state.notified {
            return Ok(());
        }
        state.notified = true;
        let toast = self.notices.push(Toast {
            thumbnail: String::new(),
            id: format!("save-sync:{id}"),
            title: game.install.name.clone(),
            body: detail.into(),
            generation: 0,
        });
        self.toast(toast);
        self.update_notices()
    }
}
