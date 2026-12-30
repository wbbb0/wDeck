//! The session owns launch permission, local ancestry and user decisions.
//! Workers may stage data, but only a live request can apply it.
mod association;
#[path = "save_sync/pages.rs"]
mod presentation;
mod scheduler;
#[cfg(test)]
mod tests;
mod worker;
use super::*;
use crate::{library::intent::Step, pages::View};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wdeck_saves::{
    sync::{Baseline, Device, Operation, Outcome, Status as SyncStatus},
    Cancellation,
};
use worker::{Message, Reply};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Pair {
    group: Option<Uuid>,
    base: Option<Baseline>,
    last: u64,
    pending: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Track {
    disabled: bool,
    target: Option<RemotePath>,
    pair: Pair,
}
impl Track {
    fn bind(&mut self, target: &Option<RemotePath>) {
        if self.target != *target {
            self.target.clone_from(target);
            self.pair = Pair::default();
        }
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
    stop: Cancellation,
    started: Instant,
    committing: bool,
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
    launched: HashSet<Uuid>,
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
            launched: HashSet::new(),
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
            a.stop.cancel()
        }
    }
    fn status(&self, id: Uuid) -> GameTask {
        if let Some(task) = self.details.get(&id).and_then(|d| d.task.as_ref()) {
            return task.clone();
        }
        if self.tracks.get(&id).is_some_and(|t| t.pair.pending) {
            return card(GameTaskKind::PendingUpload, "等待上传");
        }
        card(GameTaskKind::Idle, "")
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
    pub(crate) fn save_badge(&self, r: &db::Record) -> Option<GameTask> {
        (r.steam.is_none() && r.install.runner != Runner::Steam && self.sync_enabled(r.install.id))
            .then(|| self.sync.status(r.install.id))
    }
    fn save_track(&mut self, id: Uuid, track: Track) -> Result<()> {
        db::set(&self.db, &Track::key(id), &track)?;
        self.sync.tracks.insert(id, track);
        Ok(())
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
        self.cancel_sync_launch();
        for a in self.sync.active.values() {
            a.stop.cancel()
        }
        self.sync.queue.clear();
        self.sync.details.clear();
        self.sync.launched.retain(|id| {
            self.sync
                .tracks
                .get(id)
                .is_some_and(|t| t.target == self.save_config.target)
        });
        for t in self.sync.tracks.values_mut() {
            t.bind(&self.save_config.target);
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
            self.sync.launched.insert(id);
            if self.pages.view(Role::Home) == Some(View::LaunchSync(id)) {
                self.pop(Role::Home)?;
            }
            self.continue_play(launch)?;
        }
        Ok(())
    }
    pub(crate) fn game_sync_reload(&mut self, games: &[db::Record]) {
        let live: HashSet<_> = games
            .iter()
            .filter(|g| g.steam.is_none() && !g.hidden && g.available)
            .map(|g| g.install.id)
            .collect();
        self.sync.details.retain(|i, _| live.contains(i));
        self.sync.launched.retain(|id| live.contains(id));
        self.sync
            .queue
            .retain(|(i, _, _)| i.is_nil() || live.contains(i));
        for (id, a) in &self.sync.active {
            if !id.is_nil()
                && !games
                    .iter()
                    .any(|g| live.contains(id) && a.install.as_ref() == Some(&g.install))
            {
                a.stop.cancel()
            }
        }
        if self.save_config.enabled && !self.sync.initial {
            let prior: HashSet<_> = self.games.iter().map(|g| g.install.id).collect();
            for id in live.difference(&prior) {
                if self.sync_enabled(*id) {
                    self.request_sync(*id, Kind::Prefetch)
                }
            }
        }
    }
    pub(crate) fn sync_exit(&mut self, id: Uuid) -> Result<()> {
        if !self.sync.launched.remove(&id)
            || !self.sync_enabled(id)
            || !self
                .games
                .iter()
                .any(|r| r.install.id == id && r.steam.is_none())
        {
            return Ok(());
        }
        let mut track = self.track(id);
        track.pair.pending = true;
        self.save_track(id, track)?;
        self.request_sync(id, Kind::Upload);
        self.sync_refresh(id)
    }
    pub(crate) fn shared_save_changed(&mut self, id: Uuid) -> Result<()> {
        if self.sync_enabled(id) {
            let mut track = self.track(id);
            track.pair.pending = true;
            self.save_track(id, track)?;
        }
        self.sync.details.remove(&id);
        self.sync_refresh(id)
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
