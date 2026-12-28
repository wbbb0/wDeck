use super::*;
use wdeck_input::{BottomAction as B, BottomState as Light, MouseButton, Notice};
use workers::Update;

fn seat_allows_inactive(command: &Command) -> bool {
    matches!(
        command,
        Command::TransitionDone(_)
            | Command::Back
            | Command::Editor { visible: false, .. }
            | Command::SettingsEditor {
                revision: 0,
                visible: false,
                ..
            }
            | Command::HideKeyboard { .. }
            | Command::LaunchAnchor { rect: None, .. }
            | Command::CancelBrowse { .. }
            | Command::FileAction(FileActionCommand::Cancel | FileActionCommand::ClearMark)
            | Command::FinishFileTab {
                result: FileTabResult::CancelConnection
                    | FileTabResult::Pick {
                        selection: None,
                        ..
                    },
                ..
            }
            | Command::Bottom {
                event: Touch::Contacts(0)
                    | Touch::Key { down: false, .. }
                    | Touch::Mouse { down: false, .. },
                ..
            }
    )
}

impl Controls {
    // Only a matching completion may publish an absolute write, including its
    // fallback reading after failure. Hardware steps are independent samples.
    fn record_volume(
        &mut self,
        input: bool,
        ticket: Option<u64>,
        reading: Option<wdeck_device::AudioReading>,
    ) -> bool {
        if ticket.is_some_and(|ticket| !self.audio.finish(input, ticket)) {
            return false;
        }
        if input {
            self.snapshot.input_volume = reading;
        } else {
            self.snapshot.output_volume = reading;
        }
        true
    }

    fn record_brightness(&mut self, ticket: u64, light: Option<wdeck_device::Backlight>) -> bool {
        if !self.brightness.finish(ticket) {
            return false;
        }
        self.snapshot.main_backlight = light;
        true
    }
}

impl Core {
    // An asynchronous check may finish while the original input generation
    // is still visible but can no longer authorize a new action.
    pub(super) fn accepts_page_reply(&self, role: Role, generation: u64) -> bool {
        self.focus.valid(generation, role)
            && self.monitor.seat.accepts_input()
            && !self.monitor.motion.closing(generation)
            && !self.control.idle.sleep_in_progress(Instant::now())
            && !self.updater.frontend.writing()
            && self.launch_handoff_allowed()
    }

    pub(super) fn request(&mut self, r: Role, epoch: u64, msg: Request) -> Result<()> {
        if !self.ui.valid(r, epoch, msg.seq) {
            return Ok(());
        }
        // These replies carry no user action. The private channel, serial,
        // navigation and window must all match even before the first heartbeat.
        match msg.command {
            Command::FramePrepared(target) => return self.frame_prepared(r, epoch, target),
            Command::FrameReady(frame) => return self.frame_ready(r, epoch, msg.generation, frame),
            Command::FrameFailed { target, content } => {
                return self.frame_failed(r, epoch, target, content)
            }
            _ => {}
        }
        // A Files tab can lose focus while a credential check is still
        // queued. It may cancel its own request after the input handoff.
        if matches!(r, Role::Files | Role::Import) {
            if let Command::Network(command) = &msg.command {
                if let NetworkCommand::Cancel(serial) = command.as_ref() {
                    self.cancel_network_request(r, epoch, *serial);
                    return Ok(());
                }
            }
        }
        // A hidden client can still retire a capture or close a private editor.
        if let Command::PrivateSurface(change) = msg.command {
            self.preview_privacy(r, epoch, msg.generation, change);
            return Ok(());
        }
        // Home can already be mapped while one of the two exclusive device
        // grabs is still pending. No client may create work in this interval.
        if !self.monitor.accepts(self.managed, &msg.command) {
            if self.monitor.frame.is_none() {
                self.inform("正在连接手柄，请稍候");
            }
            return Ok(());
        }
        let generation = msg.generation;
        if let Command::Pong(challenge) = msg.command {
            self.ui.pong(r, challenge);
            return Ok(());
        }
        if let Command::Online { window } = msg.command {
            if generation != 0 || !self.ui.online(r, window) {
                return Ok(());
            }
            if r == Role::Bottom {
                // Start a new touch client with a closed gate until the
                // backlight worker has confirmed the actual panel state.
                self.control.bottom_lit = false;
                self.control.bottom_requested = self.workers.queue(Work::WakeBottom { request: 0 });
                self.send_input(Input::SetBottomState(if self.control.bottom_requested {
                    Light::Suspended
                } else {
                    Light::Off
                }))?;
                self.ui.emit(
                    r,
                    Event::Activation {
                        sidebar: false,
                        generation: self.focus.epoch,
                        active: true,
                        visible: true,
                        task: "bottom".into(),
                    },
                );
                self.ui.emit(
                    r,
                    Event::Bottom {
                        lit: false,
                        timeout: self.control.bottom_timeout,
                    },
                );
                self.status();
                self.publish_bottom_target();
            } else {
                self.ui.observe_windows(&self.tasks.windows);
                self.services.display.send(platform::Command::Scan)?;
                self.ready_window()?;
            }
            return Ok(());
        }
        // Only the greeting, registration and health traffic can precede
        // verification of this connection's window in the display inventory.
        if self.ui.window(r).is_none() {
            return Ok(());
        }
        // Preserve keepalives, but consume no new commands while a confirmed
        // session exit is outstanding, including requests already in flight.
        if self.control.leaving.is_some() {
            return Ok(());
        }
        // Heartbeats and transaction cleanup still cross the IPC boundary
        // while the desktop seat cannot authorize fresh activity.
        if !self.monitor.seat.accepts_input() && !seat_allows_inactive(&msg.command) {
            if matches!(msg.command, Command::Adjust { .. })
                && self.focus.page_receiver(generation, r).is_some()
            {
                self.emit_page(r, Event::Adjusted(msg.seq));
            }
            return Ok(());
        }
        if r == Role::Bottom {
            if self.focus.confirmed && self.focus.epoch == generation {
                match msg.command {
                    Command::Bottom { sequence, event } => {
                        self.bottom(generation, sequence, event)?
                    }
                    Command::BottomOverride { token } => self.bottom_keyboard_override(token),
                    Command::BottomSurface { keyboard } => self.manual_bottom_keyboard(keyboard),
                    _ => {}
                }
            }
            return Ok(());
        }
        // Home may observe a removed or moved tile while drawing behind a layer.
        // Its current connection may revoke a saved rect even without input focus.
        if r == Role::Home {
            if let Command::LaunchAnchor {
                ref task,
                rect: None,
            } = msg.command
            {
                self.monitor.motion.forget_anchor(task);
                return Ok(());
            }
        }
        if let Command::Notice { id, revision } = msg.command {
            if r == Role::Shell && generation == self.focus.epoch {
                self.open_notice(&id, revision)?;
            }
            return Ok(());
        }
        if matches!(
            msg.command,
            Command::TypeKey { .. } | Command::HideKeyboard { .. }
        ) {
            if r == Role::Shell && generation == self.focus.epoch {
                self.keyboard_command(msg.command)?;
            }
            return Ok(());
        }
        let Some(r) = self.focus.page_receiver(generation, r) else {
            return Ok(());
        };
        if let Command::TransitionDone(token) = msg.command {
            if self.monitor.motion.accepts(generation, r, token) {
                self.motion_painted()?;
            }
            return Ok(());
        }
        if self.monitor.motion.closing(generation) {
            if matches!(msg.command, Command::Back | Command::Home) {
                self.reverse_exit(r)?;
            }
            return Ok(());
        }
        // Commands already queued by the first wake gesture must not activate
        // a control behind the dark main screen. Keep Bottom's own gate intact.
        if self.control.idle.input_blocked() {
            return Ok(());
        }
        // Home can have queued another action before it received the launch
        // visual. Keep the waiting screen exclusive even across that IPC gap.
        if r == Role::Home
            && self.waiting_launch().is_some()
            && !matches!(msg.command, Command::Back | Command::Home)
        {
            return Ok(());
        }
        match msg.command {
            Command::SettingsEditor {
                revision,
                field,
                token,
                visible,
            } if r == pages::SETTINGS => {
                if revision == 0 && field.is_empty() && !visible {
                    if self.pages.release_settings_token(token) {
                        self.editor_target(r, 0, false)?;
                    }
                } else if self.pages.claim_settings_editor(token, revision, field) {
                    self.editor_target(r, token, visible)?;
                }
            }
            Command::SettingsReturn { revision, target } if r == pages::SETTINGS => {
                self.settings_return(revision, target)?;
            }
            Command::Editor { token, visible } if !r.is_management() => {
                self.editor_target(r, token, visible)?;
                if r == Role::Import && token == 0 {
                    self.refresh_import()?;
                }
            }
            Command::Home => self.home_shortcut()?,
            Command::ShowHome if r == Role::Switcher => self.show_home()?,
            Command::LaunchAnchor { task, rect } if r == Role::Home => {
                self.monitor.motion.set_anchor(task, rect);
            }
            Command::Quick if r == Role::Shell => self.return_from_layer()?,
            Command::Back if r == Role::Home && self.dismiss_launch_card() => {}
            Command::Back => self.back(r)?,
            Command::Exit => match r {
                Role::Files => self.close_internal("files")?,
                Role::Import => {
                    if let Some(key) = self.owner_task() {
                        self.close_import_window(&key)?;
                    }
                }
                Role::App(_) => {
                    if let Some(key) = self
                        .owner_task()
                        .filter(|key| self.management.role(key) == Some(r))
                    {
                        self.close_internal(&key)?;
                    }
                }
                Role::Home => self.open(r, Route::Power)?,
                _ => self.resume()?,
            },
            Command::Refresh if r == Role::Home => {
                self.workers.queue(Work::Scan);
                self.workers.queue(Work::Apps);
            }
            Command::Game { id, action } if r == Role::Home && self.pages.view(r).is_none() => {
                self.game_action(&id, action)?
            }
            Command::PreviewBlur { id, blurred }
                if r == Role::Home && self.pages.view(r).is_none() =>
            {
                self.set_preview_blur(&id, blurred)?
            }
            Command::Application { id, pin } if r == Role::Home && self.pages.view(r).is_none() => {
                self.application(&id, pin)?
            }
            Command::Open(route)
                if r == Role::Home
                    || (r == Role::Shell && route == Route::Power)
                    || (matches!(r, Role::Shell | Role::Files | Role::Import)
                        && route == Route::Warnings)
                    || (r == Role::Files && route == Route::Library) =>
            {
                self.open(r, route)?
            }
            Command::Switch { id }
                if r == Role::Switcher && id == updater::SYSTEM && self.updater.active() =>
            {
                self.update_task(true)?
            }
            Command::Switch { id }
                if r == Role::Switcher
                    && self.switchable_task(&id)
                    && !self.imports.hidden(&id) =>
            {
                self.depart(&id, 0)?
            }
            Command::Switch { .. } if r == Role::Switcher => self.cards(),
            Command::Close { id, action } if r == Role::Switcher => self.close(&id, action)?,
            Command::Pause { id, run, paused } if r == Role::Switcher => {
                self.manual_pause(&id, &run, paused)?
            }
            Command::Shelf { tab } if r == Role::Shell && !self.pages.reader_root() => {
                self.pages.shelf = tab;
                self.open_shelf(None)?;
            }
            Command::SettingsCategory(category) if r == pages::SETTINGS => {
                self.settings_category(r, category)?
            }
            Command::Details { revision, key } if r == Role::Shell => {
                self.quick_details(r, revision, &key)?
            }
            Command::Field {
                revision,
                key,
                value,
            } => self.field(r, revision, &key, value)?,
            Command::Adjust {
                revision,
                control_generation,
                key,
                value,
            } => {
                let result = self.adjust_range(r, revision, control_generation, &key, value);
                self.emit_page(r, Event::Adjusted(msg.seq));
                result?;
            }
            Command::Network(request) if matches!(r, Role::Import | Role::Files) => {
                if let Err(error) = self.network_request(r, epoch, *request) {
                    let message = error
                        .downcast_ref::<NetworkError>()
                        .map(|e| e.message())
                        .unwrap_or("操作未完成，请重新选择连接");
                    self.ui
                        .emit(r, Event::Network(NetworkEvent::Error(message.into())));
                }
            }
            Command::FileAction(command) if r == Role::Files => self.file_action(epoch, command)?,
            Command::Browse(request) if matches!(r, Role::Import | Role::Files) => {
                if request.path.as_os_str().is_empty() {
                    self.network_catalog(r);
                }
                let file_action = r == Role::Files && self.files_tasks.browsing(epoch, &request);
                if !self.workers.browse(
                    r,
                    epoch,
                    request.clone(),
                    self.workflow.root().into(),
                    file_action,
                ) {
                    self.ui.emit(
                        r,
                        Event::Browse(Listing::failure(&request, "已有多个目录正在读取，请重试")),
                    );
                }
            }
            Command::CancelBrowse { browser, serial }
                if matches!(r, Role::Import | Role::Files) =>
            {
                self.workers.cancel_browse(r, epoch, browser, serial);
            }
            Command::FinishFileTab { last, result } if r == Role::Files => {
                let previous = self.focus.epoch;
                match result {
                    FileTabResult::CancelConnection => self.finish_add(None)?,
                    FileTabResult::Pick { purpose, selection }
                        if self.transfers.match_picker(purpose) =>
                    {
                        self.transfer_selected(purpose, selection)?;
                    }
                    FileTabResult::Pick { purpose, selection }
                        if self.steam_list_picker_matches(purpose) =>
                    {
                        self.steam_list_picked(purpose, selection)?;
                    }
                    FileTabResult::Pick { purpose, selection } if purpose.is_local() => {
                        self.archive_selection(purpose, selection)?;
                    }
                    FileTabResult::Pick { purpose, selection } if purpose.is_repair() => {
                        self.repair_selection(purpose, selection)?;
                    }
                    FileTabResult::Pick {
                        purpose: Pick::Root,
                        selection: Some(selection),
                    } if self.pages.root_picker => self.choose_root(selection.path)?,
                    FileTabResult::Pick {
                        purpose: Pick::Source,
                        selection: Some(selection),
                    } => {
                        let result = self.workflow.add_from(&self.db, selection)?;
                        self.import_result(result, true)?;
                    }
                    FileTabResult::Pick {
                        selection: None, ..
                    } => self.back(r)?,
                    _ => {}
                }
                if last {
                    if self.focus.epoch == previous {
                        self.close_internal("files")?;
                    } else {
                        self.retire_files()?;
                    }
                }
            }
            Command::DismissPicker if r == Role::Import => {
                if let Some(key) = self.owner_task() {
                    self.workflow.dismiss_picker(&key);
                    self.sync_import_views();
                }
            }
            Command::Select { purpose, selection } if r == Role::Import => {
                if let Some(key) = self.owner_task() {
                    let result = self.workflow.select(&self.db, &key, purpose, selection)?;
                    self.import_result(result, true)?;
                }
            }
            Command::Select {
                purpose: Pick::Source,
                selection,
            } if r == Role::Files => {
                let result = self.workflow.add_from(&self.db, selection)?;
                self.import_result(result, true)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn bottom(&mut self, generation: u64, sequence: u64, event: Touch) -> Result<()> {
        let origin = generation.saturating_mul(1 << 24);
        if sequence <= origin || sequence >= origin + (1 << 24) || sequence < self.bottom_events {
            return Ok(());
        }
        let fresh = sequence > self.bottom_events;
        self.bottom_events = sequence;
        let action = match event {
            Touch::Contacts(n) if n <= 10 => {
                if n != 0 {
                    self.bottom_input_activity();
                }
                return self.send_input(Input::BottomContacts {
                    generation,
                    sequence,
                    count: n as usize,
                    editor: if fresh && n == 1 {
                        self.bottom_editor_grant()
                    } else {
                        None
                    },
                });
            }
            Touch::Move(dx, dy) => B::Move {
                dx: dx.clamp(-700, 700),
                dy: dy.clamp(-700, 700),
            },
            Touch::Scroll(x, y) => B::Scroll {
                horizontal: x.clamp(-8, 8),
                vertical: y.clamp(-8, 8),
            },
            Touch::Mouse { button, down } => {
                let button = match button {
                    1 => MouseButton::Left,
                    2 => MouseButton::Middle,
                    3 => MouseButton::Right,
                    _ => return Ok(()),
                };
                B::MouseButton {
                    button,
                    pressed: down,
                }
            }
            Touch::EditorKey {
                token,
                code,
                ctrl,
                alt,
                shift,
            } => {
                let Ok(key) = serde_json::from_value(serde_json::Value::String(code)) else {
                    return Ok(());
                };
                return self.send_input(Input::BottomEditorKey {
                    generation,
                    sequence,
                    token,
                    key,
                    ctrl,
                    alt,
                    shift,
                });
            }
            Touch::Key { down: true, .. } if self.has_internal_editor() || self.managed => {
                return Ok(())
            }
            Touch::Key { code, down } => {
                let Ok(key) =
                    serde_json::from_value::<wdeck_input::Key>(serde_json::Value::String(code))
                else {
                    return Ok(());
                };
                B::Key { key, pressed: down }
            }
            _ => return Ok(()),
        };
        self.send_input(Input::BottomAction {
            generation,
            sequence,
            action,
        })
    }
    pub(super) fn work(&mut self, event: Update) -> Result<()> {
        match event {
            Update::Memory(generation, tasks) => self.memory_ready(generation, tasks),
            Update::Listed {
                role,
                page,
                epoch,
                file_action,
            } if self.ui.epoch(role) == Some(epoch) => {
                let permit = file_action.and_then(|proof| {
                    self.files_tasks
                        .offered(epoch, page.browser, page.serial, proof)
                });
                self.ui.emit(role, Event::Browse(page));
                if let Some(permit) = permit {
                    self.ui.emit(role, Event::FileAction(permit));
                }
            }
            Update::Listed { .. } => {}
            Update::Catalog(catalog, runtime, steam, user) => {
                let changed = self.control.runtime.installs != runtime
                    || self.control.runtime.steam.as_ref() != Some(&steam.state);
                if wdeck_launcher::gamescope_x86() {
                    let added: Vec<_> = steam
                        .protected_roots
                        .iter()
                        .filter(|path| !self.steam_roots.contains(path))
                        .cloned()
                        .collect();
                    if !steam.protection_complete || !added.is_empty() {
                        self.files_tasks
                            .steam_protection_changed(steam.protection_complete, &added);
                        self.transfers
                            .steam_protection_changed(steam.protection_complete, &added);
                    }
                }
                self.control.runtime.installs = runtime;
                self.control.runtime.steam = Some(steam.state.clone());
                self.control.runtime.protection_complete = steam.protection_complete;
                self.workflow
                    .set_source_protection_complete(self.steam_mutations_allowed());
                self.apply_catalog(catalog, &steam, user)?;
                if user || changed {
                    self.refresh_updates()?;
                }
            }
            Update::RuntimeChecked(role, ticket, fingerprint) => {
                self.adoption_checked(role, ticket, fingerprint)?
            }
            Update::Proxy(ticket, result) => self.proxy_complete(ticket, result)?,
            Update::Legacy(ticket, data) => self.legacy_complete(ticket, data)?,
            Update::Nested(n) => {
                if self.managed {
                    self.control.nested = n;
                }
            }
            Update::Applications(apps) => {
                self.apps = apps;
                self.library();
            }
            Update::Local(status) => {
                if self.monitor.entered_low_battery(&status.power) {
                    self.local_banner("电量较低", "请接入电源或保存游戏");
                }
                self.control.snapshot.merge_local(status);
                self.status();
                self.update_quick()?;
            }
            Update::Radio(status) => {
                self.control.snapshot.merge_radio(status);
                self.status();
                self.update_quick()?;
            }
            Update::QuickToggle(ticket, result) => self.quick_toggle_done(ticket, result)?,
            Update::Audio(status) => {
                self.control.snapshot.merge_audio(status);
                self.update_audio_views()?;
            }
            Update::Main(light) => {
                self.control.snapshot.main_backlight = light;
                self.update_quick()?;
            }
            Update::Startup(result) => self.startup_done(result)?,
            Update::MainIdle(reply) => self.idle_main(reply)?,
            Update::IdleProbe(seat, probe) => {
                if seat.current() {
                    self.idle_probe(probe);
                }
            }
            Update::IdleSleepChecked(seat, expected, allowed) => {
                self.idle_sleep_checked(expected, allowed, seat.current());
            }
            Update::AutoSleepRequested(seat, ok) => self.idle_sleep_report(ok, seat.current())?,
            Update::Brightness(reply) => {
                if self.control.record_brightness(reply.ticket, reply.light) {
                    if let Some(error) = reply.error {
                        self.inform(format!("主屏亮度未调整，{error}"));
                    }
                    self.update_quick()?;
                }
            }
            Update::AudioReset(message) => {
                self.control.audio = Default::default();
                self.workers.finish_audio_reset();
                self.local_banner("音频设备", &message);
            }
            Update::WifiScanned { role, scan, result } => self.wifi_scanned(role, scan, result),
            Update::Page {
                wifi_scan_due,
                role,
                ticket,
                result,
                bottom_adjusted,
                audio,
            } => {
                // A deliberate backlight write applies even if the settings
                // page was dismissed while the system processed the request.
                if bottom_adjusted && !self.control.bottom_lit && !self.control.bottom_requested {
                    self.control.bottom_requested =
                        self.workers.queue(Work::WakeBottom { request: 0 });
                }
                self.device_page(role, ticket, result.map(|p| *p), audio, wifi_scan_due)?;
                if role == pages::SETTINGS {
                    self.resume_settings_frame()?;
                }
            }
            Update::Pairing { role, view, page } => self.pairing_page(role, view, *page),
            Update::Volume(reply) => {
                let indicator = reply.indicator();
                if !self
                    .control
                    .record_volume(reply.input, reply.ticket, reply.reading)
                {
                    return Ok(());
                }
                if reply.scope.as_ref().is_none_or(|scope| scope.live()) {
                    if let Some(error) = reply.error {
                        self.inform(format!("音量未调整，{error}"));
                    }
                }
                self.update_audio_views()?;
                if let Some(indicator) = indicator {
                    self.show_volume_indicator(indicator)?;
                }
            }
            Update::SleepRequested { ok, menu, seat } => {
                // A real suspend can itself retire the seat. Complete the single
                // in-flight request but never navigate a different page/seat.
                self.control.idle.finish_explicit_sleep(ok);
                if seat.current() {
                    self.idle_activity()?;
                    if !ok {
                        self.inform("系统未接受休眠请求");
                    } else if let Some(dialog) = menu {
                        if self.focus.active().and_then(|t| t.role) == Some(dialog.role)
                            && self.pages.sleep_dialog(dialog.role) == Some(dialog)
                        {
                            self.back(dialog.role)?;
                        }
                    }
                }
                self.workers.queue(Work::Status);
            }
            Update::System {
                result,
                action,
                seat,
            } => {
                let Some(role) = self.control.leaving.take() else {
                    return Ok(());
                };
                if result.is_ok() && self.may_finish_exit(&seat) {
                    self.control.transition = Some((role, action, seat));
                    self.done = true;
                } else {
                    if self.pages.waiting_for_exit(role) {
                        self.pop(role)?;
                    }
                    self.inform(result.err().unwrap_or("会话或任务状态已变化，已取消退出"));
                }
            }
            Update::Sleeping(slept) => {
                self.control.bottom_requested = false;
                self.control.bottom_lit = !slept;
                self.keyboard_priority();
                if slept && (self.control.bottom_timeout == 0 || self.bottom_keyboard_active()) {
                    self.control.bottom_requested =
                        self.workers.queue(Work::WakeBottom { request: 0 });
                }
                self.send_input(Input::SetBottomState(if slept {
                    Light::Off
                } else {
                    Light::On
                }))?;
                self.ui.emit(
                    Role::Bottom,
                    Event::Bottom {
                        lit: !slept,
                        timeout: self.control.bottom_timeout,
                    },
                );
                self.refresh_backlights();
            }
            Update::Awakened { request, ok } => {
                self.control.bottom_requested = false;
                self.control.bottom_lit = ok;
                self.keyboard_priority();
                if request == 0 {
                    self.send_input(Input::SetBottomState(if ok {
                        Light::On
                    } else {
                        Light::Off
                    }))?;
                } else {
                    self.send_input(Input::BottomBrightness {
                        request,
                        restored: ok,
                    })?;
                }
                self.ui.emit(
                    Role::Bottom,
                    Event::Bottom {
                        lit: ok,
                        timeout: self.control.bottom_timeout,
                    },
                );
                if !ok {
                    self.inform("副屏背光暂时无法恢复");
                } else {
                    self.refresh_backlights();
                }
            }
        }
        Ok(())
    }
    pub(super) fn restore_frame_limit(&mut self) -> Result<()> {
        if !self.control.restore_pending {
            self.services.power.send(perf::Command::RestoreFrames)?;
            self.control.restore_pending = true;
        }
        self.control.applying = None;
        Ok(())
    }

    pub(super) fn focused_game_performance(&self) -> Option<(perf::GameTarget, perf::Settings)> {
        let (_, record) = self.focused_install()?;
        let target = self.focus.base()?;
        Some((
            perf::GameTarget {
                app_id: target.app_id,
            },
            record.options.performance,
        ))
    }

    pub(super) fn update_performance(&mut self) -> Result<()> {
        if !self.managed || !self.focus.confirmed || !perf::system_controls_supported() {
            return Ok(());
        }
        if self.control.restore_pending {
            return Ok(());
        }
        let Some(target) = self.focus.base() else {
            return Ok(());
        };
        let caps = &self.control.capabilities;
        let (game, mut config) = self
            .focused_game_performance()
            .map_or((None, Default::default()), |(game, config)| {
                (Some(game), config)
            });
        config.profile = caps.effective_profile(config.profile, self.control.profile_override);
        config.frame_limit = config
            .frame_limit
            .filter(|fps| caps.frame_limits.contains(fps));
        let matches = |task: &str, app_id, settings| {
            settings == config
                && (config.frame_limit.is_none() || task == target.task && app_id == target.app_id)
        };
        if self
            .control
            .applying
            .as_ref()
            .map(|(_, task, app, settings)| matches(task, *app, *settings))
            .unwrap_or_else(|| {
                self.control
                    .applied
                    .as_ref()
                    .is_some_and(|(task, app, settings)| matches(task, *app, *settings))
            })
        {
            return Ok(());
        }
        if config == Default::default()
            && self.control.applied.is_none()
            && self.control.applying.is_none()
        {
            return Ok(());
        }
        self.control.control_serial += 1;
        let generation = self.control.control_serial;
        self.services.power.send(perf::Command::Apply {
            generation,
            target: game,
            settings: config,
        })?;
        if config.frame_limit.is_some() {
            self.control.frame_target = Some((target.task.clone(), target.app_id));
        }
        self.control.applying = Some((generation, target.task.clone(), target.app_id, config));
        Ok(())
    }
    pub(super) fn power(&mut self, event: perf::Event) -> Result<()> {
        match event {
            perf::Event::Capabilities(c) => {
                self.control.capabilities = c;
                self.update_performance()?;
                self.update_quick()?;
            }
            perf::Event::CpuAcceleration(mode) => {
                self.control.cpu_pending = false;
                self.control.capabilities.cpu_acceleration = mode;
                if mode.is_none() {
                    self.inform("CPU 加速控制已断开，请检查电源服务");
                }
                self.update_quick()?;
            }
            perf::Event::Applied { generation, state }
                if self
                    .control
                    .applying
                    .as_ref()
                    .is_some_and(|t| t.0 == generation) =>
            {
                if let Some((_, id, app, config)) = self.control.applying.take() {
                    if state.requested_fps.is_none() {
                        self.control.frame_target = None;
                    }
                    self.control.applied = Some((id, app, config));
                }
            }
            perf::Event::FramesRestored(result) => {
                self.control.restore_pending = false;
                self.control.applied = None;
                if let Err(message) = result {
                    if self.monitor.errors.insert("perf") {
                        eprintln!("Performance: {message}");
                    }
                    self.inform("帧率上限恢复未完成，将在退出时重试");
                } else {
                    self.control.frame_target = None;
                }
                if self.focus.phase == focus::Phase::Restore {
                    self.map()?;
                } else {
                    self.update_performance()?;
                }
            }
            perf::Event::Error {
                generation,
                message,
            } => {
                if self.monitor.errors.insert("perf") {
                    eprintln!("Performance: {message}");
                }
                if generation.is_none() {
                    self.inform("性能恢复未完成，将在退出时重试");
                } else if self
                    .control
                    .applying
                    .as_ref()
                    .is_some_and(|v| Some(v.0) == generation)
                {
                    self.control.applying = None;
                    self.control.applied = None;
                    self.inform("性能设置未完全生效，请检查设备状态");
                }
            }
            _ => {}
        }
        Ok(())
    }
    pub(super) fn banner(&mut self, t: Toast) {
        let toast = self.notices.push(t);
        self.show_banner(toast);
    }
    pub(super) fn local_banner(&mut self, title: &str, body: &str) {
        let toast = self.notices.push_local(title, body);
        self.show_banner(toast);
    }
    fn show_banner(&mut self, toast: Toast) {
        self.toast(toast);
        if let Err(error) = self.update_notices() {
            eprintln!("notification refresh: {error}");
        }
    }
    pub(super) fn toast(&mut self, t: Toast) {
        if self.control.leaving.is_some()
            || self.theme.quiet
            || !self.focus.confirmed
            || self
                .focus
                .current
                .as_ref()
                .is_some_and(|s| s.layer.as_ref().is_some_and(|l| !l.passive()))
        {
            return;
        }
        if self.focus.passive_shell_visible() {
            let _ = self.publish_toast(t);
        } else {
            self.deferred_toast = Some(t);
            if self
                .ui
                .start(&self.paths.bin, Role::Shell, &self.theme, &self.status)
                .is_err()
            {
                self.deferred_toast = None;
                return;
            }
            let _ = self.ready_window();
        }
    }
    pub(super) fn publish_toast(&mut self, t: Toast) -> Result<()> {
        if self.theme.quiet || !self.notices.active(&t.id, t.generation) {
            return self.hide_toast();
        }
        let notice = Notice {
            id: t.id.clone(),
            generation: t.generation,
            visible_until: Instant::now() + Duration::from_secs(5),
        };
        self.ui.emit(Role::Shell, Event::Toast(Some(t)));
        self.send_input(Input::SetNotice(Some(notice.clone())))?;
        self.notice = Some(notice);
        Ok(())
    }
    pub(super) fn hide_toast(&mut self) -> Result<()> {
        self.ui.emit(Role::Shell, Event::Toast(None));
        self.notice = None;
        self.deferred_toast = None;
        self.send_input(Input::SetNotice(None))?;
        self.hide_unused_passive_shell()
    }
    pub(super) fn hide_unused_passive_shell(&mut self) -> Result<()> {
        if self.control.keyboard.holds_surface()
            || self.notice.is_some()
            || self.deferred_toast.is_some()
            || self.volume_needs_passive_shell()
        {
            return Ok(());
        }
        if let Some(layer) = self.focus.overlay.as_ref().filter(|l| l.passive()) {
            if let Some(cmd) = self.focus.banner(layer.window, false) {
                self.services.display.send(cmd)?;
            }
        }
        Ok(())
    }
    pub(super) fn open_notice(&mut self, id: &str, revision: u64) -> Result<()> {
        // The passive banner owns no input. Only promote that exact live banner
        // and bind its reader to the focus transaction that replaces it.
        if !self.focus.passive_shell_visible()
            || !self.notice.as_ref().is_some_and(|n| {
                n.id == id && n.generation == revision && n.visible_until > Instant::now()
            })
            || !self.notices.active(id, revision)
        {
            return Ok(());
        }
        self.open_reader(pages::Reader::Notice(id.to_owned()))
    }

    pub(super) fn open_reader(&mut self, reader: pages::Reader) -> Result<()> {
        self.layer(Role::Shell, false)?;
        self.pages.pending_reader = Some((self.focus.epoch, reader));
        Ok(())
    }
}

#[cfg(test)]
mod readback_tests {
    use super::*;
    use wdeck_device::{AudioLevel, AudioReading, Backlight};

    #[test]
    fn superseded_volume_cannot_overwrite_a_newer_snapshot_across_hosts() {
        let mut controls = Controls::default();
        let device = audio::tests::target(7);
        let reading = |percent| {
            Some(AudioReading {
                target: device.clone(),
                level: AudioLevel {
                    percent,
                    muted: false,
                },
            })
        };
        let old = audio::Scope::default();
        for (ticket, scope, level) in [(1, old.clone(), 20), (2, audio::Scope::default(), 80)] {
            let target = audio::Target {
                device: device.clone(),
                scope,
            };
            assert!(controls.audio.request(ticket, target, level, |_| true));
        }
        old.revoke();
        assert!(controls.record_volume(false, Some(2), reading(80)));
        assert!(!controls.record_volume(false, Some(1), reading(20)));
        assert!(!controls.record_volume(false, Some(2), None));
        assert_eq!(controls.snapshot.output_volume, reading(80));
        // Physical steps have no absolute-write ticket.
        assert!(controls.record_volume(false, None, reading(85)));
        assert_eq!(controls.snapshot.output_volume, reading(85));
    }

    #[test]
    fn superseded_brightness_cannot_clear_or_rewind_the_confirmed_level() {
        let mut controls = Controls::default();
        let light = |percent| {
            Some(Backlight {
                max: 100,
                requested: u32::from(percent),
                actual: u32::from(percent),
                percent,
                write_blocked: false,
            })
        };
        assert!(controls.brightness.request(5, 20, |_| true));
        controls.brightness.seal();
        assert!(controls.brightness.request(6, 40, |_| true));
        assert!(!controls.record_brightness(5, light(20)));
        assert_eq!(controls.snapshot.main_backlight, None);
        // Failures may carry a different, authoritative readback.
        assert!(controls.record_brightness(6, light(37)));
        assert!(!controls.record_brightness(5, None));
        assert_eq!(controls.snapshot.main_backlight, light(37));
    }
}
