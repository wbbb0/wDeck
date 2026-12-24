//! Window IDs are presentation handles. A privileged action needs a current,
//! unambiguous process identity from both XRes and the launch tracker.
use crate::{db::Record, focus::Target};
use std::collections::{HashMap, HashSet};
use wdeck_launcher::ProcessIdentity as Process;
use wdeck_platform::WindowInfo;
use wdeck_protocol::{Card, Role};

#[derive(Default)]
pub struct Tasks {
    pub windows: Vec<WindowInfo>,
    pub groups: HashMap<String, Vec<Process>>,
    pub stoppable: HashMap<String, crate::run::StopOffer>,
    pub nested: HashMap<String, uuid::Uuid>,
    pub steam_games: HashSet<String>,
    pub steam_ready: bool,
    pub selected: HashMap<String, u32>,
    ids: HashMap<String, u32>,
    serial: u32,
}
fn active(w: &WindowInfo) -> bool {
    w.mapped && !w.overlay && w.window > 1
}
impl Tasks {
    pub fn steam_busy(
        &self,
        games: &[Record],
        pending: &HashMap<String, std::time::Instant>,
    ) -> bool {
        !self.steam_games.is_empty()
            || pending.contains_key("steam")
            || pending
                .keys()
                .filter_map(|id| uuid::Uuid::try_parse(id).ok())
                .any(|id| {
                    games
                        .iter()
                        .any(|r| r.install.id == id && r.steam.is_some())
                })
    }
    pub fn sole_game(&self, id: &str, pending: &HashMap<String, std::time::Instant>) -> bool {
        self.install(id).is_some()
            && self.present(id)
            && self
                .groups
                .keys()
                .chain(pending.keys())
                .chain(self.steam_games.iter())
                .all(|other| other == id || self.install(other).is_none())
    }

    pub fn present(&self, id: &str) -> bool {
        self.groups.contains_key(id)
    }
    pub fn install<'a>(&self, id: &'a str) -> Option<&'a str> {
        if uuid::Uuid::try_parse(id).is_ok() {
            Some(id)
        } else {
            None
        }
    }
    pub fn bind(&mut self, id: &str, app: Option<u32>) {
        if self.ids.contains_key(id) {
            return;
        }
        self.serial += 1;
        self.ids
            .insert(id.into(), app.unwrap_or(903000 + self.serial));
    }
    pub fn remove(&mut self, id: &str) {
        self.groups.remove(id);
        self.stoppable.remove(id);
        self.nested.remove(id);
        self.selected.remove(id);
        self.steam_games.remove(id);
        self.ids.remove(id);
    }
    pub fn owner(&self, w: &WindowInfo) -> Option<&str> {
        if !w.pid_verified || w.pid == 0 {
            return None;
        }
        let p = Process {
            pid: w.pid,
            start_ticks: w.start_time?,
        };
        let mut owners = self
            .groups
            .iter()
            .filter(|(_, group)| group.contains(&p))
            .map(|(id, _)| id.as_str());
        let id = owners.next()?;
        if owners.next().is_some() {
            return None;
        }
        if self.steam_games.contains(id) && w.app_id != 0 && self.ids.get(id) != Some(&w.app_id) {
            return None;
        }
        Some(id)
    }
    pub fn verified(&self, role: Role, pid: u32, window: u32) -> bool {
        self.windows.iter().any(|w| {
            w.pid == pid
                && w.window == window
                && w.pid_verified
                && w.start_time.is_some()
                && (w.mapped || role.is_layer())
                && (role.is_layer() || w.app_id == role.app_id())
        })
    }
    pub fn owned_window(&self, task: &str) -> Option<&WindowInfo> {
        let selected = self.selected.get(task).copied();
        self.windows
            .iter()
            .filter(|w| active(w) && self.owner(w) == Some(task))
            .max_by_key(|w| {
                (
                    w.transient_for.is_some(),
                    Some(w.window) == selected,
                    !w.title.is_empty(),
                    w.supports_delete,
                    w.window,
                )
            })
    }
    pub fn foreign_id(w: &WindowInfo) -> String {
        format!(
            "window:{}:{}:{}",
            w.window,
            w.pid,
            w.start_time.unwrap_or_default()
        )
    }
    pub fn external<'a>(
        &'a self,
        is_ui: impl Fn(u32, u32) -> bool + 'a,
    ) -> impl Iterator<Item = &'a WindowInfo> {
        self.windows.iter().filter(move |w| {
            active(w)
                && !is_ui(w.window, w.pid)
                && w.pid > 0
                && !w.title.is_empty()
                && self.owner(w).is_none()
                && w.transient_for.is_none()
                && w.supports_delete
                && !(902611..=902616).contains(&w.app_id)
        })
    }
    pub fn target(&self, id: &str, ui: impl Fn(u32, u32) -> bool) -> Option<Target> {
        let w = if id.starts_with("window:") {
            self.external(ui).find(|w| Self::foreign_id(w) == id)?
        } else {
            self.owned_window(id)?
        };
        let app_id = if w.app_id != 0 {
            w.app_id
        } else {
            self.ids.get(id).copied().unwrap_or_default()
        };
        Some(Target {
            task: id.into(),
            window: w.window,
            role: None,
            app_id,
        })
    }
    pub fn cards(
        &self,
        games: &[Record],
        apps: &[wdeck_browse::DesktopApp],
        pending: &HashMap<String, std::time::Instant>,
        ui: impl Fn(u32, u32) -> bool,
    ) -> Vec<Card> {
        let mut list = vec![];
        for key in self.groups.keys() {
            let mut card = Card {
                id: key.clone(),
                ..Default::default()
            };
            let w = self.owned_window(key);
            if w.is_some_and(|w| w.supports_delete) {
                card.close_label = "关闭窗口".into();
            }
            card.subtitle = if w.is_none() {
                "等待窗口".into()
            } else {
                "运行中".into()
            };
            if key == "steam" {
                card.title = "Steam".into();
                let busy = self.steam_busy(games, pending);
                if self.steam_ready && !busy {
                    card.close_label = "退出 Steam".into()
                } else {
                    card.close_label.clear()
                }
                if !self.steam_games.is_empty() {
                    card.subtitle = "游戏运行中".into();
                } else if busy {
                    card.subtitle = "正在启动".into();
                }
            } else if let Some(r) = games.iter().find(|r| r.id() == *key) {
                card.title = r.install.name.clone();
                if r.steam.is_none() {
                    if let Some(offer) = self
                        .stoppable
                        .get(key)
                        .filter(|o| o.after_close || card.close_label.is_empty())
                    {
                        card.terminate_run = Some(offer.run.to_string());
                    }
                }
                card.art = r.install.art.cover.clone();
                if w.is_some() {
                    card.subtitle = r.game(true).origin().into();
                }
            } else if let Some(app) = apps
                .iter()
                .find(|a| Some(a.id.as_str()) == key.strip_prefix("app:"))
            {
                card.title = app.title.clone();
                card.art = app.icon.clone();
            } else {
                card.title = w.map_or("应用", |w| w.title.as_str()).to_owned();
            }
            list.push(card);
        }
        for w in self.external(ui).take(48) {
            list.push(Card {
                id: Self::foreign_id(w),
                title: w.title.chars().take(128).collect(),
                subtitle: "其他窗口".into(),
                ..Default::default()
            });
        }
        list
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_requires_one_known_game_and_no_second_launch() {
        let mut tasks = Tasks::default();
        let mut pending = HashMap::new();
        let first = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        tasks.groups.insert("steam".into(), vec![]);
        assert!(!tasks.sole_game("steam", &pending));
        assert!(!tasks.sole_game(&first, &pending));
        tasks.groups.insert(first.clone(), vec![]);
        tasks.steam_games.insert(first.clone());
        assert!(tasks.sole_game(&first, &pending));
        pending.insert(other.clone(), std::time::Instant::now());
        assert!(!tasks.sole_game(&first, &pending));
        pending.clear();
        tasks.steam_games.insert(other.clone());
        assert!(!tasks.sole_game(&first, &pending));
        tasks.steam_games.remove(&other);
        tasks.groups.insert(other, vec![]);
        assert!(!tasks.sole_game(&first, &pending));
    }

    #[test]
    fn dispatch_does_not_create_a_gap_in_steam_shutdown_protection() {
        let mut tasks = Tasks {
            steam_ready: true,
            ..Default::default()
        };
        tasks.groups.insert("steam".into(), vec![]);
        let id = uuid::Uuid::new_v4();
        let key = id.to_string();
        let record = Record {
            install: wdeck_workflow::Installation {
                id,
                name: "example".into(),
                developer: String::new(),
                root: "/unused".into(),
                origin: None,
                entry: Default::default(),
                runner: wdeck_protocol::Runner::Steam,
                art: Default::default(),
                vndb_work: None,
                vndb_release: None,
            },
            steam: Some("42".into()),
            options: Default::default(),
            title_override: false,
            favorite: false,
            hidden: false,
            last_played: 0,
            added: 0,
            available: true,
        };
        let check = |t: &Tasks, pending: &HashMap<_, _>, busy| {
            let games = std::slice::from_ref(&record);
            assert_eq!(t.steam_busy(games, pending), busy);
            let c = t
                .cards(games, &[], pending, |_, _| false)
                .into_iter()
                .find(|c| c.id == "steam")
                .unwrap();
            assert_eq!(c.close_label.is_empty(), busy);
        };
        let mut pending = HashMap::new();
        check(&tasks, &pending, false);
        pending.insert(key.clone(), std::time::Instant::now());
        tasks.groups.insert(key.clone(), vec![]);
        check(&tasks, &pending, true);
        tasks.steam_games.insert(key.clone());
        pending.remove(&key);
        check(&tasks, &pending, true);
        tasks.remove(&key);
        pending.insert("app:files".into(), std::time::Instant::now());
        check(&tasks, &pending, false);
    }
    fn window() -> WindowInfo {
        WindowInfo {
            window: 501,
            pid: 12,
            pid_verified: true,
            start_time: Some(48),
            transient_for: None,
            app_id: 0,
            class: "example".into(),
            title: "test".into(),
            mapped: true,
            overlay: false,
            supports_delete: true,
        }
    }
    #[test]
    fn pid_reuse_ambiguity_and_untrusted_windows() {
        let mut t = Tasks::default();
        let mut w = window();
        let p = Process {
            pid: 12,
            start_ticks: 48,
        };
        t.groups.insert("game".into(), vec![p]);
        assert_eq!(t.owner(&w), Some("game"));
        w.start_time = Some(49);
        assert!(t.owner(&w).is_none());
        w.start_time = Some(48);
        w.pid_verified = false;
        assert!(t.owner(&w).is_none());
        t.windows.push(w.clone());
        let cards = t.cards(&[], &[], &HashMap::new(), |_, _| false);
        assert!(cards.iter().all(|c| c.close_label.is_empty()));
        w.pid_verified = true;
        t.groups.insert("second".into(), vec![p]);
        assert!(t.owner(&w).is_none());
    }
}
