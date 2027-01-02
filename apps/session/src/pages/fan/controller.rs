use super::*;
use perf::fan::{now_ms, Action, Boost, Failure, Reason, Reply, Request, Status};
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

const KEY: &str = "fan.ayn,odin3";
const POCKET_KEY: &str = "fan.ayaneo,pocketds";
const EXTENDED_KEY: &str = "fan.ayn,odin3.extended";
const LIMIT: u64 = i64::MAX as u64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Overrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    eco: Option<Curve>,
    #[serde(skip_serializing_if = "Option::is_none")]
    balanced: Option<Curve>,
    #[serde(skip_serializing_if = "Option::is_none")]
    performance: Option<Curve>,
}
impl Overrides {
    fn value(mut self, p: Profile) -> Option<Curve> {
        *self.slot(p)
    }
    fn slot(&mut self, p: Profile) -> &mut Option<Curve> {
        match p {
            Profile::Eco => &mut self.eco,
            Profile::Balanced => &mut self.balanced,
            Profile::Performance => &mut self.performance,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Extensions {
    original: Overrides,
    projected: Overrides,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    version: u8,
    revision: u64,
    profiles: Overrides,
    // Older cores reject unknown curve fields, so keep the v1 row unchanged.
    #[serde(skip)]
    extended: Extensions,
}
impl Default for Saved {
    fn default() -> Self {
        Self {
            version: 1,
            revision: 0,
            profiles: Overrides::default(),
            extended: Extensions::default(),
        }
    }
}

impl Saved {
    fn read(db: &rusqlite::Connection, pocket: bool) -> Result<Self> {
        if pocket {
            return Ok(db::preference(db, POCKET_KEY)?.unwrap_or_default());
        }
        let mut saved = db::preference::<Self>(db, KEY)?.unwrap_or_default();
        saved.extended = db::preference(db, EXTENDED_KEY)?.unwrap_or_default();
        Ok(saved)
    }

    fn curve(&self, p: Profile) -> Option<Curve> {
        let base = self.profiles.value(p)?;
        // The extension belongs to this exact base curve. A legacy core can
        // independently drop or replace any override without updating it.
        Some(
            self.extended
                .original
                .value(p)
                .filter(|_| self.extended.projected.value(p) == Some(base))
                .unwrap_or(base),
        )
    }

    fn resolve(&self, c: &Capabilities) -> Option<Profiles<Curve>> {
        if self.version != 1 || self.revision > LIMIT {
            return None;
        }
        let mut profiles = c.defaults;
        for &p in Profile::ALL {
            if let Some(mut curve) = self.curve(p) {
                // Only project onto this lease's capabilities. The saved
                // preferences survive a downgrade and later reconnection.
                curve.stop &= c.stop;
                if !c.hot {
                    curve.hot = None;
                } else if c.fixed.is_none() {
                    curve.hot.get_or_insert(100);
                    project_points(&mut curve);
                }
                if !c.linked {
                    curve.points = self.profiles.value(p)?.points;
                }
                if !c.boost {
                    curve.boost = Boost::default();
                }
                if !c.allows(p, &curve) {
                    return None;
                }
                profiles[p] = curve;
            }
        }
        Some(profiles)
    }
    fn commit(
        &mut self,
        db: &rusqlite::Connection,
        p: Profile,
        curve: Option<Curve>,
        c: &Capabilities,
    ) -> Result<()> {
        let mut next = self.clone();
        ensure!(next.revision < LIMIT);
        next.revision += 1;
        ensure!(curve.is_none_or(|v| c.allows(p, &v)));
        for &profile in Profile::ALL {
            let prior = self.curve(profile);
            let mut value = prior;
            if profile == p {
                value = curve;
                if let (Some(v), Some(old)) = (&mut value, prior) {
                    if !c.linked
                        && self
                            .profiles
                            .value(p)
                            .is_some_and(|base| v.points == base.points)
                    {
                        v.points = old.points;
                    }
                    if !c.hot {
                        v.hot = old.hot.map(|hot| hot.max(v.points[3].1));
                    }
                    if !c.stop {
                        v.stop = old.stop;
                    }
                    if !c.boost {
                        v.boost = old.boost;
                    }
                    if v.stop {
                        v.points[0].0 = v.points[0].0.min(c.max_restart.saturating_sub(v.h));
                    }
                }
            }
            let projected = value.map(|v| c.legacy(profile, v));
            *next.profiles.slot(profile) = projected;
            let extended = value != projected;
            *next.extended.original.slot(profile) = value.filter(|_| extended);
            *next.extended.projected.slot(profile) = projected.filter(|_| extended);
        }
        ensure!(next.resolve(c).is_some());
        let transaction = db.unchecked_transaction()?;
        let pocket = c.fixed.is_some();
        ensure!(Self::read(&transaction, pocket)? == *self, "风扇配置已更改");
        db::set(&transaction, if pocket { POCKET_KEY } else { KEY }, &next)?;
        if !pocket {
            if next.extended == Extensions::default() {
                transaction.execute("DELETE FROM preferences WHERE name=?1", [EXTENDED_KEY])?;
            } else {
                db::set(&transaction, EXTENDED_KEY, &next.extended)?;
            }
        }
        transaction.commit()?;
        *self = next;
        Ok(())
    }
}

struct Audition {
    profile: Profile,
    curve: Curve,
    step: u8,
    at_ms: u64,
    pending: bool,
    renew: u64,
}

#[derive(Default, PartialEq, Eq)]
enum Compatibility {
    #[default]
    Ready,
    Unreadable,
    Rejected,
}

#[derive(Default)]
pub(crate) struct Controller {
    enabled: bool,
    pocket: bool,
    pub(super) caps: Option<Box<Capabilities>>,
    saved: Saved,
    compatibility: Compatibility,
    failure: Option<Failure>,
    lease: u64,
    status: Option<Status>,
    ticket: u64,
    waiting: Option<Request>,
    hello: bool,
    apply: bool,
    cancel: bool,
    audition: Option<Audition>,
    last_preview: Option<u64>,
    poll: u64,
    retry: Option<u64>,
    attempts: u8,
    established: u64,
}

impl Controller {
    // Observe the existing lease. A refresh must not start an audition or
    // reapply a saved curve, and a failed connection cannot prove absence.
    fn service_labels(&self) -> (&'static str, &'static str) {
        if self.connected() {
            ("可用", "")
        } else if self.hello || self.waiting.is_some() || self.retry.is_some() {
            ("正在连接", "正在连接电源与散热服务")
        } else {
            match self.failure {
                Some(Failure::Incompatible) => ("需要更新", "请更新电源与散热服务"),
                Some(Failure::Unsupported) => ("当前设备不支持", "当前设备不支持风扇控制"),
                _ => ("暂时无法确认", "电源与散热服务暂时不可用"),
            }
        }
    }

    pub(in crate::pages) fn service_status(&self) -> Option<&'static str> {
        self.enabled.then(|| self.service_labels().0)
    }

    pub(in crate::pages) fn entry(&self) -> Option<Field> {
        self.enabled.then(|| {
            Field::new("fan.curve", "风扇曲线")
                .child()
                .glyph("power")
                .unavailable_if(!self.connected(), self.service_labels().1)
        })
    }

    pub(super) fn connected(&self) -> bool {
        self.lease != 0
    }
    pub(super) fn active(&self) -> Option<Profile> {
        self.status?.profile
    }
    pub(super) fn baseline(&self) -> Option<Profiles<Curve>> {
        let caps = self.caps.as_ref()?;
        Some(self.saved.resolve(caps).unwrap_or(caps.defaults))
    }
    pub(super) fn incompatible(&self) -> bool {
        self.compatibility != Compatibility::Ready
    }
    // A fallback is the helper's default revision, never a confirmation
    // of the policy retained on disk for a different capability set.
    fn effective_revision(&self) -> u64 {
        if self.incompatible() {
            0
        } else {
            self.saved.revision
        }
    }
    pub(super) fn save(
        &mut self,
        db: &rusqlite::Connection,
        p: Profile,
        curve: Option<Curve>,
    ) -> Result<u64> {
        ensure!(self.connected() && !self.incompatible());
        self.saved
            .commit(db, p, curve, self.caps.as_ref().context("控制器未连接")?)?;
        // Apply revokes the audition and installs the new curve in a single
        // control step. A separate Cancel could briefly stop a running fan.
        self.audition = None;
        self.cancel = false;
        self.apply = true;
        Ok(self.saved.revision)
    }
    pub(super) fn saved_current(&self, editor: &Editor) -> bool {
        !self.incompatible()
            && editor.saved == Some((editor.profile, self.saved.revision))
            && !editor.dirty(self, editor.profile)
    }
    fn applied(&self) -> bool {
        self.status.is_some_and(|s| {
            s.profile.is_some()
                && s.applied == Some(self.effective_revision())
                && s.accepted == s.applied
        })
    }
    pub(super) fn saving(&self) -> bool {
        self.apply
            || self
                .waiting
                .is_some_and(|r| matches!(r.action, Action::Apply { .. }))
    }
    pub(super) fn listen(&mut self, profile: Profile, curve: Curve, step: Option<u8>) {
        if let Some(now) = now_ms() {
            self.listen_at(profile, curve, step, now);
        }
    }
    pub(super) fn can_preview(&self) -> bool {
        self.connected()
            && !self.saving()
            && self.status.is_some_and(|s| {
                s.accepted == Some(self.effective_revision())
                    && !matches!(
                        s.reason,
                        Reason::Sleep | Reason::Sensor | Reason::Fault | Reason::Power
                    )
            })
    }
    fn listen_at(&mut self, profile: Profile, curve: Curve, step: Option<u8>, at_ms: u64) {
        if !self.can_preview() {
            return;
        }
        let step = step
            .or_else(|| self.audition.as_ref().map(|a| a.step))
            .unwrap_or(0);
        self.audition = Some(Audition {
            profile,
            curve,
            step,
            at_ms,
            pending: true,
            renew: 0,
        });
    }
    pub(super) fn finish_edit(&mut self, profile: Profile, curve: Curve) {
        // Curve and deferred sliders send End immediately before Field.
        // Reuse that request; a plain toggle/choice still starts an audition.
        if !self
            .audition
            .as_ref()
            .is_some_and(|a| a.profile == profile && a.curve == curve)
        {
            self.listen(profile, curve, None);
        }
    }
    fn revoke(&mut self) -> bool {
        if self.audition.take().is_none() {
            return false;
        }
        self.cancel = self.connected() && !self.waiting.is_some_and(|r| r.action == Action::Cancel);
        true
    }

    // A single worker slot. Cancellation takes precedence, replacements
    // collapse to the latest human gesture, renewals never move its timestamp.
    fn next(&mut self, now: u64, visible: bool) -> Option<Request> {
        if self.waiting.is_some() {
            return None;
        }
        let rev = self.effective_revision();
        let action = if std::mem::take(&mut self.hello) || self.retry.is_some_and(|due| now >= due)
        {
            self.retry = None;
            Action::Hello
        } else if !self.connected() {
            return None;
        } else if std::mem::take(&mut self.cancel) {
            Action::Cancel
        } else if std::mem::take(&mut self.apply) {
            Action::Apply {
                rev,
                profiles: self.baseline()?,
            }
        } else if let Some(a) = self
            .audition
            .as_mut()
            .filter(|a| a.pending || now >= a.renew)
        {
            let epoch = self.status?.epoch;
            // Distinct UI actions can share a clock tick. Keep the actual
            // input time for expiry, wait for the next representable wire
            // timestamp, and never send a future or duplicate timestamp.
            let at_ms = self.last_preview.map_or(a.at_ms, |t| a.at_ms.max(t + 1));
            if a.pending && at_ms > now {
                return None;
            }
            a.renew = now + 700;
            if std::mem::take(&mut a.pending) {
                self.last_preview = Some(at_ms);
                Action::Preview {
                    epoch,
                    rev,
                    profile: a.profile,
                    curve: a.curve,
                    step: a.step,
                    at_ms,
                }
            } else {
                Action::Renew { epoch }
            }
        } else if now >= self.poll && (visible || !self.applied()) {
            Action::Status
        } else {
            return None;
        };
        self.ticket += 1;
        let request = Request {
            ticket: self.ticket,
            lease: self.lease,
            action,
        };
        self.waiting = Some(request);
        Some(request)
    }

    fn disconnect(&mut self, retry: bool) {
        if self.connected() && now_ms().is_some_and(|n| n >= self.established + 30_000) {
            self.attempts = 0;
        }
        self.lease = 0;
        self.failure = None;
        self.status = None;
        self.audition = None;
        self.last_preview = None;
        self.waiting = None;
        self.apply = false;
        self.cancel = false;
        self.retry = if retry && self.attempts < 4 {
            let delay = 1000 << self.attempts;
            self.attempts += 1;
            now_ms().map(|n| n + delay)
        } else {
            None
        };
    }

    fn receive(&mut self, reply: Reply) -> bool {
        let Some(request) = self.waiting.take_if(|r| r.ticket == reply.ticket) else {
            return false;
        };
        let mut state = match reply.state {
            Ok(state) => state,
            Err(reason) => {
                self.disconnect(reason == Failure::Unavailable);
                self.failure = Some(reason);
                return true;
            }
        };
        if let Some(caps) = state.caps.take() {
            if self.pocket != caps.fixed.is_some() {
                self.disconnect(false);
                self.failure = Some(Failure::Incompatible);
                return true;
            }
            self.failure = None;
            self.lease = state.lease;
            self.established = now_ms().unwrap_or_default();
            if self.compatibility != Compatibility::Unreadable {
                self.compatibility = if self.saved.resolve(&caps).is_some() {
                    Compatibility::Ready
                } else {
                    Compatibility::Rejected
                };
            }
            self.caps = Some(caps);
            self.apply = true;
        } else if state.lease != self.lease
            || !self.apply && state.status.accepted != Some(self.effective_revision())
        {
            self.disconnect(true);
            return true;
        }
        let previous = self.status.replace(state.status);
        // A new gesture may already be queued behind the previous tab's
        // Cancel. Only that ack is expected to change the preview epoch.
        let cancelled = request.action == Action::Cancel;
        let expired = matches!(
            request.action,
            Action::Preview { .. } | Action::Renew { .. }
        ) && state.status.preview.is_none();
        if self.audition.is_some()
            && (!self.can_preview()
                || !self.cancel
                    && (expired
                        || previous.is_some_and(|s| {
                            (!cancelled && s.epoch != state.status.epoch)
                                || s.profile != state.status.profile
                        })))
        {
            self.audition = None;
            self.cancel = state.status.preview.is_some();
        }
        self.poll = now_ms().unwrap_or_default() + 1000;
        true
    }

    pub(super) fn feedback(&self, editor: &Editor, revision: u64, reset: bool) -> PreviewState {
        let mut state = PreviewState {
            revision,
            serial: editor.serial,
            reset,
            ..Default::default()
        };
        let Some(s) = self.status else {
            state.text = if self.saved_current(editor) {
                "控制器已断开 · 已保存，等待应用"
            } else {
                "控制器已断开"
            }
            .into();
            return state;
        };
        state.active = s.profile.map(|p| p as usize);
        let percent = |v: u8| (i32::from(v) * 100 + 127) / 255;
        // Keep both the cursor and readout on the measured side of 95°C.
        let temp = s.temp_mc.map(|mc| mc.div_euclid(1000));
        let real = s.temp_mc.map_or_else(
            || "—".to_owned(),
            |mc| format!("{:.1}°C", f64::from(mc.div_euclid(100)) / 10.),
        );
        let output = s
            .pwm
            .map_or_else(|| "—".to_owned(), |v| format!("{}%", percent(v)));
        let mut labels = vec![format!("滤波 {real} · 实际 {output}")];
        if let Some(a) = self
            .audition
            .as_ref()
            .filter(|a| s.preview == Some(a.profile))
        {
            let x = if a.step == 0 {
                temp
            } else {
                Some(15 + 5 * i32::from(a.step))
            };
            state.marker = x.zip(s.target.map(percent));
            labels.push(format!("试听 · {}", profile_label(a.profile)));
            if let Some(target) = s.target {
                labels.push(format!("目标 {}%", percent(target)));
            }
        } else {
            state.marker = temp.zip(s.pwm.map(percent));
        }
        match s.reason {
            Reason::Demand => labels.push("当前散热需要".into()),
            Reason::Minimum => labels.push("运行下限".into()),
            Reason::Boost => labels.push("起转增压".into()),
            Reason::Hot => labels.push("高温保护".into()),
            Reason::Charging => labels.push("充电保护".into()),
            Reason::Sleep => labels.push("休眠".into()),
            Reason::Sensor => labels.push("温度异常".into()),
            Reason::Power => labels.push("供电状态异常".into()),
            Reason::Fault => labels.push("系统保护".into()),
            _ => {}
        }
        if s.profile.is_none() {
            labels.push("档位待确认".into());
        }
        if self.saved_current(editor) {
            labels.push(if self.saving() {
                "正在保存".into()
            } else if s.accepted != Some(self.saved.revision) || s.profile.is_none() {
                "已保存，等待应用".into()
            } else if self
                .saved
                .curve(editor.profile)
                .is_some_and(|v| v != editor.drafts[editor.profile])
            {
                "已保存，部分设置需更新电源与散热服务".into()
            } else if s.profile != Some(editor.profile) {
                format!("已保存，切到{}时生效", profile_label(editor.profile))
            } else if self.applied() {
                "已保存并应用".into()
            } else {
                "已保存，等待应用".into()
            });
        }
        state.text = labels.join(" · ");
        state
    }
}

impl Core {
    pub(crate) fn start_fan(&mut self, pocket: bool) {
        let fan = &mut self.control.fan;
        fan.enabled = true;
        fan.pocket = pocket;
        match Saved::read(&self.db, pocket) {
            Ok(saved) => fan.saved = saved,
            Err(_) => fan.compatibility = Compatibility::Unreadable,
        }
        self.retry_fan();
    }
    pub(in crate::pages) fn retry_fan(&mut self) {
        let fan = &mut self.control.fan;
        if fan.enabled && fan.waiting.is_none() {
            // Refresh once on entering Power before choosing the editing tab.
            fan.hello = !fan.connected();
            if fan.hello {
                fan.attempts = 0;
            }
            self.dispatch_fan(true);
        }
    }
    pub(crate) fn cancel_fan_preview(&mut self) {
        if self.control.fan.revoke() {
            self.dispatch_fan(false);
        }
    }

    pub(super) fn begin_fan_read(&mut self) {
        if let Some(editor) = self.pages.fan.as_mut() {
            editor.opening = Some(self.control.fan.ticket);
        }
    }

    pub(crate) fn fan_tick(&mut self) {
        if !self.control.fan.enabled {
            return;
        }
        let visible = self.fan_visible();
        let Some(now) = now_ms() else {
            return;
        };
        let fan = &mut self.control.fan;
        if fan.audition.as_ref().is_some_and(|a| {
            !visible || now.saturating_sub(a.at_ms) >= if a.pending { 1000 } else { 30_000 }
        }) {
            fan.revoke();
            self.reset_fan_grant();
        }
        if visible && self.pages.fan.as_ref().is_some_and(|e| e.opening.is_some()) {
            self.control.fan.poll = 0;
        }
        self.dispatch_fan(visible);
    }

    fn dispatch_fan(&mut self, poll: bool) {
        let Some(now) = now_ms() else {
            return;
        };
        if let Some(request) = self.control.fan.next(now, poll) {
            if self
                .services
                .power
                .send(perf::Command::Fan(request))
                .is_err()
            {
                self.control.fan.waiting = None;
                self.control.fan.disconnect(false);
            }
        }
    }

    pub(crate) fn fan_closed(&mut self, lease: u64) -> Result<()> {
        let fan = &mut self.control.fan;
        if lease == 0 || lease != fan.lease {
            return Ok(());
        }
        fan.disconnect(true);
        if let Some(editor) = self.pages.fan.as_mut() {
            editor.dialog = None;
            editor.opening = None;
        }
        self.render_fan_transition()?;
        self.send_fan_feedback(true);
        Ok(())
    }

    fn render_fan_transition(&mut self) -> Result<()> {
        if matches!(
            self.pages.view_ref(UPDATES),
            Some(View::Updates(
                updater::Screen::Components | updater::Screen::Hub
            ))
        ) {
            self.render_page(UPDATES)?;
        }
        if self.pages.settings_back.is_none()
            && self.pages.permits.contains_key(&SETTINGS)
            && matches!(
                self.pages.view_ref(SETTINGS),
                Some(View::System(SettingsCategory::Power) | View::FanCurve)
            )
        {
            self.render_page(SETTINGS)?;
        }
        Ok(())
    }
    pub(crate) fn fan_reply(&mut self, reply: Reply) -> Result<()> {
        let fan = &mut self.control.fan;
        let ticket = reply.ticket;
        let active = fan.audition.is_some();
        let was_available = fan.can_preview();
        let previous = reply
            .state
            .as_ref()
            .ok()
            .filter(|s| s.caps.is_some())
            .and_then(|_| fan.baseline());
        let old = (
            fan.connected(),
            fan.saving(),
            fan.waiting.is_some_and(|r| r.action == Action::Hello),
        );
        if !fan.receive(reply) {
            return Ok(());
        }
        let reset = active && fan.audition.is_none() || was_available != fan.can_preview();
        let opened = self.pages.fan.as_mut().is_some_and(|editor| {
            if editor
                .opening
                .is_some_and(|t| !fan.connected() || ticket > t && !fan.saving())
            {
                editor.profile = fan.active().unwrap_or(Profile::Balanced);
                editor.opening = None;
                true
            } else {
                false
            }
        });
        let transition = opened || old.0 != fan.connected() || old.1 != fan.saving() || old.2;
        if transition {
            if let Some(editor) = self.pages.fan.as_mut() {
                editor.dialog = None;
                if fan.incompatible() {
                    editor.saved = None;
                }
                // A renewed lease can advertise different defaults and bounds.
                // Keep compatible edits, never issue an unusable curve permit.
                if let (Some(before), Some(after), Some(caps)) =
                    (previous, fan.baseline(), fan.caps.as_ref())
                {
                    if editor.rebase(before, after, caps) {
                        self.inform("控制器能力已变化，已重置不兼容的草稿");
                    }
                }
            }
            self.render_fan_transition()?;
        } else if reset {
            self.reset_fan_grant();
            self.fan_tick();
            return Ok(());
        }
        if !self
            .control
            .fan
            .audition
            .as_ref()
            .is_some_and(|a| a.pending)
        {
            self.send_fan_feedback(reset || !self.control.fan.connected());
        }
        self.fan_tick();
        Ok(())
    }
}
