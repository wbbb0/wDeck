use super::*;
use anyhow::{ensure, Context as _, Result};
use i_slint_backend_winit::{
    winit::event::{ElementState, KeyEvent, MouseButton, Touch, TouchPhase, WindowEvent},
    EventResult, WinitWindowAccessor,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt, PropMode},
    wrapper::ConnectionExt as _,
};

fn sample_presentation(w: &Deck) {
    if w.get_role() == "switcher" {
        if !w.get_modal() && w.get_dialog_progress() <= 0. {
            w.set_painted_dialog_context(w.get_dialog_context());
        }
        w.set_painted_task(w.get_task_view());
    }
    if w.get_pending_popup() {
        w.invoke_present_popups();
    }
    // Clear the last interactive sample on the first covered or hidden frame.
    if w.get_game_grid_active() || w.get_painted_library().valid {
        w.set_painted_library(w.invoke_library_view());
    }
    if w.get_gallery() && !w.get_viewer().open {
        w.set_painted_gallery(w.invoke_gallery_view());
    }
    if w.get_picker() && w.get_picker_games() {
        w.set_painted_picker(w.invoke_picker_view());
    }
}

// Both backend hooks execute inside the redraw. Consume the token only
// after returning to the event loop, if this draw still belongs to the host.
fn record_frame(c: &mut Context) {
    if let Some(regions) = c.shell_regions.as_mut() {
        regions.publish(&c.w, c.notices.ticket);
    }
    sample_presentation(&c.w);
    if c.role.is_layer() {
        c.notice_painted();
    }
    if c.role == Role::Switcher && c.w.get_closing() && !c.w.get_motion_reversing() {
        c.painted_travel = c.w.get_slide_progress();
    }
    let exit = c.exit_token.filter(|_| c.w.get_exit_painted());
    let launch = c.pending_launch_paint();
    if exit.is_none() && launch.is_none() {
        return;
    }
    let generation = c.link.generation;
    slint::Timer::single_shot(Duration::ZERO, move || {
        RT.with(|slot| {
            let mut runtime = slot.borrow_mut();
            let Some(rt) = runtime.as_mut() else { return };
            let c = &mut rt.c;
            if !c.active || c.link.generation != generation {
                return;
            }
            if let Some(context) = launch {
                c.mark_launch_painted(context);
            }
            if let Some(token) = exit.filter(|t| c.exit_token == Some(*t)) {
                c.exit_token = None;
                c.send(Command::TransitionDone(token));
            }
        });
    });
}

#[derive(Default, Clone, Copy, PartialEq)]
enum TouchDrain {
    #[default]
    Idle,
    Pending,
    Cancelling,
}

#[derive(Default)]
pub(super) struct Contacts {
    list: std::cell::Cell<Option<u64>>,
    keyboard: std::cell::Cell<Option<u64>>,
    pointer: std::cell::Cell<Option<Touch>>,
    drain: std::cell::Cell<TouchDrain>,
    mouse: std::cell::Cell<u8>,
    remote: std::cell::Cell<Option<(u64, u64, RemoteButton)>>,
    keys: std::cell::RefCell<
        std::collections::HashSet<i_slint_backend_winit::winit::keyboard::PhysicalKey>,
    >,
}

// Separate the Slint gesture from the X server button state. A canceled
// remote drag must not turn into a release over the original control.
pub(super) fn remote_pointer(
    generation: u64,
    epoch: u64,
    button: RemoteButton,
    pressed: bool,
    point: Option<(i16, i16)>,
) {
    let Some((w, contacts, live)) = RT.with(|slot| {
        let rt = slot.try_borrow().ok()?;
        let c = &rt.as_ref()?.c;
        let live = c.active
            && c.w.get_active()
            && c.frame.input_open()
            && !c.remote_suspended()
            && c.link.generation == generation
            && epoch != 0
            && !c.role.is_layer()
            && c.role != Role::Bottom;
        Some((c.w.clone_strong(), c.contacts.clone(), live))
    }) else {
        return;
    };
    contacts.remote_pointer(
        &w,
        (generation, epoch, button),
        pressed,
        point.filter(|_| live),
    );
}

impl Contacts {
    // A same-window handoff need not generate Focused(false). Never feed
    // Slint a release when its press belonged to the previous binding.
    pub(super) fn revoke(&self) {
        self.list.set(None);
        self.keyboard.set(None);
        self.pointer.set(None);
        self.mouse.set(0);
        self.remote.set(None);
        self.keys.borrow_mut().clear();
    }

    pub(super) fn interrupt(&self, w: &Deck) {
        let touch = self.pointer.take();
        let pressed = self.mouse.get() != 0 || self.remote.get().is_some();
        self.revoke();
        if pressed || touch.is_some() {
            w.window()
                .dispatch_event(slint::platform::WindowEvent::PointerExited);
        }
        // PointerExited clears the grab, but Winit and Slint both keep the
        // admitted finger until they receive its terminal native event.
        let Some(mut touch) = touch else { return };
        self.drain.set(TouchDrain::Pending);
        touch.phase = TouchPhase::Cancelled;
        touch.location = (-1., -1.).into();
        let result = i_slint_backend_winit::invoke_from_active_event_loop(move |el| {
            let Some((w, contacts)) = RT.with(|slot| {
                let rt = slot.borrow();
                let c = &rt.as_ref()?.c;
                Some((c.w.clone_strong(), c.contacts.clone()))
            }) else {
                return;
            };
            contacts.drain.set(TouchDrain::Cancelling);
            let result = w
                .window()
                .dispatch_winit_window_event(el, &WindowEvent::Touch(touch));
            contacts.drain.set(TouchDrain::Idle);
            if result.is_err() {
                let _ = slint::quit_event_loop();
            }
        });
        if result.is_err() {
            let _ = slint::quit_event_loop();
        }
    }

    #[cfg(test)]
    fn allow(&self, id: u64, phase: TouchPhase, blocked: bool) -> bool {
        self.allow_touch(
            Touch {
                id,
                phase,
                device_id: i_slint_backend_winit::winit::event::DeviceId::dummy(),
                location: (0., 0.).into(),
                force: None,
            },
            blocked,
        )
    }

    fn allow_touch(&self, touch: Touch, blocked: bool) -> bool {
        let Touch { id, phase, .. } = touch;
        if blocked {
            return false;
        }
        // Slint emulates one pointer. Only a contact admitted on this side
        // of the gate may finish it, even after a fresh finger has arrived.
        let owner = self
            .pointer
            .get()
            .map(|t| t.id)
            .or(self.list.get())
            .or(self.keyboard.get());
        if owner.is_some_and(|owner| owner != id)
            || self
                .pointer
                .get()
                .is_some_and(|t| t.device_id != touch.device_id)
        {
            return false;
        }
        if phase == TouchPhase::Started {
            self.pointer.set(Some(touch));
            return true;
        }
        if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            self.pointer.set(None);
        }
        owner == Some(id)
    }

    fn allow_key(&self, key: &KeyEvent, synthetic: bool) -> bool {
        let mut held = self.keys.borrow_mut();
        match key.state {
            ElementState::Pressed if key.repeat || synthetic => held.contains(&key.physical_key),
            ElementState::Pressed => held.insert(key.physical_key),
            ElementState::Released => held.remove(&key.physical_key),
        }
    }

    pub(super) fn cancel_remote(&self, w: &Deck) {
        if self.remote.take().is_some() {
            cancel_slider(w);
            w.invoke_cancel_popups();
            w.window()
                .dispatch_event(slint::platform::WindowEvent::PointerExited);
        }
    }

    fn remote_pointer(
        &self,
        w: &Deck,
        owner: (u64, u64, RemoteButton),
        pressed: bool,
        point: Option<(i16, i16)>,
    ) {
        use slint::platform::{PointerEventButton, WindowEvent as Input};
        let Some((x, y)) = point else {
            if self.remote.get() == Some(owner) {
                self.cancel_remote(w);
            }
            return;
        };
        let button = match owner.2 {
            RemoteButton::Left => PointerEventButton::Left,
            RemoteButton::Right => PointerEventButton::Right,
            RemoteButton::Middle => PointerEventButton::Middle,
        };
        let position = slint::PhysicalPosition::new(i32::from(x), i32::from(y))
            .to_logical(w.window().scale_factor());
        if pressed {
            if self.mouse.get() != 0
                || self.pointer.get().is_some()
                || self.drain.get() != TouchDrain::Idle
                || self.remote.get().is_some()
                || (w.get_editing() && owner.2 == RemoteButton::Middle)
            {
                return;
            }
            self.remote.set(Some(owner));
            w.window()
                .dispatch_event(Input::PointerPressed { position, button });
        } else if self.remote.get() == Some(owner) {
            self.remote.set(None);
            w.window()
                .dispatch_event(Input::PointerReleased { position, button });
        }
    }

    fn allow_mouse(&self, button: MouseButton, state: ElementState) -> bool {
        let mask = match button {
            MouseButton::Left => 1,
            MouseButton::Right => 2,
            MouseButton::Middle => 4,
            MouseButton::Back => 8,
            MouseButton::Forward => 16,
            MouseButton::Other(_) => 32,
        };
        let buttons = self.mouse.get();
        if state == ElementState::Pressed {
            self.mouse.set(buttons | mask);
            true
        } else {
            self.mouse.set(buttons & !mask);
            buttons & mask != 0
        }
    }

    fn list_touch(&self, w: &Deck, id: u64, phase: TouchPhase) {
        let tasks = || w.get_role() == "switcher" && w.get_active() && !w.get_nested_sidebar();
        if phase == TouchPhase::Started && self.keyboard.get().is_none() {
            if !(tasks() || w.get_gallery() && !w.get_modal()) {
                let data = if w.get_modal() {
                    w.get_dialog_data()
                } else if w.get_page() {
                    w.get_data()
                } else {
                    return;
                };
                if !data.order.active && !data.tunable && !data.ranges {
                    return;
                }
            }
            self.list.set(Some(id));
        } else if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            let owner = self.list.take();
            if owner.is_none() || phase == TouchPhase::Ended {
                return;
            }
            cancel_slider(w);
            if tasks() || w.get_gallery() {
                w.set_footer_context(w.get_footer_context().wrapping_add(1));
                w.set_dialog_context(w.get_dialog_context().wrapping_add(1));
                if w.get_gallery() {
                    dispatch(Action::Gesture("cancel".into(), 0., 0.));
                }
            } else {
                let data = w.get_data();
                if data.tunable {
                    dispatch(Action::Gesture("tune:cancel-native".into(), 0., 0.));
                } else if data.order.active {
                    dispatch(Action::Gesture("order:cancel".into(), 0., 0.));
                }
            }
        }
    }
}

// Invalidate before Winit turns a cancelled contact into a mouse release.
// Live sliders deliberately survive ordinary page revision changes.
pub(super) fn cancel_slider(w: &Deck) {
    let scroll = w.global::<ScrollInput>();
    scroll.set_capture_epoch(scroll.get_capture_epoch().wrapping_add(1));
}

pub fn run(role: Role, app: impl Application) -> Result<()> {
    run_with(|expected| {
        ensure!(role == expected, "wrong UI role");
        Ok(Box::new(app))
    })
}

/// Select the application once, after the versioned greeting and before any
/// window is created. Neither the socket nor the role can be swapped by the factory.
pub fn run_with(factory: impl FnOnce(Role) -> Result<Box<dyn Application>>) -> Result<()> {
    // A given process uses one display. Never inherit the compositor backend
    // socket as the UI connection on a secondary screen.
    std::env::remove_var("WAYLAND_DISPLAY");
    std::env::set_var("WINIT_UNIX_BACKEND", "x11");
    if std::env::var_os("SLINT_BACKEND").is_none() {
        std::env::set_var("SLINT_BACKEND", "winit-femtovg");
    }
    // Deck already scales its layout to the physical X11 surface. Feeding
    // the panel DPI to FemtoVG as well shrinks its antialias fringe below
    // one pixel. Keep this override local to the built-in UI process.
    if std::env::var_os("SLINT_SCALE_FACTOR").is_none() {
        std::env::set_var("SLINT_SCALE_FACTOR", "1");
    }
    let (mut link, hello) = Link::open()?;
    let Event::Hello {
        role,
        theme: appearance,
        status: indicators,
    } = hello
    else {
        anyhow::bail!("missing handshake")
    };
    let app = factory(role)?;
    let w = Deck::new()?;
    w.on_hud_position(hud::layout);
    w.on_direction_position(hud::place_directions);
    if role.is_layer() {
        w.on_badge_changed(|| {
            let _ = slint::invoke_from_event_loop(|| {
                RT.with(|slot| {
                    if let Some(rt) = slot.borrow_mut().as_mut() {
                        rt.c.check_badge();
                    }
                })
            });
        });
    }
    if role.is_builtin_app() {
        w.on_capture_cover_changed(|| {
            RT.with(|slot| {
                // A change during dispatch is already covered by its epilogue.
                if let Ok(mut rt) = slot.try_borrow_mut() {
                    if let Some(rt) = rt.as_mut() {
                        rt.c.report_visibility();
                        rt.c.report_preview(&*rt.app);
                    }
                }
            });
        });
    }
    w.set_role(role.task().into());
    w.set_awake(role != Role::Bottom);
    w.set_caption(role.caption().into());
    theme(&w, &appearance);
    status(&w, &indicators);
    w.on_menu_key(|| {
        // The keyboard menu key must never mean "clear notifications".
        let menu = RT.with(|slot| {
            slot.try_borrow()
                .is_ok_and(|rt| rt.as_ref().is_some_and(|rt| rt.c.notice_feed().is_none()))
        });
        if menu {
            dispatch(Action::Nav(Nav::Y));
        }
    });
    w.on_open_warnings(|| dispatch(Action::OpenWarnings));
    w.on_action(|s| dispatch(Action::Custom(s.to_string())));
    // Never queue a bare tap to be resolved against a future ticket.
    w.on_open_banner(|| {
        RT.with(|slot| {
            if let Ok(mut runtime) = slot.try_borrow_mut() {
                if let Some(rt) = runtime.as_mut() {
                    rt.c.open_banner();
                }
            }
        });
    });
    w.on_deliver(|id, anchor, cursor, ready| {
        RT.with(|slot| {
            let mut rt = slot.try_borrow_mut().ok()?;
            Some(rt.as_mut()?.c.deliver(id, anchor, cursor, ready))
        })
        .unwrap_or(-1)
    });
    w.on_delivered(|id, ok| {
        RT.with(|slot| {
            if let Ok(mut rt) = slot.try_borrow_mut() {
                if let Some(rt) = rt.as_mut() {
                    rt.c.delivered(id, ok);
                }
            }
        });
    });
    w.on_word_key(|text, modified, shift, repeat| {
        RT.with(|slot| {
            slot.try_borrow_mut().is_ok_and(|mut runtime| {
                runtime.as_mut().is_some_and(|rt| {
                    rt.c.physical_word_key(text.as_str(), modified, shift, repeat)
                })
            })
        })
    });
    w.on_footer_action(|s, context| dispatch(Action::Footer(s.to_string(), context)));
    w.on_select(|i| dispatch(Action::Tab(i.max(0) as usize)));
    w.on_click(|s| dispatch(Action::Click(s.to_string())));
    w.on_context(|s| dispatch(Action::Context(s.to_string())));
    // A local sample only paints the held row. The existing amount callback
    // checks the captured token against the current page on every submission.
    w.global::<ScrollInput>().on_sample(|key, q| {
        RT.with(|slot| {
            let rt = slot.try_borrow().ok()?;
            let field = rt.as_ref()?.c.panel()?.page.field(key.as_str())?;
            let Control::Range {
                min,
                max,
                step,
                value,
            } = field.control
            else {
                return None;
            };
            let tick = input::range_value(min, max, step, value, Some(q), 0)?;
            Some(panel::range_sample(field, Some(tick)))
        })
        .unwrap_or_default()
    });
    w.on_amount(|s, q| dispatch(Action::Range(s.to_string(), q)));
    w.on_gesture(|op, x, y| dispatch(Action::Gesture(op.to_string(), x, y)));
    w.global::<ScrollInput>()
        .on_tune(|op, key, x, y| dispatch(Action::Gesture(format!("tune:{op}:{key}"), x, y)));
    w.on_touch(|op, x, y| dispatch(Action::Touch(op.to_string(), x, y)));
    w.on_wheel(|x, y| dispatch(Action::Wheel(x, y)));
    w.on_scroll_input(|surface, phase, delta| {
        let surface = match surface.as_str() {
            "sheet" => Surface::Sheet,
            "categories" => Surface::Categories,
            "applications" => Surface::Applications,
            "switcher" => Surface::Switcher,
            _ => return,
        };
        let phase = match phase.as_str() {
            "down" => Phase::Down,
            "move" => Phase::Move(delta),
            "up" => Phase::Up,
            "cancel" => Phase::Cancel,
            _ => return,
        };
        dispatch(Action::Scroll(surface, phase));
    });
    w.on_resized(|| dispatch(Action::Resize));
    let weak = w.as_weak();
    // Slint translates a second finger and TouchPhase::Cancelled into a
    // release of the primary mouse button. Neither event is a list drop.
    let contacts = std::rc::Rc::new(Contacts::default());
    let native = contacts.clone();
    let on_window_event = move |event: &WindowEvent| {
        let blocked = super::frame::blocked(event);
        if native.remote.get().is_some()
            && matches!(
                event,
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    ..
                } | WindowEvent::Touch(_)
                    | WindowEvent::CursorLeft { .. }
                    | WindowEvent::KeyboardInput { .. }
            )
        {
            if let Some(w) = weak.upgrade() {
                native.cancel_remote(&w);
            }
        }
        if let WindowEvent::Touch(touch) = event {
            if native.drain.get() == TouchDrain::Cancelling {
                return EventResult::Propagate;
            }
            if native.drain.get() == TouchDrain::Pending || !native.allow_touch(*touch, blocked) {
                return EventResult::PreventDefault;
            }
            if matches!(touch.phase, TouchPhase::Started | TouchPhase::Cancelled) {
                // A second finger or a native cancellation may be translated
                // to a primary-button release by the Slint backend.
                if let Some(w) = weak.upgrade() {
                    w.invoke_cancel_popups();
                }
            }
            let keyboard_contact = &native.keyboard;
            let list_contact = &native.list;
            // The Slint backend emulates one mouse. Never let another finger
            // or a cancelled contact commit a held main/bottom key.
            if let Some(id) = keyboard_contact.get() {
                if touch.id != id {
                    return EventResult::PreventDefault;
                }
                if matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                    keyboard_contact.set(None);
                    if touch.phase == TouchPhase::Cancelled {
                        dispatch(Action::Touch("key-cancel".into(), 0., 0.));
                        if role == Role::Bottom {
                            dispatch(Action::Touch("cancel".into(), 0., 0.));
                        }
                    }
                }
            } else if touch.phase == TouchPhase::Started
                && list_contact.get().is_none()
                && (role == Role::Bottom
                    || weak.upgrade().is_some_and(|w| {
                        // A keyboard backdrop under the sidebar owns no contacts.
                        w.get_editing() || w.get_main_keyboard() && !w.get_active()
                    }))
            {
                keyboard_contact.set(Some(touch.id));
            }
            if touch.phase != TouchPhase::Moved {
                if let Some(w) = weak.upgrade() {
                    native.list_touch(&w, touch.id, touch.phase);
                }
            }
        } else if blocked {
            return EventResult::PreventDefault;
        } else if let WindowEvent::KeyboardInput {
            event,
            is_synthetic,
            ..
        } = event
        {
            if !native.allow_key(event, *is_synthetic) {
                return EventResult::PreventDefault;
            }
        } else if let WindowEvent::MouseInput { button, state, .. } = event {
            if native.drain.get() != TouchDrain::Idle || !native.allow_mouse(*button, *state) {
                return EventResult::PreventDefault;
            }
        }
        match event {
            // Slint's X11 TextInput uses the primary selection on middle click.
            WindowEvent::MouseInput {
                button: MouseButton::Middle,
                ..
            } if weak
                .upgrade()
                .is_some_and(|w| w.get_editing() && w.get_secret()) =>
            {
                return EventResult::PreventDefault;
            }
            WindowEvent::Focused(false) => {
                if let Some(w) = weak.upgrade() {
                    native.interrupt(&w);
                    w.invoke_cancel_popups();
                }
                dispatch(Action::WindowBlur);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            }
            | WindowEvent::Touch(Touch {
                phase: TouchPhase::Started,
                ..
            }) => {
                if role == Role::App(ManagementKind::Gallery) {
                    if let Some(w) = weak.upgrade() {
                        w.set_gallery_touch(matches!(event, WindowEvent::Touch(_)));
                    }
                }
                dispatch(Action::ScrollPress);
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                ..
            }
            | WindowEvent::Touch(Touch {
                phase: TouchPhase::Ended,
                ..
            }) => {
                if let Some(w) = weak.upgrade() {
                    w.global::<ScrollInput>()
                        .set_stopped_surface(Default::default());
                }
            }
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            }
            | WindowEvent::Touch(Touch {
                phase: TouchPhase::Cancelled,
                ..
            }) => {
                dispatch(Action::StopScroll);
            }
            _ => {}
        }
        EventResult::Propagate
    };
    w.window().on_close_requested(|| {
        dispatch(Action::Custom("Exit".into()));
        slint::CloseRequestResponse::KeepWindowShown
    });
    let timed = std::env::var_os("WDECK_TIMING").is_some();
    let notifier = w.window().set_rendering_notifier(move |state, _| {
        if matches!(state, slint::RenderingState::AfterRendering) {
            if timed {
                timing(role, "render");
            }
            RT.with(|slot| {
                let Ok(mut runtime) = slot.try_borrow_mut() else {
                    return;
                };
                let Some(rt) = runtime.as_mut() else { return };
                record_frame(&mut rt.c);
                if rt.c.fling.is_some() {
                    rt.c.schedule_scroll(Duration::ZERO);
                }
            });
        }
    });
    // The software backend draws synchronously on an accepted redraw. Its
    // hook is before drawing, so this cannot prove presentation on screen.
    w.window().on_winit_window_event(move |_, event| {
        let result = on_window_event(event);
        if notifier.is_err()
            && matches!(event, WindowEvent::RedrawRequested)
            && matches!(result, EventResult::Propagate)
        {
            RT.with(|slot| {
                if let Ok(mut runtime) = slot.try_borrow_mut() {
                    if let Some(rt) = runtime.as_mut() {
                        record_frame(&mut rt.c);
                    }
                }
            });
        }
        result
    });
    let standby = role == Role::Switcher && std::env::var_os("WDECK_SWITCHER_STANDBY").is_some();
    if !standby {
        show(&w, role)?;
    }
    link.listen();
    let c = Context {
        base_hints: None,
        input_epoch: 0,
        frame: Default::default(),
        hud: Default::default(),
        contacts,
        w,
        role,
        task: role.task().into(),
        active: false,
        link,
        remote: None,
        picker: None,
        revoked_through: Default::default(),
        transfer: Default::default(),
        underlay: None,
        categories: None,
        map_focus: Default::default(),
        adjusting: None,
        local: None,
        art: Cache::new(),
        edit: None,
        editor_limit: 0,
        editor_token: 0,
        insertion: Default::default(),
        private_surface: None,
        pending_secret: None,
        pointer_action: false,
        last_y: None,
        memory: HashMap::new(),
        keyboard: Keyboard::default(),
        shell_regions: None,
        editor_manual: false,
        words: Default::default(),
        status: indicators,
        theme: appearance,
        exit_token: None,
        painted_travel: 0.,
        launch_anchors: VecDeque::new(),
        waiting_art: String::new(),
        game_launch: None,
        msg_timer: slint::Timer::default(),
        notices: Default::default(),
        scroll_timer: slint::Timer::default(),
        timed,
        contact: None,
        fling: None,
    };
    RT.with(|r| *r.borrow_mut() = Some(Runtime { app, c }));
    slint::run_event_loop_until_quit()?;
    RT.with(|r| r.borrow_mut().take());
    Ok(())
}
// Standby runs the event loop without creating a visible Slint window.
// Register only when the session actually requests the surface. The client
// may already have replied to health probes, so serial is not an online flag.
pub(super) fn show(w: &Deck, role: Role) -> Result<()> {
    let (conn, n) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[n];
    w.window().set_size(slint::PhysicalSize::new(
        screen.width_in_pixels.into(),
        screen.height_in_pixels.into(),
    ));
    let x = if role == Role::Switcher {
        -i32::from(screen.width_in_pixels)
    } else {
        0
    };
    w.window().set_position(slint::PhysicalPosition::new(x, 0));
    w.show()?;
    register(role, conn, 0);
    Ok(())
}
fn register(role: Role, conn: x11rb::rust_connection::RustConnection, tries: u8) {
    slint::Timer::single_shot(
        Duration::from_millis(if tries == 0 { 0 } else { 8 }),
        move || {
            RT.with(|slot| {
                let mut runtime = slot.borrow_mut();
                let Some(rt) = runtime.as_mut() else { return };
                match mark_window(&rt.c.w, role, &conn) {
                    Ok(key) => {
                        if role == Role::Shell {
                            let Ok(mut regions) = ShellRegions::new(conn, key) else {
                                let _ = slint::quit_event_loop();
                                return;
                            };
                            regions.publish(&rt.c.w, rt.c.notices.ticket);
                            rt.c.shell_regions = Some(regions);
                        }
                        rt.c.send(Command::Online { window: key });
                    }
                    Err(_) if tries < 100 => register(role, conn, tries + 1),
                    Err(e) => {
                        eprintln!("UI window: {e}");
                        let _ = slint::quit_event_loop();
                    }
                }
            });
        },
    );
}
// Report only changes to the physical regions Slint paints. The platform
// adapter installs each one only while Session grants that surface.
pub(super) struct ShellRegions {
    connection: x11rb::rust_connection::RustConnection,
    window: u32,
    atom: u32,
    banner_atom: u32,
    banner: [u32; 6],
    last: Option<[u32; 2]>,
}

impl ShellRegions {
    fn new(connection: x11rb::rust_connection::RustConnection, window: u32) -> Result<Self> {
        let atom = connection
            .intern_atom(false, b"_WDECK_KEYBOARD_REGION")?
            .reply()?
            .atom;
        let banner_atom = connection
            .intern_atom(false, b"_WDECK_BANNER_REGION")?
            .reply()?
            .atom;
        Ok(Self {
            connection,
            window,
            atom,
            banner_atom,
            banner: [0; 6],
            last: None,
        })
    }

    fn publish(&mut self, w: &Deck, ticket: u64) {
        let scale = w.window().scale_factor();
        let size = w.window().size();
        let limit = size.height;
        let y = w.get_keyboard_y();
        let pixel = |v: f32| ((v * scale).round() as u32).min(limit);
        if ticket != 0 || self.banner[0] != 0 || self.banner[1] != 0 {
            let bounds = w.get_banner_bounds();
            let horizontal = |v: f32| ((v * scale).round() as u32).min(size.width);
            let rect = if bounds.visible && ticket != 0 {
                [
                    ticket as u32,
                    (ticket >> 32) as u32,
                    horizontal(bounds.x),
                    pixel(bounds.y),
                    horizontal(bounds.x + bounds.width),
                    pixel(bounds.y + bounds.height),
                ]
            } else {
                [0; 6]
            };
            if rect != self.banner
                && self
                    .connection
                    .change_property32(
                        PropMode::REPLACE,
                        self.window,
                        self.banner_atom,
                        AtomEnum::CARDINAL,
                        &rect,
                    )
                    .is_ok()
                && self.connection.flush().is_ok()
            {
                self.banner = rect;
            }
        }
        let band = [pixel(y), pixel(y + w.get_keyboard_height())];
        if self.last == Some(band) {
            return;
        }
        if self
            .connection
            .change_property32(
                PropMode::REPLACE,
                self.window,
                self.atom,
                AtomEnum::CARDINAL,
                &band,
            )
            .is_ok()
            && self.connection.flush().is_ok()
        {
            self.last = Some(band);
        }
    }
}

pub(crate) fn theme(w: &Deck, t: &Theme) {
    let p = w.global::<Palette>();
    p.set_light(t.light);
    p.set_tint(Theme::display_accent(t.accent).into());
    p.set_reduced(t.reduced);
    w.set_quiet(t.quiet);
}
pub(crate) fn status(w: &Deck, s: &Status) {
    w.set_status_indicators(status_indicators(s));
}
fn status_indicators(status: &Status) -> StatusIndicators {
    const WEEKDAYS: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];
    let detail = match status.play_minutes {
        Some(total) if total >= 60 => format!("{}h {:02}m", total / 60, total % 60).into(),
        Some(total) => format!("{total}m").into(),
        None => status
            .weekday
            .and_then(|day| WEEKDAYS.get(usize::from(day)))
            .copied()
            .unwrap_or_default()
            .into(),
    };
    let battery_percent = status
        .battery
        .strip_suffix('%')
        .and_then(|value| value.parse::<u8>().ok())
        .filter(|value| *value <= 100)
        .map_or(-1, i32::from);
    StatusIndicators {
        has_warnings: status.has_warnings,
        wifi_enabled: status.wifi == Some(true),
        bluetooth_enabled: status.bluetooth == Some(true),
        clock: status.clock.as_str().into(),
        detail,
        playing: status.play_minutes.is_some(),
        wifi_bars: status
            .wifi_bars
            .filter(|bars| status.wifi != Some(false) && (1..=3).contains(bars))
            .map_or(0, i32::from),
        bluetooth_connected: status.bluetooth != Some(false) && status.bluetooth_connected,
        plugged: status.plugged,
        battery_percent,
    }
}

pub fn timing(role: Role, event: &str) {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_MONOTONIC is shared by all processes in the local session.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    // Keep diagnostics intact when several children inherit one journal stream.
    let us = ts.tv_sec * 1_000_000 + ts.tv_nsec / 1000;
    let _ = std::io::Write::write_all(
        &mut std::io::stderr(),
        format!("timing {} {event} {us}\n", role.task()).as_bytes(),
    );
}

pub(super) fn window_id(w: &Deck) -> Result<u32> {
    let handle = w.window().window_handle();
    let key = match handle
        .window_handle()
        .map_err(|_| anyhow::anyhow!("X11 handle unavailable"))?
        .as_raw()
    {
        RawWindowHandle::Xlib(h) => h.window as u32,
        RawWindowHandle::Xcb(h) => h.window.get(),
        _ => anyhow::bail!("requires X11"),
    };
    Ok(key)
}
fn mark_window(w: &Deck, role: Role, conn: &x11rb::rust_connection::RustConnection) -> Result<u32> {
    let key = window_id(w)?;
    let property = |name: &[u8], value: u32| -> Result<()> {
        let atom = conn.intern_atom(false, name)?.reply()?.atom;
        conn.change_property32(PropMode::REPLACE, key, atom, AtomEnum::CARDINAL, &[value])?
            .check()?;
        Ok(())
    };
    if !role.is_layer() {
        property(b"STEAM_GAME", role.app_id())?;
    } else {
        // Keep a newly registered secondary layer hidden until the compositor
        // adapter has installed its shape and input policy.
        conn.unmap_window(key)?.check()?;
        if role == Role::Switcher {
            let position = x11rb::protocol::xproto::ConfigureWindowAux::new().x(0).y(0);
            conn.configure_window(key, &position)?.check()?;
        }
    }
    property(b"_WDECK_CLIENT", role.app_id())?;
    property(b"_NET_WM_PID", std::process::id())?;
    conn.flush().context("mark client")?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_grid_owns_one_finger_and_cancellation_cannot_tap() {
        use slint::platform::{
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
            Platform, PointerEventButton, WindowAdapter, WindowEvent,
        };
        use std::{cell::Cell, rc::Rc};
        struct Headless;
        impl Platform for Headless {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
            }
        }
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let w = Deck::new().unwrap();
        w.window().set_size(slint::PhysicalSize::new(1200, 675));
        w.set_role("switcher".into());
        w.set_active(true);
        w.set_switcher_ready(true);
        w.set_switcher_data(SheetData {
            lines: [Line {
                id: "app".into(),
                details: true,
                ..Default::default()
            }]
            .as_slice()
            .into(),
            total: 1,
            ..Default::default()
        });
        w.show().unwrap();
        sample_presentation(&w);
        let taps = Rc::new(Cell::new(0));
        let clicks = taps.clone();
        w.on_click(move |id| {
            assert_eq!(id, "app");
            clicks.set(clicks.get() + 1);
        });
        let menus = Rc::new(Cell::new(0));
        let opens = menus.clone();
        w.on_context(move |id| {
            assert_eq!(id, "app");
            opens.set(opens.get() + 1);
        });
        let contacts = Contacts::default();
        let remote = (1, 4, RemoteButton::Left);
        let card = Some((160, 120));
        contacts.remote_pointer(&w, remote, true, card);
        contacts.remote_pointer(&w, remote, false, None);
        contacts.remote_pointer(&w, remote, false, card);
        assert_eq!(taps.get(), 0);
        contacts.remote_pointer(&w, remote, true, card);
        contacts.remote_pointer(&w, remote, false, card);
        assert_eq!(taps.replace(0), 1);
        sample_presentation(&w);
        let tap = |id, end, position| {
            let button = PointerEventButton::Left;
            assert!(contacts.allow(id, TouchPhase::Started, false));
            contacts.list_touch(&w, id, TouchPhase::Started);
            w.window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            let second = contacts.allow(8, TouchPhase::Started, false);
            assert!(contacts.allow(id, end, false));
            contacts.list_touch(&w, id, end);
            // Slint emits a primary release for native cancellation as well.
            w.window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
            (second, taps.get(), menus.get())
        };
        let card = slint::LogicalPosition::new(160., 120.);
        let close = slint::LogicalPosition::new(370., 40.);
        let footer = w.get_footer_context();
        assert_eq!(tap(7, TouchPhase::Cancelled, card), (false, 0, 0));
        assert_ne!(w.get_footer_context(), footer);
        sample_presentation(&w);
        assert_eq!(tap(9, TouchPhase::Cancelled, close), (false, 0, 0));
        sample_presentation(&w);
        assert_eq!(tap(7, TouchPhase::Ended, card), (false, 1, 0));
        assert_eq!(tap(9, TouchPhase::Ended, close), (false, 1, 1));
        let backs = Rc::new(Cell::new(0));
        let count = backs.clone();
        w.on_action(move |action| {
            assert_eq!(action, "B");
            count.set(count.get() + 1);
        });
        let outside = slint::LogicalPosition::new(580., 650.);
        tap(7, TouchPhase::Cancelled, outside);
        assert_eq!(backs.get(), 0);
        sample_presentation(&w);
        tap(7, TouchPhase::Ended, outside);
        assert_eq!(backs.get(), 1);
        assert_eq!(contacts.list.get(), None);
    }

    #[test]
    fn only_the_captured_finger_can_move_or_end_a_slider() {
        let contacts = Contacts::default();
        contacts.list.set(Some(7));
        for phase in [
            TouchPhase::Started,
            TouchPhase::Moved,
            TouchPhase::Ended,
            TouchPhase::Cancelled,
        ] {
            assert!(!contacts.allow(8, phase, false));
            assert_eq!(contacts.list.get(), Some(7));
        }
        assert!(contacts.allow(7, TouchPhase::Moved, false));
        assert!(contacts.allow(7, TouchPhase::Cancelled, false));
    }

    #[test]
    fn wake_contacts_cannot_release_a_later_press() {
        let contacts = Contacts::default();
        assert!(contacts.allow(1, TouchPhase::Started, false));
        assert!(contacts.allow_mouse(MouseButton::Left, ElementState::Pressed));
        contacts.revoke();
        assert!(!contacts.allow(2, TouchPhase::Started, true));
        assert!(!contacts.allow(3, TouchPhase::Started, true));
        assert!(contacts.allow(4, TouchPhase::Started, false));
        for id in 1..=3 {
            assert!(!contacts.allow(id, TouchPhase::Ended, false));
        }
        assert!(contacts.allow(4, TouchPhase::Ended, false));
        assert!(contacts.allow_mouse(MouseButton::Right, ElementState::Pressed));
        assert!(!contacts.allow_mouse(MouseButton::Left, ElementState::Released));
        assert!(contacts.allow_mouse(MouseButton::Right, ElementState::Released));
        assert!(contacts.allow_mouse(MouseButton::Left, ElementState::Pressed));
        assert!(contacts.allow_mouse(MouseButton::Left, ElementState::Released));
    }

    #[test]
    fn interrupted_native_contacts_do_not_own_the_next_frame() {
        for keyboard in [true, false] {
            let contacts = Contacts::default();
            if keyboard {
                contacts.keyboard.set(Some(7));
            } else {
                contacts.list.set(Some(7));
            }
            contacts.revoke();
            assert_eq!(contacts.keyboard.get(), None);
            assert_eq!(contacts.list.get(), None);
            assert!(!contacts.allow(7, TouchPhase::Moved, false));
            assert!(!contacts.allow(8, TouchPhase::Started, true));
            assert!(!contacts.allow(8, TouchPhase::Ended, false));
            assert!(contacts.allow(9, TouchPhase::Started, false));
            assert!(!contacts.allow(7, TouchPhase::Ended, false));
            assert!(contacts.allow(9, TouchPhase::Ended, false));
            contacts.list.set(Some(10));
            assert!(!contacts.allow(10, TouchPhase::Cancelled, true));
            assert!(contacts.allow(10, TouchPhase::Started, false));
        }
    }

    #[test]
    fn sidebar_play_time_replaces_the_weekday() {
        let mut status = Status {
            clock: "13:07".into(),
            weekday: Some(0),
            ..Status::default()
        };
        let indicators = status_indicators(&status);
        assert_eq!(indicators.clock.as_str(), "13:07");
        assert_eq!(indicators.detail.as_str(), "周日");
        assert!(!indicators.playing);

        for (minutes, label) in [(0, "0m"), (59, "59m"), (60, "1h 00m"), (125, "2h 05m")] {
            status.play_minutes = Some(minutes);
            let indicators = status_indicators(&status);
            assert_eq!(indicators.detail.as_str(), label);
            assert!(indicators.playing);
        }
    }

    #[test]
    fn status_keeps_enabled_and_connected_radios_distinct() {
        let mut status = Status {
            weekday: Some(7),
            battery: "101%".into(),
            wifi: Some(true),
            wifi_bars: Some(4),
            bluetooth: Some(true),
            plugged: true,
            ..Status::default()
        };
        let indicators = status_indicators(&status);
        assert!(indicators.detail.is_empty());
        assert_eq!(indicators.battery_percent, -1);
        assert_eq!(indicators.wifi_bars, 0);
        assert!(!indicators.bluetooth_connected);
        assert!(indicators.bluetooth_enabled);
        assert!(indicators.wifi_enabled);
        assert!(indicators.plugged);

        status.battery = "0%".into();
        status.wifi_bars = Some(1);
        status.bluetooth_connected = true;
        let indicators = status_indicators(&status);
        assert_eq!(indicators.battery_percent, 0);
        assert_eq!(indicators.wifi_bars, 1);
        assert!(indicators.bluetooth_connected);

        status.wifi = Some(false);
        status.bluetooth = Some(false);
        let indicators = status_indicators(&status);
        assert!(!indicators.wifi_enabled);
        assert_eq!(indicators.wifi_bars, 0);
        assert!(!indicators.bluetooth_enabled);
        assert!(!indicators.bluetooth_connected);
    }
}
