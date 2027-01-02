//! Shared local view for a Session-owned, revocable HTTP sharing scope.
use crate::{Action, Context, Palette};
use qrcodegen::{QrCode, QrCodeEcc};
use slint::{ComponentHandle, Image, Rgb8Pixel, SharedPixelBuffer};
use std::time::Duration;
use wdeck_protocol::*;

const TRANSFERS_PER_PAGE: usize = 8;

#[derive(Clone, Copy)]
enum Scope {
    Files(u64),
    Gallery,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Shielding,
    Opening,
    Active,
}

struct Open {
    id: u64,
    scope: Scope,
    phase: Phase,
}

impl Open {
    fn shield(&mut self, token: u64) -> Option<u64> {
        if self.id != token || self.phase != Phase::Shielding {
            return None;
        }
        let Scope::Files(browser) = self.scope else {
            return None;
        };
        self.phase = Phase::Opening;
        Some(browser)
    }
}

#[derive(Default)]
pub struct Share {
    open: Option<Open>,
    view: ShareView,
    expanded: bool,
    offset: usize,
    hotspot: bool,
    cached: Option<(String, u32)>,
    dirty: bool,
    focus: String,
    choices: Vec<(String, String, bool)>,
    choices_offset: usize,
    pending_choices: std::collections::BTreeMap<String, bool>,
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024. * 1024.))
    } else {
        format!("{:.1} GiB", bytes as f64 / (1024. * 1024. * 1024.))
    }
}

fn status(state: &str) -> &'static str {
    match state {
        "listing" => "核对清单",
        "ready" => "等待或传输中",
        "publishing" => "正在发布",
        "done" => "已完成",
        "cancelled" => "已取消",
        "failed" => "失败",
        _ => "等待设备更新",
    }
}

pub(crate) fn qr(text: &str, pixels: u32) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    if text.is_empty() || text.len() > 2048 {
        return None;
    }
    let code = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let modules = code.size() as u32 + 8;
    if pixels < modules {
        return None;
    }
    let scale = pixels / modules;
    let side = modules.checked_mul(scale)?;
    let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(side, side);
    for (index, pixel) in buffer.make_mut_slice().iter_mut().enumerate() {
        let x = index as u32 % side / scale;
        let y = index as u32 / side / scale;
        let black = x >= 4
            && y >= 4
            && x < modules - 4
            && y < modules - 4
            && code.get_module(x as i32 - 4, y as i32 - 4);
        *pixel = if black {
            Rgb8Pixel::new(0, 0, 0)
        } else {
            Rgb8Pixel::new(255, 255, 255)
        };
    }
    Some(buffer)
}

impl Share {
    pub fn active(&self) -> bool {
        self.open.is_some()
    }

    pub fn files(&mut self, c: &mut Context, browser: u64) {
        self.close(c);
        let id = c.begin_private_surface();
        self.open = Some(Open {
            id,
            scope: Scope::Files(browser),
            phase: Phase::Shielding,
        });
        self.view = ShareView {
            id,
            note: "正在保护当前页面…".into(),
            ..Default::default()
        };
        self.dirty = true;
        slint::Timer::single_shot(Duration::from_secs(4), move || {
            crate::RT.with(|slot| {
                let mut runtime = slot.borrow_mut();
                let Some(runtime) = runtime.as_mut() else {
                    return;
                };
                runtime.app.handle(
                    &mut runtime.c,
                    Action::Custom(format!("ShareOpenTimeout:{id}")),
                );
                runtime.render();
            });
        });
    }

    pub fn gallery(
        &mut self,
        c: &mut Context,
        revision: u64,
        snapshot: u64,
        selection: GallerySelection,
    ) {
        self.close(c);
        c.clear();
        let id = c.next_surface_token();
        self.open = Some(Open {
            id,
            scope: Scope::Gallery,
            phase: Phase::Active,
        });
        self.view = ShareView {
            id,
            note: "正在准备选中的文件…".into(),
            ..Default::default()
        };
        self.dirty = true;
        c.send(Command::Share(ShareCommand::Gallery {
            id,
            revision,
            snapshot,
            selection,
        }));
    }

    pub fn close(&mut self, c: &mut Context) {
        self.finish(c, true);
    }

    fn finish(&mut self, c: &mut Context, notify: bool) {
        let Some(open) = self.open.take() else {
            return;
        };
        // Remove sensitive pixels and text before revoking the scope and its preview shield.
        self.view = ShareView::default();
        self.cached = None;
        self.expanded = false;
        self.hotspot = false;
        self.offset = 0;
        self.dirty = false;
        c.w.set_share_code(Image::default());
        c.w.set_share_label("".into());
        c.w.set_share_open(false);
        c.w.set_dialog_data(Default::default());
        c.w.set_dropdown_data(Default::default());
        self.focus.clear();
        self.choices.clear();
        self.pending_choices.clear();
        self.choices_offset = 0;
        c.clear();
        if notify {
            c.send(Command::Share(ShareCommand::Close { id: open.id }));
        }
        if matches!(open.scope, Scope::Files(_)) {
            c.end_private_surface(open.id);
        }
    }

    pub fn handle(&mut self, c: &mut Context, event: &Action) -> bool {
        let Some(open) = &mut self.open else {
            return false;
        };
        let id = open.id;
        match event {
            Action::Receive(Event::Activation { active: false, .. }) => {
                if open.phase != Phase::Active {
                    self.close(c);
                }
                false
            }
            Action::Receive(Event::PreviewShielded(token)) if *token == id && c.active => {
                if let Some(browser) = open.shield(*token) {
                    self.view.note = "正在打开远程文件管理…".into();
                    c.send(Command::Share(ShareCommand::Files { id, browser }));
                    self.dirty = true;
                }
                true
            }
            Action::Receive(Event::Share(view)) => {
                if view.id == id && open.phase != Phase::Shielding {
                    if view.closed {
                        self.finish(c, false);
                    } else {
                        open.phase = Phase::Active;
                        if view.hotspot != self.view.hotspot {
                            self.hotspot =
                                view.hotspot.as_ref().is_some_and(|text| !text.is_empty());
                        }
                        self.view = view.clone();
                        self.dirty = true;
                    }
                }
                true
            }
            Action::Receive(Event::ShareChoices {
                id: incoming,
                choices,
            }) => {
                if *incoming == id
                    && open.phase == Phase::Active
                    && matches!(open.scope, Scope::Files(_))
                {
                    self.pending_choices.retain(|key, desired| {
                        choices
                            .iter()
                            .any(|(current, _, selected)| current == key && selected != desired)
                    });
                    self.choices = choices.clone();
                    self.choices_offset = self.choices_offset.min(
                        self.choices.len().saturating_sub(1) / TRANSFERS_PER_PAGE
                            * TRANSFERS_PER_PAGE,
                    );
                    self.dirty = true;
                }
                true
            }
            Action::Custom(key) if key == &format!("ShareOpenTimeout:{id}") => {
                if open.phase != Phase::Active {
                    let message = if open.phase == Phase::Shielding {
                        "未能保护页面，请重新打开远程文件管理"
                    } else {
                        "未能打开远程文件管理，请重试"
                    };
                    self.close(c);
                    c.message(message);
                }
                true
            }
            Action::Dismiss | Action::Nav(Nav::B) => {
                self.close(c);
                true
            }
            Action::Change(key, value) if key.starts_with("share-") => {
                self.focus.clone_from(key);
                match key.as_str() {
                    "share-close" => self.close(c),
                    "share-inbox" => {
                        if let Scope::Files(browser) = open.scope {
                            self.close(c);
                            c.send(Command::Share(ShareCommand::Inbox { browser }));
                        }
                    }
                    "share-network" => {
                        if open.phase == Phase::Active
                            && self.view.networks.iter().any(|(key, _)| key == value)
                        {
                            self.view.address.clear();
                            self.view.hotspot = None;
                            self.cached = None;
                            c.w.set_share_code(Image::default());
                            self.view.note = "正在切换网络…".into();
                            self.hotspot = false;
                            c.send(Command::Share(ShareCommand::Network {
                                id,
                                key: value.clone(),
                            }));
                        }
                    }
                    "share-choices-next" => self.choices_offset += TRANSFERS_PER_PAGE,
                    "share-choices-previous" => {
                        self.choices_offset = self.choices_offset.saturating_sub(TRANSFERS_PER_PAGE)
                    }
                    key if key.starts_with("share-allow-") => {
                        if open.phase == Phase::Active && matches!(open.scope, Scope::Files(_)) {
                            if let Some((key, _, selected)) = self
                                .choices
                                .iter()
                                .find(|(choice, _, _)| format!("share-allow-{choice}") == key)
                            {
                                if matches!(value.as_str(), "true" | "false")
                                    && (value == "true") != *selected
                                    && !self.pending_choices.contains_key(key)
                                {
                                    self.pending_choices.insert(key.clone(), value == "true");
                                    c.send(Command::Share(ShareCommand::Toggle {
                                        id,
                                        key: key.clone(),
                                    }));
                                }
                            }
                        }
                    }
                    "share-details" => self.expanded = !self.expanded,
                    "share-code" => self.hotspot = !self.hotspot,
                    "share-next" => self.offset += TRANSFERS_PER_PAGE,
                    "share-previous" => {
                        self.offset = self.offset.saturating_sub(TRANSFERS_PER_PAGE)
                    }
                    key if key.starts_with("share-cancel-") => {
                        if let Some(transfer) = self.view.transfers.iter().find(|item| {
                            item.cancellable && format!("share-cancel-{}", item.group) == key
                        }) {
                            c.send(Command::Share(ShareCommand::Cancel {
                                id,
                                group: transfer.group.clone(),
                            }));
                        }
                    }
                    _ => {}
                }
                self.dirty = self.active();
                true
            }
            // Sidebars, notifications and switcher previews are not scope closures.
            Action::Receive(_) | Action::Render | Action::Resize | Action::WindowBlur => false,
            _ => true,
        }
    }

    fn page(&self) -> Page {
        let files = self
            .open
            .as_ref()
            .is_some_and(|open| matches!(open.scope, Scope::Files(_)));
        let mut page = Page::new(
            "share",
            if files {
                "远程文件管理"
            } else {
                "扫码下载"
            },
        )
        .style(Style::Confirm)
        .note(if self.view.note.is_empty() {
            "手机或电脑扫码打开，返回后停止共享"
        } else {
            &self.view.note
        });
        if !self.view.networks.is_empty() {
            let index = self
                .view
                .networks
                .iter()
                .position(|(key, _)| key == &self.view.selected)
                .unwrap_or(0);
            page.push(
                Field::new("share-network", "连接网络").choice_with_values(
                    self.view
                        .networks
                        .iter()
                        .map(|(key, label)| (key, label.as_str())),
                    index,
                ),
            );
        }
        if !self.view.address.is_empty() {
            page.push(
                Field::new("share-address", "访问地址")
                    .note(&self.view.address)
                    .readonly(),
            );
        }
        if self
            .view
            .hotspot
            .as_ref()
            .is_some_and(|text| !text.is_empty())
        {
            page.push(
                Field::new(
                    "share-code",
                    if self.hotspot {
                        "显示访问二维码"
                    } else {
                        "显示热点连接二维码"
                    },
                )
                .action(),
            );
        }
        if let Some(free) = self.view.free {
            page.push(
                Field::new("share-free", "目标卷可用空间")
                    .value(size(free))
                    .readonly(),
            );
        }
        let received = self
            .view
            .transfers
            .iter()
            .fold(0u64, |sum, item| sum.saturating_add(item.received));
        let total = self
            .view
            .transfers
            .iter()
            .fold(0u64, |sum, item| sum.saturating_add(item.bytes));
        page.push(
            Field::new(
                "share-details",
                if self.expanded {
                    "收起传输"
                } else {
                    "查看传输"
                },
            )
            .value(format!(
                "{} / {} · {} 组",
                size(received),
                size(total),
                self.view.transfers.len()
            ))
            .action(),
        );
        if self.expanded {
            for transfer in self
                .view
                .transfers
                .iter()
                .skip(self.offset)
                .take(TRANSFERS_PER_PAGE)
            {
                page.push(
                    Field::new(format!("share-transfer-{}", transfer.group), &transfer.name)
                        .note(format!(
                            "{} · {} / {}",
                            status(&transfer.status),
                            size(transfer.received),
                            size(transfer.bytes)
                        ))
                        .readonly(),
                );
                if transfer.cancellable {
                    page.push(
                        Field::new(format!("share-cancel-{}", transfer.group), "取消此传输")
                            .action(),
                    );
                }
            }
            if self.offset > 0 {
                page.push(Field::new("share-previous", "上一页传输").action());
            }
            if self.offset + TRANSFERS_PER_PAGE < self.view.transfers.len() {
                page.push(Field::new("share-next", "下一页传输").action());
            }
        }
        if files && !self.choices.is_empty() {
            page.push(
                Field::new("share-permissions", "本轮开放的混合存档内容")
                    .note("只开放你选中的内容；同一轮连接的设备共用此选择")
                    .readonly(),
            );
            for (key, label, selected) in self
                .choices
                .iter()
                .skip(self.choices_offset)
                .take(TRANSFERS_PER_PAGE)
            {
                page.push(
                    Field::new(format!("share-allow-{key}"), label)
                        .toggle(*selected)
                        .off(self.pending_choices.contains_key(key)),
                );
            }
            if self.choices_offset > 0 {
                page.push(Field::new("share-choices-previous", "上一页开放内容").action());
            }
            if self.choices_offset + TRANSFERS_PER_PAGE < self.choices.len() {
                page.push(Field::new("share-choices-next", "下一页开放内容").action());
            }
        }
        if files {
            page.push(Field::new("share-inbox", "关闭并打开导入区").jump());
        }
        page.push(Field::new("share-close", "返回并停止共享").cancel());
        page.cursor.clone_from(&self.focus);
        page
    }

    pub fn render(&mut self, c: &mut Context) {
        if !self.active() {
            return;
        }
        self.offset = self.offset.min(
            self.view.transfers.len().saturating_sub(1) / TRANSFERS_PER_PAGE * TRANSFERS_PER_PAGE,
        );
        if (self.dirty || c.local.is_none())
            && c.local.as_ref().is_none_or(|panel| panel.choice.is_none())
        {
            let page = self.page();
            if let Some(panel) = c.local.as_mut().filter(|panel| panel.page.id == "share") {
                panel.replace(page);
            } else {
                c.show(page);
            }
            self.dirty = false;
        }
        let factor = c.w.window().scale_factor().max(1.);
        let unit = c.w.global::<Palette>().get_u();
        let pixels = (210. * unit * factor).clamp(64., 1024.) as u32;
        let text = if self.hotspot {
            self.view.hotspot.as_deref().unwrap_or_default()
        } else {
            &self.view.address
        };
        if self
            .cached
            .as_ref()
            .is_none_or(|(old, size)| old != text || *size != pixels)
        {
            let image = qr(text, pixels).map(Image::from_rgb8).unwrap_or_default();
            c.w.set_share_code(image);
            self.cached = Some((text.into(), pixels));
        }
        c.w.set_share_scale(factor);
        c.w.set_share_label(
            if self.hotspot {
                "先扫码连接热点"
            } else {
                "扫码打开"
            }
            .into(),
        );
        c.w.set_share_open(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_current_files_shield_can_open_once() {
        let mut open = Open {
            id: 42,
            scope: Scope::Files(7),
            phase: Phase::Shielding,
        };
        assert_eq!(open.shield(41), None);
        assert!(open.phase == Phase::Shielding);
        assert_eq!(open.shield(42), Some(7));
        assert!(open.phase == Phase::Opening);
        assert_eq!(open.shield(42), None);
        let mut next = Open {
            id: 43,
            scope: Scope::Files(8),
            phase: Phase::Shielding,
        };
        assert_eq!(next.shield(42), None);
        assert_eq!(next.shield(43), Some(8));
        let mut gallery = Open {
            id: 44,
            scope: Scope::Gallery,
            phase: Phase::Active,
        };
        assert_eq!(gallery.shield(44), None);
    }

    #[test]
    fn mixed_permissions_are_bounded_read_back_and_owned_by_current_scope() {
        let mut share = Share {
            open: Some(Open {
                id: 42,
                scope: Scope::Files(7),
                phase: Phase::Active,
            }),
            choices: (0..19)
                .map(|i| (format!("id-{i}"), format!("位置 {i}"), false))
                .collect(),
            ..Default::default()
        };
        share.pending_choices.insert("id-0".into(), true);
        let page = share.page();
        assert_eq!(
            page.fields
                .iter()
                .filter(|f| f.key.starts_with("share-allow-"))
                .count(),
            TRANSFERS_PER_PAGE
        );
        assert!(page.field("share-allow-id-0").unwrap().disabled);
        assert!(page.field("share-allow-id-1").is_some_and(|f| !f.disabled));
        assert!(page.field("share-choices-next").is_some());
        assert_eq!(page.field("share-inbox").unwrap().control, Control::Jump);
        share.choices_offset = 16;
        assert_eq!(
            share
                .page()
                .fields
                .iter()
                .filter(|f| f.key.starts_with("share-allow-"))
                .count(),
            3
        );
        share.open = Some(Open {
            id: 43,
            scope: Scope::Gallery,
            phase: Phase::Active,
        });
        assert!(!share
            .page()
            .fields
            .iter()
            .any(|f| f.key.starts_with("share-allow-")));
    }

    #[test]
    fn qr_has_four_white_modules_and_integer_pixel_blocks() {
        let buffer = qr("http://192.0.2.1:8181/example/", 240).unwrap();
        let code =
            QrCode::encode_text("http://192.0.2.1:8181/example/", QrCodeEcc::Medium).unwrap();
        let modules = code.size() as u32 + 8;
        assert_eq!(buffer.width() % modules, 0);
        let scale = buffer.width() / modules;
        for y in 0..buffer.height() {
            for x in 0..buffer.width() {
                let pixel = buffer.as_slice()[(y * buffer.width() + x) as usize];
                assert!(pixel == Rgb8Pixel::new(0, 0, 0) || pixel == Rgb8Pixel::new(255, 255, 255));
                if x < 4 * scale
                    || y < 4 * scale
                    || x >= buffer.width() - 4 * scale
                    || y >= buffer.height() - 4 * scale
                {
                    assert_eq!(pixel, Rgb8Pixel::new(255, 255, 255));
                }
            }
        }
    }
    #[test]
    fn oversized_or_empty_codes_are_not_rendered() {
        assert!(qr("", 240).is_none());
        assert!(qr(&"x".repeat(2049), 240).is_none());
    }
    #[test]
    fn transfer_status_is_localized_without_treating_unknown_as_complete() {
        assert_eq!(status("publishing"), "正在发布");
        assert_eq!(status("done"), "已完成");
        assert_eq!(status("unexpected"), "等待设备更新");
    }
}
