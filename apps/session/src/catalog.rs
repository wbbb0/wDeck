//! The database keeps a last-known catalogue. Only a fresh complete scan can
//! prove absence. In particular, a missing mount is never an install request.
use super::*;
use crate::pages::View;
use wdeck_launcher::SteamCatalog;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Installed,
    Absent,
    Unknown,
}
impl State {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Installed => "已检测到安装",
            Self::Absent => "未检测到安装",
            Self::Unknown => "待核实，请检查游戏库是否已挂载",
        }
    }
}

#[derive(Default)]
pub(super) struct ScanState {
    visible: HashSet<uuid::Uuid>,
    logo_times: HashMap<uuid::Uuid, std::time::SystemTime>,
    complete: bool,
    checking: bool,
    roots_unsaved: bool,
    last: String,
}

impl ScanState {
    pub(super) fn busy(&self) -> bool {
        self.checking
    }
    pub(super) fn start(&mut self, queue: impl FnOnce() -> bool) -> bool {
        if self.checking || !queue() {
            return false;
        }
        self.checking = true;
        true
    }
    pub(super) fn state(&self, record: &db::Record) -> State {
        if self.visible.contains(&record.install.id) && record.available {
            State::Installed
        } else if self.complete && !record.available && !self.checking {
            State::Absent
        } else {
            State::Unknown
        }
    }
    pub(super) fn ready(&self, record: &db::Record) -> bool {
        self.state(record) == State::Installed
    }
    pub(super) fn status(&self) -> &str {
        if self.checking {
            "正在检查…"
        } else {
            &self.last
        }
    }
    fn observe(&mut self, catalog: Option<&SteamCatalog>, before: &[db::Record], manual: bool) {
        if manual {
            self.checking = false;
        }
        self.visible.clear();
        self.complete = catalog.is_some_and(|c| c.complete);
        let Some(catalog) = catalog else {
            self.last = "无法读取 Steam 安装，请检查客户端和库盘".into();
            return;
        };
        self.visible.extend(
            catalog
                .games
                .iter()
                .filter(|g| !g.installations.is_empty())
                .filter_map(|g| db::steam_id(&g.app_id)),
        );
        let mut added = self.visible.len();
        let mut missing = 0;
        let mut restored = 0;
        for record in before.iter().filter(|r| r.steam.is_some()) {
            if self.visible.contains(&record.install.id) {
                added = added.saturating_sub(1);
                restored += usize::from(!record.available);
            } else {
                missing += usize::from(record.available);
            }
        }
        let mut report = format!("检测到 {} 款 · 新增 {added}", self.visible.len());
        if restored > 0 {
            report.push_str(&format!(" · 重新找到 {restored}"));
        }
        if self.complete {
            report.push_str(&format!(" · 本次未找到 {missing}"));
        } else {
            let offline = catalog.libraries.iter().filter(|l| !l.available).count();
            report.push_str(&format!(" · 检查不完整，保留 {missing} 项"));
            if offline > 0 {
                report.push_str(&format!(" · {offline} 个库离线"));
            }
            if catalog.unclassified > 0 {
                report.push_str(&format!(" · {} 项无法识别", catalog.unclassified));
            }
        }
        self.last = report;
    }
}

impl Core {
    pub(super) fn refresh_steam_details(&mut self) -> Result<()> {
        for role in [Role::Home, Role::Shell] {
            if let Some(View::Details(id) | View::SteamInstall(id)) = self.pages.view(role) {
                if self.game(&id).is_ok_and(|g| g.steam.is_some()) {
                    self.render_page(role)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply_catalog(
        &mut self,
        catalog: Option<SteamCatalog>,
        manual: bool,
    ) -> Result<()> {
        let previous_status = self.monitor.catalog.status().to_owned();
        let outcome = if let Some(catalog) = &catalog {
            let mut roots = catalog
                .libraries
                .iter()
                .map(|l| l.root.join("steamapps"))
                .collect::<Vec<_>>();
            if !catalog.complete {
                roots.extend(self.steam_roots.iter().cloned());
            }
            roots.sort();
            roots.dedup();
            let outcome = db::reconcile_roots(
                &self.db,
                catalog,
                (roots != self.steam_roots || self.monitor.catalog.roots_unsaved).then_some(&roots),
            );
            self.monitor.catalog.roots_unsaved = outcome.is_err();
            // Even if the disk is full, retain all known protected locations.
            if outcome.is_err() {
                roots.extend(self.steam_roots.iter().cloned());
                roots.sort();
                roots.dedup();
            }
            self.steam_roots = roots;
            outcome
        } else {
            Ok(false)
        };
        let previous = self.monitor.catalog.visible.clone();
        let previously_complete = self.monitor.catalog.complete;
        self.monitor.catalog.observe(
            catalog.as_ref().filter(|_| outcome.is_ok()),
            &self.games,
            manual,
        );
        let logo_change = if let Some(scan) = catalog.as_ref().filter(|_| outcome.is_ok()) {
            let times = scan
                .games
                .iter()
                .filter_map(|g| Some((db::steam_id(&g.app_id)?, g.artwork.logo_modified?)))
                .collect();
            let changed = self.monitor.catalog.logo_times != times;
            self.monitor.catalog.logo_times = times;
            changed
        } else {
            false
        };
        let change = previous != self.monitor.catalog.visible
            || previously_complete != self.monitor.catalog.complete;
        let changed = outcome.as_ref().is_ok_and(|changed| *changed);
        if outcome.is_err() {
            self.monitor.catalog.last = "检查结果未保存，请检查存储空间后重试".into();
        }
        if changed {
            self.reload()?;
        } else {
            self.protect_roots()?;
            if change || logo_change || manual {
                self.library();
            }
        }
        if change || changed || manual {
            self.steam_list_catalogue_changed()?;
        }
        let status = self.monitor.catalog.status().to_owned();
        if manual || (outcome.is_err() && previous_status != status && !self.monitor.catalog.busy())
        {
            self.inform(status.clone());
        }
        if previous_status != status || manual {
            for r in [Role::Home, Role::Shell] {
                if self.pages.view(r) == Some(View::Storage) {
                    self.render_page(r)?;
                }
            }
        }
        if change || changed || manual {
            self.refresh_steam_details()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_launcher::{
        SteamArtwork, SteamGame, SteamInstallState, SteamInstallation, SteamLibrary,
    };
    fn sample(ids: &[&str], complete: bool) -> SteamCatalog {
        SteamCatalog {
            games: ids
                .iter()
                .map(|id| SteamGame {
                    app_id: id.to_string(),
                    title: format!("App {id}"),
                    demo: false,
                    artwork: SteamArtwork::default(),
                    installations: vec![SteamInstallation {
                        library: "/sample".into(),
                        path: format!("/sample/{id}").into(),
                        state: SteamInstallState::Ready,
                        build_id: None,
                    }],
                })
                .collect(),
            libraries: vec![SteamLibrary {
                root: "/external".into(),
                available: complete,
            }],
            unclassified: 0,
            complete,
        }
    }
    #[test]
    fn manual_result_is_not_completed_by_an_earlier_automatic_scan() {
        let mut state = ScanState::default();
        assert!(!state.start(|| false));
        assert!(state.start(|| true));
        assert!(!state.start(|| panic!()));
        state.observe(Some(&sample(&["1"], true)), &[], false);
        assert!(state.busy());
        state.observe(None, &[], true);
        assert!(!state.busy() && state.status().contains("无法读取"));
        assert!(state.visible.is_empty());
    }

    #[test]
    fn steam_logos_follow_cache_until_customized() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut catalog = sample(&["10", "11"], true);
        db::reconcile_roots(&db, &catalog, None)?;
        let mut legacy = db::list(&db)?.pop().unwrap();
        legacy.install.art.logo = "/manual.png".into();
        db::save(&db, &legacy)?;
        for path in ["/logo.png", "/new.png"] {
            for game in &mut catalog.games {
                game.artwork.logo = Some(path.into());
            }
            db::reconcile_roots(&db, &catalog, None)?;
            for row in db::list(&db)? {
                assert_eq!(
                    row.install.art.logo,
                    if row.steam == legacy.steam {
                        "/manual.png"
                    } else {
                        path
                    }
                );
            }
        }
        let original = db::list(&db)?
            .into_iter()
            .find(|r| r.steam != legacy.steam)
            .unwrap()
            .install;
        let mut edit = original.clone();
        edit.art.logo.clear();
        let tx = db.unchecked_transaction()?;
        db::register_workflow(&tx, &edit, Some(&original))?;
        tx.commit()?;
        db::reconcile_roots(&db, &catalog, None)?;
        assert!(db::list(&db)?
            .into_iter()
            .find(|r| r.steam != legacy.steam)
            .unwrap()
            .install
            .art
            .logo
            .is_empty());
        Ok(())
    }

    #[test]
    fn editing_steam_category_and_cover_does_not_freeze_title_or_hero() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut catalog = sample(&["10"], true);
        db::reconcile_roots(&db, &catalog, None)?;
        let original = db::list(&db)?.pop().unwrap().install;
        let mut edit = original.clone();
        edit.category = "RPG".into();
        edit.art.cover = "/local/custom.png".into();
        catalog.games[0].title = "更新后的游戏".into();
        catalog.games[0].artwork.landscape = Some("/steam/hero.png".into());
        db::reconcile_roots(&db, &catalog, None)?;
        let tx = db.unchecked_transaction()?;
        db::register_workflow(&tx, &edit, Some(&original))?;
        tx.commit()?;
        let current = db::list(&db)?.pop().unwrap();
        assert_eq!(current.install.name, "更新后的游戏");
        assert_eq!(current.install.art.hero, "/steam/hero.png");
        assert_eq!(current.install.category, "RPG");
        assert_eq!(current.install.art.cover, "/local/custom.png");
        assert_eq!(current.art_overrides, 1);
        assert!(!current.title_override);
        catalog.games[0].title = "新版本".into();
        catalog.games[0].artwork.landscape = Some("/steam/hero_v2.png".into());
        catalog.games[0].artwork.portrait = Some("/steam/portrait.png".into());
        db::reconcile_roots(&db, &catalog, None)?;
        let current = db::list(&db)?.pop().unwrap();
        assert_eq!(current.install.name, "新版本");
        assert_eq!(current.install.art.hero, "/steam/hero_v2.png");
        assert_eq!(current.install.art.cover, "/local/custom.png");
        Ok(())
    }

    #[test]
    fn failed_scan_transaction_keeps_old_games_and_mounts() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let first = sample(&["10"], true);
        let old = vec![PathBuf::from("/old")];
        db::reconcile_roots(&db, &first, Some(&old))?;
        let second = sample(&["11"], true);
        db.execute_batch("CREATE TRIGGER fail_scan BEFORE INSERT ON library BEGIN SELECT RAISE(FAIL,'disk full'); END;")?;
        let fresh = vec![PathBuf::from("/new")];
        assert!(db::reconcile_roots(&db, &second, Some(&fresh)).is_err());
        assert_eq!(
            db::preference::<Vec<PathBuf>>(&db, "steam_roots")?,
            Some(old)
        );
        assert_eq!(db::list(&db)?[0].steam.as_deref(), Some("10"));
        db.execute_batch("DROP TRIGGER fail_scan")?;
        assert!(db::reconcile_roots(&db, &second, Some(&fresh))?);
        Ok(())
    }

    #[test]
    fn losing_a_library_preserves_records_and_never_offers_install_until_proven_absent(
    ) -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut s = ScanState::default();
        let mut games = vec![];
        for (ids, complete, expected) in [
            (vec!["11", "12"], true, State::Installed),
            (vec!["12"], false, State::Unknown),
            (vec!["12"], true, State::Absent),
            (vec!["12"], false, State::Unknown),
            (vec!["11", "12"], true, State::Installed),
        ] {
            let c = sample(&ids, complete);
            s.observe(Some(&c), &games, true);
            db::reconcile_roots(&db, &c, None)?;
            games = db::list(&db)?;
            assert_eq!(games.len(), 2);
            let first = games
                .iter()
                .find(|g| g.steam.as_deref() == Some("11"))
                .unwrap();
            assert_eq!(s.state(first), expected);
            if !complete {
                assert!(s.status().contains("1 个库离线"));
            }
            if expected == State::Absent {
                assert!(s.start(|| true));
                assert_eq!(s.state(first), State::Unknown);
            }
        }
        Ok(())
    }
}
