//! Gesture-local values never replace the page that authorized them.
mod plot;
#[cfg(test)]
mod tests;
use super::{input::range_value, Action, Context, Panel};
use plot::Plot;
use std::time::{Duration, Instant};
use wdeck_protocol::{
    Command, Control, Curve, CurveAxis, Field, Nav, Page, PreviewPhase, PreviewState, RangeEdit,
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Value {
    Point(usize, i32, i32),
    Tick(i32),
}
impl Value {
    fn encode(self) -> String {
        match self {
            Self::Point(i, x, y) => format!("{i},{x},{y}"),
            Self::Tick(value) => value.to_string(),
        }
    }
    fn change(&mut self, field: &Field, dx: i32, dy: i32, at: Option<(f32, f32)>) {
        match (self, &field.control) {
            (Self::Point(i, x, y), Control::Curve(curve)) => {
                let adjust = |axis: &CurveAxis, original, delta, q| {
                    if delta == 0 && at.is_none() {
                        original
                    } else {
                        range_value(axis.min, axis.max, axis.step, original, q, delta)
                            .unwrap_or(original)
                    }
                };
                let a = adjust(&curve.x, *x, dx, at.map(|p| p.0));
                let b = adjust(&curve.y, *y, dy, at.map(|p| p.1));
                if !curve.linked && dy == 0 && at.is_none() {
                    // A horizontal move must preserve even a previously raised local Y.
                    let mut local = curve.clone();
                    local.points[*i] = (*x, *y);
                    if let Some(point) = local.fit(*i, a, b, true) {
                        (*x, *y) = point;
                    }
                } else if let Some(point) = curve.fit(*i, a, b, false) {
                    (*x, *y) = point;
                }
            }
            (Self::Tick(n), Control::Range { min, max, step, .. }) if dx != 0 || at.is_some() => {
                *n = range_value(*min, *max, *step, *n, at.map(|p| p.0), dx).unwrap_or(*n);
            }
            _ => {}
        }
    }
}

struct Gesture {
    timer: slint::Timer,
    index: usize,
    pointer: Option<String>,
    anchor: Option<(f32, f32)>,
    original: Value,
    value: Value,
    last: Option<Instant>,
    pending: bool,
}
/// A projection belongs only to the input owner that submitted it. The
/// authorized Page remains the sole source of acknowledged draft values.
#[derive(Clone, Copy)]
enum Pending {
    Draft(usize, Value),
    Discrete,
    Back,
    Returning,
}
#[derive(Default)]
pub(crate) struct Editor {
    pub state: PreviewState,
    pending: Option<Pending>,
    serial: u64,
    gesture: Option<Gesture>,
    simulation: Option<(String, i32)>,
    points: [usize; 16],
    point: usize,
    fine: Option<usize>,
    plot: Plot,
    audition: bool,
    // A blur or resize can race a submitted edit. Its accepted projection
    // may have transferred the preview before the old cancellation arrived.
    cancel_on_grant: bool,
}

impl Editor {
    pub fn replace(slot: &mut Option<Box<Self>>, old: &Page, new: &Page) {
        if !new
            .fields
            .iter()
            .any(|field| field.range_edit.is_some() || matches!(field.control, Control::Curve(_)))
        {
            *slot = None;
            return;
        }
        let previous = slot.take().unwrap_or_default();
        let same = old.same_sheet(new);
        let mut editor = Self::default();
        if old.id == new.id
            && old
                .management_navigation
                .as_ref()
                .map(|n| (&n.task, &n.entry))
                == new
                    .management_navigation
                    .as_ref()
                    .map(|n| (&n.task, &n.entry))
        {
            editor.points = previous.points;
            editor.point = editor.points.get(new.step).copied().unwrap_or_default();
        }
        if same {
            editor.fine = previous.fine;
            editor.simulation = previous.simulation;
            editor.audition = previous.audition;
            editor.cancel_on_grant = previous.cancel_on_grant && new.revision > old.revision;
            editor.state.active = previous.state.active;
            if new.revision == old.revision {
                editor.serial = previous.serial;
                editor.state = previous.state;
                // A replay of the same grant can arrive while the slider is held.
                // Never carry the press to a changed field or a new revision.
                editor.gesture = previous.gesture.filter(|g| {
                    matches!(g.value, Value::Tick(_))
                        && old.fields.get(g.index) == new.fields.get(g.index)
                });
            }
        }
        if let Some(curve) = new.fields.iter().find_map(|f| {
            if let Control::Curve(c) = &f.control {
                Some(c)
            } else {
                None
            }
        }) {
            editor.point = editor.point.min(curve.points.len() - 1);
            if !curve.editable(editor.point) {
                editor.point = (0..curve.points.len())
                    .find(|&i| curve.editable(i))
                    .unwrap();
            }
            if editor
                .fine
                .is_some_and(|axis| !curve.editable_axes(editor.point)[axis])
            {
                editor.fine = Some(editor.first_axis(curve));
            }
        }
        *slot = Some(Box::new(editor));
    }
    fn select(&mut self, page: &Page, point: usize) {
        self.point = point;
        if let Some(p) = self.points.get_mut(page.step) {
            *p = point;
        }
        self.fine = None;
    }
    fn first_axis(&self, curve: &Curve) -> usize {
        usize::from(!curve.editable_axes(self.point)[0])
    }
    pub fn adjusting(&self) -> bool {
        self.gesture.is_some()
    }
    pub fn moving_point(&self, index: usize) -> bool {
        self.fine.is_none() && matches!(self.value(index), Some(Value::Point(..)))
    }
    pub fn pad_axes(&self, page: &Page) -> Option<[bool; 2]> {
        let g = self.gesture.as_ref().filter(|g| g.pointer.is_none())?;
        Some(match &page.fields[g.index].control {
            Control::Curve(c) => c.editable_axes(self.point),
            _ => [true, false],
        })
    }
    pub fn adjacent(&self, c: &Curve, n: Nav) -> Option<usize> {
        if self.fine.is_some() {
            return None;
        }
        match n {
            Nav::Left => (0..self.point).rev().find(|&i| c.editable(i)),
            Nav::Right => (self.point + 1..c.points.len()).find(|&i| c.editable(i)),
            _ => None,
        }
    }
    fn value(&self, i: usize) -> Option<Value> {
        self.gesture
            .as_ref()
            .map(|g| (g.index, g.value))
            .or(match self.pending {
                Some(Pending::Draft(index, value)) => Some((index, value)),
                _ => None,
            })
            .filter(|&(index, _)| index == i)
            .map(|(_, value)| value)
    }
    pub fn range(&self, i: usize, field: &Field) -> Option<i32> {
        if let Some(Value::Tick(n)) = self.value(i) {
            return Some(n);
        }
        let (key, n) = self.simulation.as_ref()?;
        (field.key == *key
            && matches!(field.range_edit, Some(RangeEdit::Preview(_)))
            && field.preview_checked(&n.to_string()))
        .then_some(*n)
    }
    fn begin(
        &mut self,
        page: &Page,
        index: usize,
        pointer: Option<String>,
        anchor: Option<(f32, f32)>,
    ) -> bool {
        let Some(field) = page.fields.get(index).filter(|f| !f.disabled) else {
            return false;
        };
        let value = match &field.control {
            Control::Curve(c) => {
                let (x, y) = c.points[self.point];
                Value::Point(self.point, x, y)
            }
            Control::Range { value, .. } if field.range_edit.is_some() => {
                Value::Tick(self.range(index, field).unwrap_or(*value))
            }
            _ => return false,
        };
        self.gesture = Some(Gesture {
            index,
            pointer,
            anchor,
            original: value,
            value,
            last: None,
            pending: false,
            timer: slint::Timer::default(),
        });
        true
    }
    fn change(&mut self, page: &Page, dx: i32, dy: i32, at: Option<(f32, f32)>) {
        let g = self.gesture.as_mut().unwrap();
        let old = g.value;
        g.value.change(&page.fields[g.index], dx, dy, at);
        g.pending |= g.value != old;
    }
    fn preview(&mut self, page: &Page, phase: PreviewPhase, out: &mut Vec<Command>) {
        let Some(g) = &self.gesture else {
            return;
        };
        let key = page.fields[g.index].key.clone();
        self.audition = true;
        self.cancel_on_grant = false;
        self.serial += 1;
        out.push(Command::Preview {
            revision: page.revision,
            serial: self.serial,
            key,
            value: g.value.encode(),
            phase,
        });
    }
    fn update(&mut self, page: &Page, now: Instant, out: &mut Vec<Command>) -> Option<Duration> {
        let g = self.gesture.as_mut().filter(|g| g.pending)?;
        if let Some(delay) = g
            .last
            .and_then(|t| Duration::from_millis(100).checked_sub(now.duration_since(t)))
            .filter(|d| !d.is_zero())
        {
            return Some(delay);
        }
        g.last = Some(now);
        g.pending = false;
        self.preview(page, PreviewPhase::Update, out);
        None
    }
    fn end(&mut self, page: &Page, out: &mut Vec<Command>) {
        let Some(g) = &self.gesture else {
            return;
        };
        let changed = g.value != g.original;
        if changed || g.last.is_some() {
            self.preview(page, PreviewPhase::End, out);
        }
        let g = self.gesture.take().unwrap();
        let field = &page.fields[g.index];
        if matches!(field.range_edit, Some(RangeEdit::Preview(_))) {
            if let Value::Tick(n) = g.value {
                self.simulation = Some((field.key.clone(), n));
            }
        } else if changed {
            self.pending = Some(Pending::Draft(g.index, g.value));
            out.push(Command::Field {
                revision: page.revision,
                key: field.key.clone(),
                value: g.value.encode(),
            });
        }
    }
    fn cancel(&mut self, page: &Page) -> Option<Command> {
        self.gesture = None;
        self.simulation = None;
        self.state.marker = None;
        self.state.text.clear();
        if !std::mem::take(&mut self.audition) {
            return None;
        }
        Some(self.revoke_command(page))
    }
    fn revoke_command(&mut self, page: &Page) -> Command {
        self.serial += 1;
        Command::Preview {
            revision: page.revision,
            serial: self.serial,
            key: String::new(),
            value: String::new(),
            phase: PreviewPhase::Cancel,
        }
    }
    fn interrupt(&mut self, page: &Page, blur: bool) -> Option<Command> {
        let submitted = matches!(self.pending, Some(Pending::Draft(..) | Pending::Discrete));
        if blur {
            self.pending = None;
        }
        let cmd = self.cancel(page)?;
        self.cancel_on_grant = submitted;
        Some(cmd)
    }
    fn receive(&mut self, state: PreviewState) -> bool {
        if state.serial == u64::MAX
            || state.serial < self.state.serial
            || state.serial < self.serial
            || state.text.len() > 512
        {
            return false;
        }
        if state.reset {
            self.simulation = None;
            self.gesture = None;
            self.audition = false;
        }
        self.serial = self.serial.max(state.serial);
        self.state = state;
        true
    }
    fn nav(&mut self, p: &mut Panel, n: Nav, out: &mut Vec<Command>) -> bool {
        if let Some(g) = &self.gesture {
            if g.pointer.is_some() {
                return true;
            }
            match n {
                Nav::A | Nav::B => self.end(&p.page, out),
                Nav::Left | Nav::Right | Nav::Up | Nav::Down => {
                    let delta = if matches!(n, Nav::Left | Nav::Down) {
                        -1
                    } else {
                        1
                    };
                    let vertical = matches!(g.value, Value::Point(..))
                        && match self.fine {
                            Some(axis) => axis == 1,
                            None => matches!(n, Nav::Up | Nav::Down),
                        };
                    if vertical {
                        self.change(&p.page, 0, delta, None);
                    } else {
                        self.change(&p.page, delta, 0, None);
                    }
                }
                _ => {}
            }
            return true;
        }
        if n == Nav::A {
            return self.begin(&p.page, p.index, None, None);
        }
        let Some(f) = p.field() else {
            return false;
        };
        if let Control::Curve(c) = &f.control {
            match n {
                Nav::Left if self.fine.is_some() => self.fine = Some(self.first_axis(c)),
                Nav::Right if self.fine == Some(0) && c.editable_axes(self.point)[1] => {
                    self.fine = Some(1)
                }
                Nav::Left | Nav::Right => {
                    if let Some(i) = self.adjacent(c, n) {
                        self.select(&p.page, i);
                    } else {
                        return n == Nav::Left;
                    }
                }
                Nav::Down if self.fine.is_none() => self.fine = Some(self.first_axis(c)),
                Nav::Up if self.fine.is_some() => self.fine = None,
                _ => return false,
            }
            return true;
        }
        if matches!(n, Nav::Left | Nav::Up) && p.step(n) {
            self.fine = match (n, p.field().map(|f| &f.control)) {
                (Nav::Up, Some(Control::Curve(c))) => Some(self.first_axis(c)),
                _ => None,
            };
            return true;
        }
        false
    }
    fn touch(
        &mut self,
        p: &mut Panel,
        epoch: u64,
        op: &str,
        x: f32,
        y: f32,
        out: &mut Vec<Command>,
    ) {
        let Some((phase, key)) = op.split_once(':') else {
            return;
        };
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        if let Some(g) = &mut self.gesture {
            if g.pointer.as_deref() != Some(key) {
                return;
            }
            if phase == "cancel" {
                out.extend(self.cancel(&p.page));
                return;
            }
            if !matches!(phase, "move" | "up") {
                return;
            }
            if let Some((ax, ay)) = g.anchor {
                let (dx, dy) = (x - ax, y - ay);
                if dx.abs() < 2. && dy.abs() < 2. {
                    // Returning to the tap zone restores the exact grant, even
                    // when earlier moves have already reached the preview.
                    g.pending = g.last.is_some() && (g.pending || g.value != g.original);
                    g.value = g.original;
                } else {
                    let (Control::Curve(c), Value::Point(_, a, b)) =
                        (&p.page.fields[g.index].control, g.original)
                    else {
                        return;
                    };
                    let center = self.plot.point(c, a, b);
                    let at = self.plot.fraction(center.x + dx, center.y + dy);
                    self.change(&p.page, 0, 0, Some(at));
                }
            } else {
                self.change(&p.page, 0, 0, Some((x, 0.)));
            }
            if phase == "up" {
                self.end(&p.page, out);
            }
            return;
        }
        let Some((index, field)) = p.page.fields.iter().enumerate().find(|(_, f)| {
            !f.disabled
                && (matches!(f.control, Control::Curve(_)) && f.key == key
                    || f.range_edit.is_some() && p.range_token(f, epoch).as_deref() == Some(key))
        }) else {
            return;
        };
        match (&field.control, phase) {
            (Control::Curve(c), "step")
                if (x == 0. || x == 1.)
                    && y.abs() == 1.
                    && c.editable_axes(self.point)[x as usize] =>
            {
                self.fine = Some(x as usize);
                if self.begin(&p.page, index, None, None) {
                    self.change(
                        &p.page,
                        if x == 0. { y as i32 } else { 0 },
                        if x == 1. { y as i32 } else { 0 },
                        None,
                    );
                    self.end(&p.page, out);
                }
            }
            (Control::Curve(_), "down") => {
                let Some(i) = self.plot.hit(x, y, self.point) else {
                    return;
                };
                self.select(&p.page, i);
                self.begin(&p.page, index, Some(key.to_owned()), Some((x, y)));
            }
            (Control::Range { .. }, "down") => {
                self.begin(&p.page, index, Some(key.to_owned()), None);
            }
            _ => return,
        }
        p.index = index;
    }
    fn input(&mut self, p: &mut Panel, epoch: u64, event: &Action, out: &mut Vec<Command>) -> bool {
        if self.pending.is_some() {
            return true;
        }
        match event {
            Action::Nav(n) => self.nav(p, *n, out),
            Action::Gesture(op, ..) if op == "tune:cancel-native" => {
                out.extend(self.cancel(&p.page));
                true
            }
            Action::Gesture(op, x, y) if op.starts_with("tune:") => {
                self.touch(p, epoch, &op[5..], *x, *y, out);
                true
            }
            _ if self.adjusting() => true,
            Action::Click(key) if p.page.field(key).is_some_and(|f| f.range_edit.is_some()) => {
                p.locate(key);
                true
            }
            _ => false,
        }
    }
}

impl Panel {
    pub(crate) fn tune_submitted(&mut self, cmd: &Command) {
        if self.editor.is_none() {
            return;
        }
        let pending = match cmd {
            Command::Back => Pending::Back,
            Command::Field { key, .. }
                if self
                    .footer(Nav::B)
                    .is_some_and(|(field, _)| field.key == *key) =>
            {
                Pending::Back
            }
            Command::Field { key, .. }
                if self.page.field(key).is_some_and(|f| {
                    matches!(f.control, Control::Toggle(_) | Control::Choice { .. })
                }) =>
            {
                Pending::Discrete
            }
            Command::SettingsReturn { revision, .. } if *revision == self.page.revision => {
                Pending::Returning
            }
            _ => return,
        };
        let editor = self.editor.as_mut().unwrap();
        if matches!(pending, Pending::Discrete) {
            editor.audition = true;
        }
        editor.cancel_on_grant = false;
        editor.pending = Some(pending);
    }
    pub(crate) fn take_transfer_cancel(&mut self) -> Option<Command> {
        let e = self.editor.as_mut()?;
        if !std::mem::take(&mut e.cancel_on_grant) {
            return None;
        }
        Some(e.revoke_command(&self.page))
    }
    pub(crate) fn tune_busy(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|e| e.pending.is_some() || e.adjusting())
    }
    pub(crate) fn tune_preview(&mut self, state: PreviewState) -> bool {
        state.revision == self.page.revision
            && self.editor.as_mut().is_some_and(|e| e.receive(state))
    }
}

impl Context {
    /// A matching service back request ends local-only input before the
    /// management host reads its return target. Ignore a duplicate handshake.
    pub(crate) fn finish_tune_for_return(&mut self) -> bool {
        if let Some(editor) = self.remote.as_mut().and_then(|p| p.editor.as_mut()) {
            if matches!(editor.pending, Some(Pending::Returning)) {
                return false;
            }
            editor.pending = None;
            editor.gesture = None;
            editor.simulation = None;
            editor.audition = false;
            if self.local.as_ref().is_some_and(|p| p.choice.is_some()) {
                self.local = None;
            }
            self.invalidate_dialog_press();
        }
        true
    }
    pub(crate) fn cancel_tune(&mut self) {
        if let Some(panel) = &mut self.remote {
            if let Some(cmd) = panel.editor.as_mut().and_then(|e| {
                e.pending = None;
                e.cancel_on_grant = false;
                e.cancel(&panel.page)
            }) {
                self.send(cmd);
            }
        }
    }
    pub(crate) fn interrupt_tune(&mut self, blur: bool) {
        if let Some(panel) = &mut self.remote {
            if let Some(cmd) = panel
                .editor
                .as_mut()
                .and_then(|e| e.interrupt(&panel.page, blur))
            {
                self.send(cmd);
            }
        }
    }
    pub(super) fn held_tune(&self, event: &Action) -> Option<Value> {
        if !matches!(event, Action::Gesture(op, ..)
            if op.starts_with("tune:move:") || op == "tune:flush")
        {
            return None;
        }
        let gesture = self.panel()?.editor.as_ref()?.gesture.as_ref()?;
        gesture.pointer.as_ref().map(|_| gesture.value)
    }
    // Keep preview scheduling in tune_input, including the final timer flush.
    // Only a changed projection needs painting. Down/up/cancel still own focus.
    pub(super) fn repaint_held(&mut self, previous: Value) -> bool {
        use slint::Model;
        let Some(panel) = self.remote.as_mut() else {
            return false;
        };
        let Some(editor) = &mut panel.editor else {
            return false;
        };
        let Some(Gesture {
            index,
            pointer: Some(token),
            value,
            ..
        }) = &editor.gesture
        else {
            return false;
        };
        // Linked neighbours are projected from the grant, never the last move.
        if *value == previous {
            return true;
        }
        let mut view = self.w.get_data();
        let Value::Tick(tick) = value else {
            if !view.tunable || !editor.drag_point(&panel.page, *index, &mut view.curve) {
                return false;
            }
            self.w.set_data(view);
            return true;
        };
        let Some(i) = index.checked_sub(view.offset as usize) else {
            return false;
        };
        let Some(mut line) = view
            .lines
            .row_data(i)
            .filter(|row| row.range_token.as_str() == token)
        else {
            return false;
        };
        let field = &panel.page.fields[*index];
        let sample = super::panel::range_sample(field, Some(*tick));
        if line.fraction != sample.fraction || line.value != sample.value {
            line.fraction = sample.fraction;
            line.value = sample.value;
            view.lines.set_row_data(i, line);
            if matches!(field.range_edit, Some(RangeEdit::Band)) {
                editor.update_band(&panel.page, &mut view.curve);
                self.w.set_data(view);
            }
        }
        true
    }
    pub(crate) fn tune_input(&mut self, event: &Action) -> bool {
        if self.local.is_some()
            || self.edit.is_some()
            || self.remote.as_ref().is_none_or(|p| p.editor.is_none())
        {
            return false;
        }
        if matches!(
            event,
            Action::Receive(_)
                | Action::Render
                | Action::Resize
                | Action::WindowBlur
                | Action::Nav(Nav::Home)
        ) {
            return false;
        }
        if self.settings_categories_focused()
            || self.settings_waiting()
            || self.remote_suspended()
            || !self.active
        {
            return matches!(event,Action::Gesture(op,..) if op.starts_with("tune:"));
        }
        if matches!(event,Action::Gesture(op,..) if op=="tune:cancel-native") {
            self.invalidate_dialog_press();
        }
        let panel = self.remote.as_mut().unwrap();
        let mut editor = panel.editor.take().unwrap();
        let mut out = Vec::new();
        let mapped = match event {
            Action::Custom(action) => crate::input::navigation(action).map(Action::Nav),
            Action::Dismiss if editor.adjusting() => Some(Action::Nav(Nav::B)),
            _ => None,
        };
        let handled = editor.input(
            panel,
            self.input_epoch,
            mapped.as_ref().unwrap_or(event),
            &mut out,
        );
        if let Some(delay) = editor.update(&panel.page, Instant::now(), &mut out) {
            let timer = &editor.gesture.as_ref().unwrap().timer;
            if !timer.running() {
                timer.start(slint::TimerMode::SingleShot, delay, || {
                    super::dispatch(Action::Gesture("tune:flush".into(), 0., 0.))
                });
            }
        }
        panel.editor = Some(editor);
        for command in out {
            self.send(command);
        }
        handled
    }
}
