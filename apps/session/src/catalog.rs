//! The database keeps a last-known catalogue. Only a fresh complete scan can
//! prove absence. In particular, a missing mount is never an install request.
use super::*;
use crate::pages::{View, STORAGE};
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

/// Produced by the library worker. Keep the displayable directories tied
/// to this scan, separate from the conservative, persisted protection set.
#[derive(Default)]
pub(crate) struct CatalogScan {
    catalog: Option<SteamCatalog>,
    locations: wdeck_browse::SteamLocations,
}

impl CatalogScan {
    pub(crate) fn read(catalog: Option<SteamCatalog>) -> Self {
        let available = catalog
            .iter()
            .flat_map(|scan| &scan.libraries)
            .filter(|library| library.available)
            .map(|library| library.root.as_path());
        let locations = wdeck_browse::SteamLocations::discover(available);
        Self { catalog, locations }
    }
}

#[derive(Default)]
pub(super) struct ScanState {
    visible: HashSet<uuid::Uuid>,
    logo_times: HashMap<uuid::Uuid, std::time::SystemTime>,
    complete: bool,
    pub(super) steam_root: Option<wdeck_launcher::SteamRoot>,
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

#[derive(Default)]
pub(super) struct RuntimeState {
    pub(super) installs: wdeck_launcher::RuntimeDiagnostic,
    pub(super) steam: Option<wdeck_launcher::SteamRootState>,
    pub(super) protection_complete: bool,
}

impl RuntimeState {
    pub(super) fn recommended(&self) -> Option<&wdeck_launcher::RuntimeFingerprint> {
        self.installs.recommended()?.availability.as_ref().ok()
    }

    pub(super) fn unavailable(&self) -> &'static str {
        use wdeck_launcher::SteamRootState;
        match self.steam.as_ref() {
            None => "正在检查本机 Steam 和运行器",
            Some(SteamRootState::Absent) => "未安装普通 Steam，请先在系统中安装并完成初始化",
            Some(SteamRootState::Unavailable(problem)) => problem.message(),
            Some(SteamRootState::Ready(_)) if self.installs.candidates.is_empty() => {
                "正在检查本机运行器"
            }
            Some(SteamRootState::Ready(_)) => "暂时没有可用组合，请在 Steam 中检查安装",
        }
    }
}

pub(super) const STEAM_PROTECTION_INCOMPLETE: &str = "Steam 库位置未确认，请检查库和存储卷后重试";

#[derive(Debug)]
pub(super) struct SteamProtectionIncomplete;

impl std::fmt::Display for SteamProtectionIncomplete {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(STEAM_PROTECTION_INCOMPLETE)
    }
}

impl std::error::Error for SteamProtectionIncomplete {}

pub(super) fn merge_steam_roots(
    previous: &[PathBuf],
    discovered: &wdeck_launcher::SteamRootDiscovery,
    catalogue: Option<&SteamCatalog>,
    steam_running: bool,
    native: bool,
) -> Vec<PathBuf> {
    let mut roots = if native {
        discovered.protected_roots.clone()
    } else {
        Vec::new()
    };
    if let Some(catalogue) = catalogue {
        roots.extend(
            catalogue
                .libraries
                .iter()
                .map(|library| library.root.join("steamapps")),
        );
    }
    if steam_running
        || !discovered.protection_complete
        || catalogue.is_none_or(|catalogue| !catalogue.complete)
    {
        roots.extend(previous.iter().cloned());
    }
    roots.sort();
    roots.dedup();
    roots
}

pub(super) fn check_runtime() -> Result<()> {
    let steam = wdeck_launcher::steam_root_state();
    let installs = steam
        .ready()
        .map(|root| wdeck_launcher::runtime_diagnostic(root.path()))
        .unwrap_or_default();
    let current = RuntimeState {
        installs,
        steam: Some(steam),
        protection_complete: false,
    };
    for candidate in &current.installs.candidates {
        let recommended = if current.installs.recommended == Some(candidate.choice) {
            " · 建议使用"
        } else {
            ""
        };
        let status = match &candidate.availability {
            Ok(runtime) => format!(
                "Proton 构建 {} · Runtime 构建 {}",
                runtime.proton_build, runtime.runtime_build
            ),
            Err(problem) => problem.message().to_owned(),
        };
        println!("{} · {}{}", candidate.choice.label(), status, recommended);
    }
    anyhow::ensure!(current.recommended().is_some(), "{}", current.unavailable());
    Ok(())
}

/// Refresh local Steam protection just before a file worker begins writing.
pub(super) fn steam_protection_revoked<'a>(
    complete: bool,
    added: &[PathBuf],
    mut claims: impl Iterator<Item = &'a std::path::Path>,
) -> bool {
    !complete
        || claims.any(|path| {
            added
                .iter()
                .any(|root| wdeck_storage::lexical_overlap(root, path))
        })
}

pub(super) fn steam_protection_now() -> Result<Vec<PathBuf>> {
    let live = wdeck_launcher::steam_root_discovery();
    anyhow::ensure!(
        live.protection_complete && live.state == wdeck_launcher::steam_root_state(),
        SteamProtectionIncomplete
    );
    Ok(live.protected_roots)
}

pub(super) fn live_steam_protection(mut protected: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if wdeck_launcher::gamescope_x86() {
        protected.extend(steam_protection_now()?);
        protected.sort();
        protected.dedup();
    }
    Ok(protected)
}

pub(super) fn recheck_steam_scope<'a>(
    protected: &[PathBuf],
    mut claims: impl Iterator<Item = &'a std::path::Path>,
) -> Result<()> {
    if wdeck_launcher::gamescope_x86() {
        let live = steam_protection_now()?;
        anyhow::ensure!(
            !claims.any(|path| live
                .iter()
                .filter(|root| !protected.contains(root))
                .any(|root| wdeck_storage::lexical_overlap(root, path))),
            SteamProtectionIncomplete,
        );
    }
    Ok(())
}

impl Core {
    pub(super) fn steam_mutations_allowed(&self) -> bool {
        !wdeck_launcher::gamescope_x86() || self.control.runtime.protection_complete
    }

    pub(super) fn refresh_steam_details(&mut self) -> Result<()> {
        for role in [Role::Home, Role::Shell, pages::GAME] {
            if let Some(View::Details(id) | View::SteamInstall { id, .. }) = self.pages.view(role) {
                if self.game(&id).is_ok_and(|g| g.steam.is_some()) {
                    self.render_page(role)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply_catalog(
        &mut self,
        scan: CatalogScan,
        discovered: &wdeck_launcher::SteamRootDiscovery,
        manual: bool,
    ) -> Result<()> {
        let CatalogScan { catalog, locations } = scan;
        if self.workers.set_steam_locations(locations) {
            for role in [Role::Files, Role::Import] {
                self.ui.emit(role, Event::LocationsChanged);
            }
        }
        let previous_status = self.monitor.catalog.status().to_owned();
        let native = wdeck_launcher::gamescope_x86();
        let tracking = native && (self.tasks.present("steam") || self.run.steam_starting);
        let mut roots = merge_steam_roots(
            &self.steam_roots,
            discovered,
            catalog.as_ref(),
            tracking,
            native,
        );
        let roots_changed = roots != self.steam_roots || self.monitor.catalog.roots_unsaved;
        let outcome = if let Some(catalog) = &catalog {
            db::reconcile_roots(
                &self.db,
                catalog,
                roots_changed.then_some(&roots),
                &self.games,
            )
        } else if roots_changed {
            db::set(&self.db, "steam_roots", &roots).map(|_| false)
        } else {
            Ok(false)
        };
        self.monitor.catalog.roots_unsaved = outcome.is_err();
        if outcome.is_err() {
            roots.extend(self.steam_roots.iter().cloned());
            roots.sort();
            roots.dedup();
        }
        self.steam_roots = roots;
        let proof_root = if catalog.is_some() && outcome.is_ok() {
            discovered.state.ready().cloned()
        } else {
            None
        };
        let root_changed = self.monitor.catalog.steam_root != proof_root;
        self.monitor.catalog.steam_root = proof_root;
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
            || previously_complete != self.monitor.catalog.complete
            || root_changed;
        let changed = outcome.as_ref().is_ok_and(|changed| *changed);
        if outcome.is_err() {
            self.monitor.catalog.last = "检查结果未保存，请检查存储空间后重试".into();
        }
        if changed {
            self.reload()?;
        } else {
            if roots_changed {
                self.protect_roots()?;
            }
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
        if (previous_status != status || manual) && self.pages.view(STORAGE) == Some(View::Storage)
        {
            self.render_page(STORAGE)?;
        }
        if change || changed || manual {
            self.refresh_steam_details()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_intersecting_new_steam_roots_revoke_a_known_file_scope() {
        let source = std::path::Path::new("/media/games/old/game");
        let target = std::path::Path::new("/media/games/new/game");
        assert!(!steam_protection_revoked(
            true,
            &[PathBuf::from("/elsewhere/Steam")],
            [source, target].into_iter()
        ));
        assert!(steam_protection_revoked(
            true,
            &[PathBuf::from("/media/games/new")],
            [source, target].into_iter()
        ));
        assert!(steam_protection_revoked(
            false,
            &[],
            [source, target].into_iter()
        ));
    }

    #[test]
    fn game_locations_use_only_this_scans_available_and_readable_libraries() {
        let home = tempfile::tempdir().unwrap();
        let present = home.path().join("present");
        let offline = home.path().join("offline");
        let missing = home.path().join("missing");
        for root in [&present, &offline] {
            std::fs::create_dir_all(root.join("steamapps/common")).unwrap();
        }
        std::fs::create_dir_all(missing.join("steamapps")).unwrap();
        let mut catalog = sample(&[], false);
        catalog.libraries = vec![
            SteamLibrary {
                root: offline,
                available: false,
            },
            SteamLibrary {
                root: missing,
                available: true,
            },
            SteamLibrary {
                root: present.clone(),
                available: true,
            },
        ];
        let scan = CatalogScan::read(Some(catalog));
        assert_eq!(
            scan.locations,
            wdeck_browse::SteamLocations::discover([present.as_path()])
        );
        assert_ne!(scan.locations, wdeck_browse::SteamLocations::default());
        assert_eq!(
            CatalogScan::read(None).locations,
            wdeck_browse::SteamLocations::default()
        );
    }

    #[test]
    fn remembers_old_active_and_unverified_steam_roots() {
        let old = PathBuf::from("/old/steamapps");
        let new = PathBuf::from("/new/steam");
        let mut discovered = wdeck_launcher::SteamRootDiscovery {
            state: wdeck_launcher::SteamRootState::Absent,
            protected_roots: vec![new.clone()],
            protection_complete: true,
        };
        let catalogue = SteamCatalog {
            games: Vec::new(),
            libraries: Vec::new(),
            unclassified: 0,
            complete: true,
        };
        assert_eq!(
            merge_steam_roots(
                std::slice::from_ref(&old),
                &discovered,
                Some(&catalogue),
                true,
                true
            ),
            vec![new.clone(), old.clone()]
        );
        assert_eq!(
            merge_steam_roots(
                std::slice::from_ref(&old),
                &discovered,
                Some(&catalogue),
                false,
                true
            ),
            vec![new.clone()]
        );
        discovered.protection_complete = false;
        assert_eq!(
            merge_steam_roots(std::slice::from_ref(&old), &discovered, None, false, true),
            vec![new, old]
        );
    }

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
    #[ignore = "local catalogue microbenchmark"]
    fn measure_unchanged_steam_catalog() -> Result<()> {
        use std::time::Instant;
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let ids: Vec<_> = (1..=1_000).map(|n| n.to_string()).collect();
        let ids = ids.iter().map(String::as_str).collect::<Vec<_>>();
        let mut scan = sample(&ids, true);
        for item in &mut scan.games {
            item.artwork.logo = Some(format!("/steam/{}/logo.png", item.app_id).into());
            item.artwork.portrait = Some(format!("/steam/{}/cover.jpg", item.app_id).into());
        }
        assert!(db::reconcile_roots(&db, &scan, None, &[])?);
        let mut local = db::list(&db)?.pop().unwrap();
        local.steam = None;
        local.install.runner = wdeck_protocol::Runner::Proton;
        for n in 1..=2000 {
            local.install.id = uuid::Uuid::from_u128(n);
            db::save(&db, &local)?;
        }
        let current = db::list(&db)?;
        assert_eq!(current.len(), 3000);
        let writes = db.total_changes();
        let mut samples = vec![];
        for _ in 0..25 {
            let start = Instant::now();
            assert!(!db::reconcile_roots(&db, &scan, None, &current)?);
            samples.push(start.elapsed());
        }
        assert_eq!(writes, db.total_changes());
        samples.sort_unstable();
        eprintln!(
            "1000 Steam + 2000 local, 25 scans, median {:?}, p95 {:?}",
            samples[12], samples[23]
        );
        scan.games[10].title.push('!');
        assert!(db::reconcile_roots(&db, &scan, None, &current)?);
        assert_eq!(db.total_changes(), writes + 1);
        Ok(())
    }

    #[test]
    fn unchanged_steam_entries_need_no_sql_and_late_edits_survive() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut catalog = sample(&["10", "11"], true);
        db::reconcile_roots(&db, &catalog, None, &[])?;
        let current = db::list(&db)?;
        let empty = rusqlite::Connection::open_in_memory()?;
        assert!(!db::reconcile_roots(&empty, &catalog, None, &current)?);
        let mut edited = current[0].clone();
        edited.install.name = "Custom".into();
        edited.title_override = true;
        db::save(&db, &edited)?;
        catalog.games[0].title = "New".into();
        assert!(db::reconcile_roots(&db, &catalog, None, &current).is_err());
        assert_eq!(db::get(&db, &edited.id())?, Some(edited));
        assert!(!db::reconcile_roots(&db, &catalog, None, &db::list(&db)?)?);
        Ok(())
    }

    #[test]
    fn steam_logos_follow_cache_until_customized() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db::configure(&db)?;
        let mut catalog = sample(&["10", "11"], true);
        db::reconcile_roots(&db, &catalog, None, &db::list(&db)?)?;
        let mut legacy = db::list(&db)?.pop().unwrap();
        legacy.install.art.logo = "/manual.png".into();
        db::save(&db, &legacy)?;
        for path in ["/logo.png", "/new.png"] {
            for game in &mut catalog.games {
                game.artwork.logo = Some(path.into());
            }
            db::reconcile_roots(&db, &catalog, None, &db::list(&db)?)?;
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
        db::reconcile_roots(&db, &catalog, None, &db::list(&db)?)?;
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
        db::reconcile_roots(&db, &catalog, None, &db::list(&db)?)?;
        let original = db::list(&db)?.pop().unwrap().install;
        let mut edit = original.clone();
        edit.category = "RPG".into();
        edit.art.cover = "/local/custom.png".into();
        catalog.games[0].title = "更新后的游戏".into();
        catalog.games[0].artwork.landscape = Some("/steam/hero.png".into());
        db::reconcile_roots(&db, &catalog, None, &db::list(&db)?)?;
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
        db::reconcile_roots(&db, &catalog, None, &db::list(&db)?)?;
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
        db::reconcile_roots(&db, &first, Some(&old), &db::list(&db)?)?;
        let second = sample(&["11"], true);
        db.execute_batch("CREATE TRIGGER fail_scan BEFORE INSERT ON library BEGIN SELECT RAISE(FAIL,'disk full'); END;")?;
        let fresh = vec![PathBuf::from("/new")];
        assert!(db::reconcile_roots(&db, &second, Some(&fresh), &db::list(&db)?).is_err());
        assert_eq!(
            db::preference::<Vec<PathBuf>>(&db, "steam_roots")?,
            Some(old)
        );
        assert_eq!(db::list(&db)?[0].steam.as_deref(), Some("10"));
        db.execute_batch("DROP TRIGGER fail_scan")?;
        assert!(db::reconcile_roots(
            &db,
            &second,
            Some(&fresh),
            &db::list(&db)?
        )?);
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
            db::reconcile_roots(&db, &c, None, &db::list(&db)?)?;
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
