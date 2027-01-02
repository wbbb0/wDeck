//! The Settings instance owns one draft per profile. Only the current
//! page permit can edit a draft; a preview grants no persistence rights.
use super::*;
use game::{profile_label, tab_index};
use perf::{
    fan::{Capabilities, Curve, Profiles},
    Profile,
};
use wdeck_protocol::RangeFormat;

mod controller;
pub(crate) use controller::Controller;

pub(crate) struct Receipt {
    revision: u64,
    returning: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Dialog {
    Reset,
    Discard,
}

pub(super) struct Editor {
    profile: Profile,
    drafts: Profiles<Curve>,
    pub(super) serial: u64,
    opening: Option<u64>,
    dialog: Option<Dialog>,
    saved: Option<(Profile, u64)>,
}

// Legacy assistants allow four points as far right as 100°C. Reserve
// space from the right in the lease/draft only, retaining their order.
fn project_points(curve: &mut Curve) {
    if curve.points[3].0 <= 100 && curve.points.windows(2).all(|w| w[0].0 < w[1].0) {
        let mut right = 95;
        for (x, _) in curve.points.iter_mut().rev() {
            *x = (*x).min(right - 1);
            right = *x;
        }
    }
}

impl Editor {
    fn new(fan: &Controller) -> Option<Self> {
        Some(Self {
            profile: fan.active().unwrap_or(Profile::Balanced),
            drafts: fan.baseline()?,
            serial: 0,
            opening: None,
            dialog: None,
            saved: None,
        })
    }

    fn dirty(&self, fan: &Controller, p: Profile) -> bool {
        fan.baseline()
            .is_none_or(|profiles| self.drafts[p] != profiles[p])
    }

    fn rebase(
        &mut self,
        before: Profiles<Curve>,
        after: Profiles<Curve>,
        caps: &Capabilities,
    ) -> bool {
        let mut lost = false;
        for &p in Profile::ALL {
            let draft = &mut self.drafts[p];
            if *draft == before[p] {
                *draft = after[p];
                continue;
            }
            if draft.points == before[p].points {
                draft.points = after[p].points;
            }
            if draft.hot == before[p].hot || !caps.hot {
                lost |= draft.hot != before[p].hot;
                draft.hot = after[p].hot;
            }
            if caps.hot && before[p].hot.is_none() && caps.fixed.is_none() {
                project_points(draft);
                draft.hot = draft.hot.map(|hot| hot.max(draft.points[3].1));
            }
            // A lease can hide stop or boost while the user edits an
            // unrelated field. Do not persist the temporary projection.
            if draft.stop == before[p].stop || !caps.stop {
                lost |= draft.stop != before[p].stop;
                draft.stop = after[p].stop;
            }
            if draft.boost == before[p].boost || !caps.boost {
                lost |= draft.boost != before[p].boost;
                draft.boost = after[p].boost;
            }
            if !caps.allows(p, draft) {
                *draft = after[p];
                lost = true;
            }
        }
        lost
    }

    fn changed(&self, field: &Field, value: &str, caps: &Capabilities) -> Option<Curve> {
        let mut c = self.drafts[self.profile];
        match field.key.as_str() {
            "curve" => {
                let Control::Curve(model) = &field.control else {
                    return None;
                };
                let mut points = model.edited(value)?;
                if caps.hot {
                    let (95, hot) = points.pop()? else {
                        return None;
                    };
                    c.hot = Some(hot as u8);
                }
                if caps.fixed.is_none() {
                    let points: [(i32, i32); 4] = points.try_into().ok()?;
                    c.points = points.map(|(x, y)| (x as u8, y as u8));
                }
            }
            "stop" => {
                c.stop = value.parse().ok()?;
                c.points[0].0 = c.points[0].0.min(caps.limits(self.profile, &c)[0].1);
            }
            "boost" => c.boost.enabled = value.parse().ok()?,
            "strength" => c.boost.strength = value.parse().ok()?,
            "duration" => c.boost.duration_ms = value.parse().ok()?,
            "gap" => c.h = value.parse().ok()?,
            "up" => c.up = value.parse().ok()?,
            "down" => c.down = value.parse().ok()?,
            "preview_input" => {}
            _ => return None,
        }
        caps.allows(self.profile, &c).then_some(c)
    }

    fn page(&self, fan: &Controller, caps: &Capabilities) -> Page {
        let p = self.profile;
        let label = profile_label(p);
        match self.dialog {
            Some(Dialog::Reset) => {
                return Page::new("fan.reset", format!("恢复{label}档的默认设置？"))
                    .note(if caps.fixed.is_some() {
                        "95°C 高温点将恢复为 100%。"
                    } else {
                        "曲线、低温停转、起转增压和响应参数将恢复默认。"
                    })
                    .confirmation(
                        Field::new("cancel", "取消"),
                        Field::new("fan.restore", "恢复默认"),
                        Emphasis::Warning,
                    )
            }
            Some(Dialog::Discard) => {
                let labels = Profile::ALL
                    .iter()
                    .copied()
                    .filter(|&q| self.dirty(fan, q))
                    .map(profile_label)
                    .collect::<Vec<_>>()
                    .join("、");
                return Page::new("fan.leave", "放弃未保存的更改？")
                    .note(format!("尚未保存：{labels}"))
                    .confirmation(
                        Field::new("cancel", "继续编辑"),
                        Field::new("fan.discard", "放弃并退出"),
                        Emphasis::Warning,
                    );
            }
            None => {}
        }
        let c = self.drafts[p];
        let (t, y) = c.points[0];
        let gap_max = if c.stop {
            5.min(caps.max_restart.saturating_sub(t))
        } else {
            5
        };
        let mut labels = vec!["实时".to_string()];
        labels.extend((20..=100).step_by(5).map(|x| format!("{x}°C")));
        let response = ["缓慢", "标准", "快速"];
        let saving = fan.saving();
        let ready = fan.connected() && !saving && !fan.incompatible();
        let mut page = Page::new("fan.curve", "风扇曲线").fields([
            Field::new("curve", "风扇输出").curve(model(c, caps, p)),
            Field::new("preview_input", "模拟温度")
                .range(0, 17, 1, 0)
                .preview_ticks(labels)
                .unavailable_if(
                    !fan.can_preview(),
                    if fan.connected() {
                        "暂时无法试听"
                    } else {
                        "控制器已断开"
                    },
                ),
        ]);
        if caps.fixed.is_none() {
            page.fields.extend([
                Field::new("stop", "低温停转")
                    .toggle(c.stop)
                    .note(if c.stop {
                        format!("低于 {t}°C 停转，{}°C 起转", t + c.h)
                    } else {
                        format!("低温维持 {}%", y.max(caps.minimum()))
                    })
                    .unavailable_if(!caps.stop, "请更新电源与散热服务"),
                Field::new("gap", "滞回区间")
                    .range(0, gap_max.max(1).into(), 1, c.h.into())
                    .range_format(RangeFormat::Celsius)
                    .deferred_band()
                    .unavailable_if(gap_max == 0, "起转温度已达上限")
                    .unavailable_if(!c.stop, "低温停转已关闭"),
                Field::new("boost", "起转增压")
                    .toggle(c.boost.enabled)
                    .unavailable_if(!caps.boost, "请更新电源与散热服务"),
                Field::new("strength", "增压强度")
                    .range(20, 100, 5, c.boost.strength.into())
                    .range_format(RangeFormat::Percent)
                    .deferred()
                    .unavailable_if(!caps.boost, "请更新电源与散热服务")
                    .unavailable_if(!c.boost.enabled, "起转增压已关闭"),
                Field::new("duration", "增压时长")
                    .range(
                        200,
                        3000,
                        100,
                        if caps.boost {
                            c.boost.duration_ms.into()
                        } else {
                            3000
                        },
                    )
                    .range_format(RangeFormat::Seconds)
                    .deferred()
                    .unavailable_if(!caps.boost, "请更新电源与散热服务")
                    .unavailable_if(!c.boost.enabled, "起转增压已关闭"),
                Field::new("up", "升速响应").choice(response, c.up.into()),
                Field::new("down", "降速响应").choice(response, c.down.into()),
            ]);
        }
        page.fields.extend([
            Field::new("fan.reset", "恢复默认")
                .action()
                .footer(Nav::X, Emphasis::Normal)
                .unavailable_if(!ready, "暂时无法恢复"),
            Field::new(
                "fan.save",
                if saving {
                    "正在保存"
                } else {
                    "保存当前"
                },
            )
            .action()
            .footer(Nav::Y, Emphasis::Normal)
            .unavailable_if(!ready || !self.dirty(fan, p), "暂时无法保存"),
            Field::new("back", "返回").cancel(),
        ]);
        let mut page = page.primary_fields(&["curve", "preview_input"]);
        if !fan.connected() {
            page.push(Field::new("fan.retry", "重试连接").action().note(
                if fan.saved_current(self) {
                    "已保存，等待应用"
                } else {
                    "控制器已断开"
                },
            ));
        } else if fan.incompatible() {
            page.note = "配置不兼容，已使用安全默认值".into();
        } else if !caps.hot {
            page.note = "当前服务使用旧版高温保护，更新后可调节 95°C 末点".into();
        }
        let tabs = Profile::ALL
            .iter()
            .map(|&q| {
                format!(
                    "{}{}",
                    profile_label(q),
                    if self.dirty(fan, q) { " *" } else { "" }
                )
            })
            .collect::<Vec<_>>();
        page.tab_bar(
            &tabs.iter().map(String::as_str).collect::<Vec<_>>(),
            p as usize,
        );
        if saving {
            for field in &mut page.fields {
                if field.key != "back" {
                    field.disabled = true;
                }
            }
        }
        page
    }
}

fn model(c: Curve, caps: &Capabilities, p: Profile) -> wdeck_protocol::Curve {
    let mut points = Vec::new();
    let mut limits = Vec::new();
    let mut y_limits = Vec::new();
    if let Some(fixed) = &caps.fixed {
        for &(x, pwm) in &fixed[p] {
            let (x, y) = (i32::from(x), (i32::from(pwm) * 100 + 127) / 255);
            points.push((x, y));
            limits.push((x, x));
            y_limits.push((y, y));
        }
    } else {
        points.extend(c.points.map(|(x, y)| (i32::from(x), i32::from(y))));
        limits.extend(
            caps.limits(p, &c)
                .map(|(a, b)| (i32::from(a), i32::from(b))),
        );
    }
    let lower_bound = if let Some(hot) = c.hot {
        if y_limits.is_empty() {
            y_limits.resize(points.len(), (0, 100));
        }
        points.push((95, i32::from(hot)));
        limits.push((95, 95));
        y_limits.push((80, 100));
        Vec::new()
    } else {
        (caps.guards[p][0].0..=100)
            .map(|x| (i32::from(x), i32::from(caps.floor(p, x))))
            .collect()
    };
    wdeck_protocol::Curve {
        x: CurveAxis {
            min: 20,
            max: 100,
            step: 1,
            unit: "°C".into(),
        },
        y: CurveAxis {
            min: 0,
            max: 100,
            step: 1,
            unit: "%".into(),
        },
        points,
        minimum: caps.minimum().into(),
        limits,
        y_limits,
        gap: caps.gap().into(),
        monotone: true,
        linked: caps.linked,
        baseline: c.stop,
        band: if c.stop { c.h.into() } else { 0 },
        lower_bound,
    }
}

impl Core {
    pub(crate) fn fan_receipt(&self, msg: &Request) -> Option<Receipt> {
        let permit = self.pages.permits.get(&SETTINGS)?;
        if permit.view != View::FanCurve || self.focus.epoch != msg.generation {
            return None;
        }
        let current = permit.wire.revision;
        let returning = match &msg.command {
            Command::Field {
                revision,
                key,
                value,
            } if *revision == current
                && permit.wire.field(key).is_some_and(|field| {
                    field.checked(value)
                        && (matches!(
                            field.control,
                            Control::Curve(_) | Control::Toggle(_) | Control::Choice { .. }
                        ) || field.range_edit.is_some()
                            || matches!(key.as_str(), "back" | "fan.discard"))
                }) =>
            {
                false
            }
            Command::Back => false,
            Command::SettingsReturn { revision, .. }
                if self.pages.settings_back == Some(*revision) && *revision == current =>
            {
                true
            }
            _ => return None,
        };
        Some(Receipt {
            revision: current,
            returning,
        })
    }
    pub(crate) fn finish_fan_receipt(&mut self, receipt: Receipt) {
        if self
            .pages
            .permits
            .get(&SETTINGS)
            .is_some_and(|p| p.view == View::FanCurve && p.wire.revision == receipt.revision)
            && (receipt.returning || self.pages.settings_back.is_none())
        {
            self.pages.settings_back = None;
            self.cancel_fan_preview();
            self.reset_fan_grant();
        }
    }

    pub(crate) fn suspend_fan(&mut self) {
        self.cancel_fan_preview();
        // Keep the draft and the covered client's presentation. The regular
        // Settings restore path will grant a new page on the next activation.
        if self.pages.view_ref(SETTINGS) == Some(&View::FanCurve) {
            self.pages.settings_back = None;
            self.pages.permits.remove(&SETTINGS);
        }
    }

    pub(super) fn open_fan(&mut self) -> Result<()> {
        if !self.control.fan.connected() {
            return Ok(());
        }
        self.pages.fan = Editor::new(&self.control.fan);
        self.begin_fan_read();
        self.push(SETTINGS, View::FanCurve)?;
        self.send_fan_feedback(true);
        self.fan_tick();
        Ok(())
    }

    pub(super) fn fan_page(&self) -> Page {
        if let (Some(editor), Some(caps)) = (&self.pages.fan, &self.control.fan.caps) {
            if editor.opening.is_some() {
                return Page::new("fan.read", "风扇曲线")
                    .note("正在读取风扇状态")
                    .fields([Field::new("back", "返回").cancel()]);
            }
            return editor.page(&self.control.fan, caps);
        }
        Page::new("fan.offline", "控制器已断开").fields([Field::new("back", "返回").cancel()])
    }

    fn fan_visible(&self) -> bool {
        self.pages.settings_current(SETTINGS, &View::FanCurve)
            && self.pages.settings_back.is_none()
            && self.pages.fan.as_ref().is_some_and(|e| e.dialog.is_none())
            && self.focus.confirmed
            && self.accepts_page_reply(SETTINGS, self.focus.epoch)
    }

    pub(super) fn send_fan_feedback(&self, reset: bool) {
        if let (Some(editor), Some(permit)) = (&self.pages.fan, self.pages.permits.get(&SETTINGS)) {
            if permit.view == View::FanCurve && editor.dialog.is_none() && editor.opening.is_none()
            {
                self.emit_page(
                    SETTINGS,
                    Event::Preview(
                        self.control
                            .fan
                            .feedback(editor, permit.wire.revision, reset),
                    ),
                );
            }
        }
    }

    pub(crate) fn fan_preview(
        &mut self,
        revision: u64,
        serial: u64,
        key: &str,
        value: &str,
        phase: PreviewPhase,
    ) {
        if !self.fan_visible() {
            return;
        }
        let Some(permit) = self
            .pages
            .permits
            .get(&SETTINGS)
            .filter(|p| p.wire.revision == revision)
        else {
            return;
        };
        let Some(editor) = self
            .pages
            .fan
            .as_mut()
            .filter(|e| serial > e.serial && serial < u64::MAX)
        else {
            return;
        };
        if phase == PreviewPhase::Cancel && value.is_empty() {
            editor.serial = serial;
            self.cancel_fan_preview();
            self.reset_fan_grant();
            return;
        }
        let Some(field) = permit.wire.field(key).filter(|f| {
            !f.disabled
                && matches!(
                    key,
                    "curve" | "gap" | "strength" | "duration" | "preview_input"
                )
        }) else {
            return;
        };
        if phase == PreviewPhase::Cancel || !field.preview_checked(value) {
            return;
        }
        let fan = &mut self.control.fan;
        let Some(curve) = fan
            .caps
            .as_ref()
            .and_then(|c| editor.changed(field, value, c))
        else {
            return;
        };
        editor.serial = serial;
        let step = if key == "preview_input" {
            value.parse().ok()
        } else {
            None
        };
        fan.listen(editor.profile, curve, step);
        self.fan_tick();
    }

    // Expiry and revocation invalidate the whole old gesture, including a
    // delayed final Field that carries no preview serial.
    fn reset_fan_grant(&mut self) {
        if self.pages.settings_current(SETTINGS, &View::FanCurve)
            && self.pages.settings_back.is_none()
            && self.control.power_exit.is_none()
        {
            self.pages.permits.remove(&SETTINGS);
            self.present(SETTINGS, View::FanCurve, self.fan_page());
            self.send_fan_feedback(true);
        }
    }

    pub(super) fn fan_has_edits(&self) -> bool {
        self.pages
            .fan
            .as_ref()
            .is_some_and(|e| Profile::ALL.iter().any(|&p| e.dirty(&self.control.fan, p)))
    }

    pub(super) fn fan_back(&mut self) -> Result<bool> {
        self.cancel_fan_preview();
        let dirty = self.fan_has_edits();
        let Some(editor) = self.pages.fan.as_mut() else {
            return Ok(false);
        };
        if editor.dialog.take().is_none() {
            if !dirty {
                return Ok(false);
            }
            editor.dialog = Some(Dialog::Discard);
        }
        self.refresh_fan(true)?;
        Ok(true)
    }

    fn refresh_fan(&mut self, reset: bool) -> Result<()> {
        self.pages.permits.remove(&SETTINGS);
        self.render_page(SETTINGS)?;
        self.send_fan_feedback(reset);
        self.fan_tick();
        Ok(())
    }

    pub(super) fn fan_field(&mut self, key: &str, value: &str) -> Result<()> {
        if self.pages.settings_back.is_some() {
            return Ok(());
        }
        if key == "back" || key == "cancel" {
            return self.request_settings_back();
        }
        if !self.focus.confirmed || !self.accepts_page_reply(SETTINGS, self.focus.epoch) {
            return Ok(());
        }
        let Some(editor) = self.pages.fan.as_ref() else {
            return Ok(());
        };
        let p = editor.profile;
        if editor.dialog == Some(Dialog::Discard) && key == "fan.discard" {
            return self.send_settings_back();
        }
        if self.control.fan.saving() {
            return Ok(());
        }
        if let Some(i) = tab_index(p as usize, Profile::ALL.len(), key) {
            self.cancel_fan_preview();
            self.pages.fan.as_mut().unwrap().profile = Profile::ALL[i];
        } else if key == "fan.reset" {
            self.cancel_fan_preview();
            self.pages.fan.as_mut().unwrap().dialog = Some(Dialog::Reset);
        } else if key == "fan.retry" {
            self.retry_fan();
        } else if matches!(key, "fan.save" | "fan.restore") {
            let restore = key == "fan.restore";
            if restore != (editor.dialog == Some(Dialog::Reset)) {
                return Ok(());
            }
            let next = (!restore).then_some(editor.drafts[p]);
            let result = self.control.fan.save(&self.db, p, next);
            let editor = self.pages.fan.as_mut().unwrap();
            editor.dialog = None;
            if let Ok(revision) = result {
                editor.drafts[p] = self.control.fan.baseline().unwrap()[p];
                editor.saved = Some((p, revision));
            } else {
                self.cancel_fan_preview();
                self.inform("未能保存风扇曲线，草稿已保留");
            }
        } else {
            let Some(field) = self.pages.permits[&SETTINGS].wire.field(key) else {
                return Ok(());
            };
            let fan = &mut self.control.fan;
            if let Some(c) = fan
                .caps
                .as_ref()
                .and_then(|caps| editor.changed(field, value, caps))
            {
                let editor = self.pages.fan.as_mut().unwrap();
                editor.drafts[p] = c;
                editor.saved = None;
                fan.finish_edit(p, c);
            } else {
                self.inform("曲线参数已失效");
            }
            return self.refresh_fan(false);
        }
        self.refresh_fan(true)
    }
}
