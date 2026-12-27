//! Update center. Rows carry view-scoped requests, never executable paths.
use super::*;
use crate::updater::{Proposal, Request, Schedule, Screen};
use wdeck_device::armada::Action;
use wdeck_launcher::steam_update::Phase;

fn channel(value: &str) -> &str {
    match value {
        "beta" => "Beta",
        "stable" => "Stable",
        "preview" => "Preview",
        _ => value,
    }
}
fn amount(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GiB", bytes as f64 / 1073741824.)
    } else {
        format!("{} MiB", bytes.div_ceil(1 << 20))
    }
}
fn when(time: Option<i64>) -> String {
    let Some(at) = time else {
        return "未检查".into();
    };
    let stamp = at / 1000;
    // SAFETY: localtime_r writes to a separate tm, never a shared buffer.
    unsafe {
        let mut t = std::mem::zeroed();
        if libc::localtime_r(&stamp, &mut t).is_null() {
            return "未检查".into();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday,
            t.tm_hour,
            t.tm_min
        )
    }
}
fn check_button(disabled: bool) -> Field {
    Field::new("online", "检查更新")
        .confirm(Emphasis::Primary)
        .off(disabled)
}
fn row(key: &str, label: &str, value: impl Into<String>) -> Field {
    Field::new(key, label).value(value).readonly()
}
fn confirm(title: &str, note: impl Into<String>, label: &str, danger: bool) -> Page {
    Page::new("updates.confirm", title)
        .style(Style::Confirm)
        .note(note)
        .fields([
            Field::new("cancel", "取消").cancel(),
            Field::new("yes", label).confirm(if danger {
                Emphasis::Danger
            } else {
                Emphasis::Primary
            }),
        ])
}
fn prompt(p: &Proposal) -> Page {
    match &p.action {
        Action::Install(c) => confirm(
            "下载并安装系统更新？",
            format!(
                "{} → {}。请保持接电，完成后可稍后重启。若新版与 wDeck 不兼容，将返回原版 Steam。",
                p.local.current, c.version
            ),
            "下载并安装",
            false,
        ),
        Action::Rollback => confirm(
            "回退 Armada 系统？",
            format!(
                "重启后使用 {}。系统设置可能改变，引导固件可能保留当前版本。",
                p.local.previous.as_deref().unwrap_or("上一版本")
            ),
            "回退",
            true,
        ),
        Action::Channel(c) => confirm(
            "切换系统更新通道？",
            format!("切换至 {} 后将重新检查更新。", channel(c)),
            "切换",
            false,
        ),
    }
}
impl Core {
    fn armada_summary(&self) -> String {
        let u = &self.updater;
        if let Some(s) = u.system_status() {
            return s;
        }
        if let Some(l) = &u.system.local {
            if l.rollback {
                return "待重启回退".into();
            }
            if l.pending.is_some() {
                return "等待重启".into();
            }
        }
        if u.system.checking() {
            return "检查中".into();
        }
        if u.system.local.is_none() && !u.system.error.is_empty() {
            return "无法读取".into();
        }
        if !u.system.error.is_empty() {
            return "检查失败".into();
        }
        if !u.job_error.is_empty() {
            return "操作未完成".into();
        }
        match u.candidate() {
            Some(c) if c.available => "有更新",
            Some(_) => "已是最新版本",
            None if u.system.busy() => "读取中",
            _ => "未检查",
        }
        .into()
    }
    fn steam_summary(&self) -> String {
        let u = &self.updater;
        if let Some(s) = u.steam_status() {
            return s;
        }
        if u.client.checking() {
            return "检查中".into();
        }
        if u.client.local.is_none() && !u.client.error.is_empty() {
            return "无法读取".into();
        }
        if !u.client.error.is_empty() {
            return "检查失败".into();
        }
        match (&u.client.local, u.latest()) {
            (Some(l), Some(v)) if v > l.version => "有更新",
            (Some(l), Some(v)) if v == l.version => "已是最新版本",
            (Some(_), Some(_)) => "版本不同",
            _ if u.client.busy() => "读取中",
            _ => "未检查",
        }
        .into()
    }
    fn hub(&self) -> Page {
        let u = &self.updater;
        let version = self
            .paths
            .bin
            .parent()
            .filter(|p| p.parent().is_some_and(|d| d.ends_with("releases")))
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        let mut page = Page::new("updates", "更新");
        if u.armada_supported() {
            page.push(
                Field::new("armada", "Armada 系统")
                    .section("系统与应用")
                    .value(self.armada_summary())
                    .note(u.system.local.as_ref().map_or_else(
                        || u.system.error.clone(),
                        |l| format!("{} · {}", channel(&l.channel), l.current),
                    )),
            );
        }
        page.push(
            Field::new("client", "Steam 客户端")
                .glyph("steam")
                .value(self.steam_summary())
                .note(u.client.local.as_ref().map_or_else(
                    || u.client.error.clone(),
                    |l| format!("{} · {}", l.channel, l.version),
                )),
        );
        let status = &u.frontend;
        let note = if status.busy() {
            "正在处理 · 查看进度".to_owned()
        } else if let Some(next) = status.status.as_ref().filter(|s| s.selected != version) {
            format!("下次启动 · {}", next.selected)
        } else if let Some(tag) = status.status.as_ref().and_then(|s| s.candidate.as_ref()) {
            format!("可更新至 {tag}")
        } else {
            status.message.clone()
        };
        page.push(
            Field::new("version.wdeck", "wDeck")
                .value(version)
                .note(note),
        );
        self.runtime_fields(&mut page);
        let b = &self.updater.banana;
        page.push(
            Field::new("updates.banana", "Banana Native")
                .value(b.current().map_or("未安装", |v| v.tag.as_str()))
                .note(if b.busy() {
                    &b.progress
                } else if b.damaged {
                    "当前版本异常，请重装或回退"
                } else if !b.available() && !b.message.is_empty() {
                    &b.message
                } else if !b.available() {
                    "仅支持 Linux ARM64 正式会话"
                } else if b.offer(false).is_some() {
                    "可安装最新社区构建"
                } else {
                    "Switch 2 · 社区构建"
                }),
        );
        page.push(Field::new("preferences", "更新设置").section("其他"));
        page.push(Field::new("updates.diagnostics", "本机诊断"));
        let all_checking = if u.armada_supported() {
            (u.system.checking() || u.active()) && u.client.checking()
        } else {
            u.client.checking() && u.frontend.busy()
        };
        page.push(check_button(all_checking));
        page
    }
    fn armada_page(&self) -> Page {
        let u = &self.updater;
        let mut p = Page::new("updates.armada", "Armada 系统").note(self.armada_summary());
        p.error = if !u.job_error.is_empty() {
            u.job_error.clone()
        } else {
            u.system.error.clone()
        };
        if let Some(l) = &u.system.local {
            let pending = l.pending.is_some() || l.rollback;
            let locked =
                !u.writable || !l.helper || u.system_busy() || pending || u.system.key.is_empty();
            p.push(row("current", "当前版本", &l.current));
            let selection = l.channels.iter().position(|v| v == &l.channel);
            p.push(if let Some(idx) = selection.filter(|_| !locked) {
                Field::new("channel", "更新通道").choice(l.channels.iter().map(|v| channel(v)), idx)
            } else {
                row("channel", "更新通道", channel(&l.channel))
            });
            if pending {
                if let Some(v) = l
                    .pending
                    .as_ref()
                    .or(l.previous.as_ref().filter(|_| l.rollback))
                {
                    p.push(row("pending", "重启后版本", v));
                }
                p.push(Field::new("reboot", "立即重启").action().unavailable_if(
                    !u.writable || u.system_busy() || u.unverified_deployment(),
                    "请先核对待重启的系统版本",
                ));
            } else if let Some(c) = u.candidate() {
                p.push(row("latest", "通道版本", &c.version));
                if c.available {
                    if let Some(size) = c.download_bytes {
                        p.push(row(
                            "size",
                            "预计下载",
                            if size == 0 {
                                "已缓存".into()
                            } else {
                                amount(size)
                            },
                        ))
                    }
                    if let Some(free) = c.free_bytes {
                        p.push(row("free", "可用于更新", amount(free)))
                    }
                    p.push(
                        Field::new("install", "下载并安装")
                            .action()
                            .primary()
                            .unavailable_if(
                                locked || !u.system.error.is_empty(),
                                "请先完成检查并确认更新助手可用",
                            )
                            .unavailable_if(c.enough_space == Some(false), "存储空间不足"),
                    );
                }
            }
            p.push(row("checked", "上次成功检查", when(u.last(true))));
            if let Some(old) = &l.previous {
                p.push(row("previous", "上一版本", old).section("恢复"));
                if !pending && l.previous_checksum.is_some() {
                    p.push(
                        Field::new("rollback", "回退到上一版本")
                            .action()
                            .danger()
                            .off(locked),
                    );
                }
            }
            if !l.helper {
                p.push(
                    Field::new("helper", "系统更新助手未安装")
                        .readonly()
                        .note("可检查版本，安装和回退请使用原版系统工具"),
                )
            }
        } else {
            p.push(row(
                "local",
                "当前版本",
                if u.system.busy() {
                    "读取中"
                } else {
                    "未知"
                },
            ))
        }
        p.push(check_button(u.active() || u.system.checking()));
        p
    }
    fn steam_page(&self) -> Page {
        let u = &self.updater;
        let mut p = Page::new("updates.steam", "Steam 客户端").note(self.steam_summary());
        p.error = u.client.error.clone();
        if let Some(l) = &u.client.local {
            p.push(row("current", "当前构建号", l.version.to_string()));
            p.push(row("channel", "更新通道", &l.channel));
            if let Some(v) = u.latest() {
                p.push(row("latest", "通道构建号", v.to_string()));
            }
            p.push(row("checked", "上次成功检查", when(u.last(false))));
        }
        let running = self.tasks.present("steam");
        let (key, label) = if running && u.phase == Some(Phase::Pending) {
            ("steam.restart", "重启 Steam")
        } else if !running
            && u.client
                .local
                .as_ref()
                .is_some_and(|l| u.latest().is_some_and(|v| v > l.version))
        {
            ("steam.update", "启动 Steam 更新")
        } else {
            ("steam.open", "打开 Steam")
        };
        p.push(
            Field::new(key, label)
                .action()
                .glyph("steam")
                .unavailable_if(
                    u.active() || u.frontend.writing() || u.restart.is_some(),
                    "更新任务进行中",
                ),
        );
        p.push(check_button(u.client.checking()));
        p
    }
    fn frontend_page(&self) -> Page {
        let f = &self.updater.frontend;
        let mut page = Page::new("updates.frontend", "wDeck 更新");
        let Some(running) = f.running() else {
            page.push(row(
                "frontend.current",
                "当前版本",
                env!("CARGO_PKG_VERSION"),
            ));
            page.note = "开发和诊断会话不切换安装版本".into();
            return page;
        };
        page.push(row("frontend.current", "正在运行", running));
        let mut switched = false;
        if let Some(status) = &f.status {
            switched = status.selected != running;
            if switched {
                page.push(row("frontend.selected", "下次启动", &status.selected));
            }
            page.push(row("frontend.channel", "发布频道", &status.channel));
            if let Some(offer) = f.offer(false) {
                page.push(
                    Field::new("frontend.install", "准备更新")
                        .value(&offer.target)
                        .note(format!(
                            "{} · 下次启动生效",
                            amount(offer.bytes.unwrap_or_default())
                        ))
                        .off(f.busy()),
                );
            }
            if let Some(offer) = f.offer(true) {
                page.push(
                    Field::new(
                        "frontend.rollback",
                        if switched {
                            "撤回切换"
                        } else {
                            "回退到上一版"
                        },
                    )
                    .value(&offer.target)
                    .off(f.busy()),
                );
            }
        }
        if f.busy() {
            page.revision = f.generation;
            page.push(row("frontend.progress", "更新任务", &f.progress));
            if f.cancellable() {
                page.push(Field::new("frontend.cancel", "取消任务"));
            }
        } else {
            if !f.message.is_empty() {
                page.note = f.message.clone();
            }
            if !switched {
                page.push(check_button(false).note(format!(
                    "上次检查 · {}",
                    when((f.last > 0).then_some(f.last))
                )));
            }
        }
        page
    }
    fn banana_page(&self, target: Option<uuid::Uuid>) -> Page {
        let b = &self.updater.banana;
        let mut page = Page::new("updates.banana", "Banana Native");
        page.push(row(
            "banana.current",
            "当前版本",
            b.current().map_or("未安装", |r| r.tag.as_str()),
        ));
        if !b.available() {
            page.note = if !b.message.is_empty() {
                b.message.clone()
            } else {
                "需要 Linux ARM64 掌机和正式会话。游戏可以先离线入库。".into()
            };
            return page;
        }
        if b.damaged {
            page.push(row(
                "banana.damaged",
                "当前版本异常",
                "请检查更新后重装或回退",
            ));
        }
        page.push(
            row("banana.source", "发布来源", "Eden · endSly 社区构建")
                .note("使用 wDeck 网络代理 · 需要支持 VK_EXT_map_memory_placed 的 Vulkan 驱动"),
        );
        let mut prepare = false;
        if let Some(g) = target.and_then(|id| self.games.iter().find(|g| g.install.id == id)) {
            let state = self.runner_readiness(g);
            let note = match state {
                Some(RunnerReadiness::Unsupported) => "当前构建未提供对应宿主，可检查更新",
                Some(RunnerReadiness::Prepare) => "已找到游戏宿主，尚需准备",
                Some(RunnerReadiness::Ready) => "游戏已准备好",
                Some(RunnerReadiness::Busy) => "请查看下方任务进度",
                _ => "安装后将核对游戏宿主",
            };
            prepare = state == Some(RunnerReadiness::Prepare) && g.available && !g.hidden;
            page.push(row("banana.game", "游戏", &g.install.name).note(note));
        } else if b.current().is_some() {
            page.push(
                row("banana.hosts", "Switch 2 宿主", format!("{} 个", b.hosts()))
                    .note("宿主列表只用于识别可尝试启动的游戏"),
            );
        }
        if let Some(v) = &b.latest {
            page.push(row("banana.latest", "最新版本", &v.tag).note(amount(v.bytes)));
        }
        if b.busy() {
            page.revision = b.generation;
            page.push(row("banana.progress", "当前任务", &b.progress));
            if b.cancellable() {
                page.push(Field::new("banana.cancel", "取消任务"));
            }
        } else {
            page.note = b.message.clone();
            if prepare {
                page.push(Field::new("banana.prepare", "提前准备"));
            }
            if let Some(p) = b.offer(false) {
                let label = if p.repair {
                    "重新安装最新版"
                } else if b.current().is_some() {
                    "更新到最新版"
                } else {
                    "安装最新版"
                };
                page.push(Field::new("banana.install", label).value(amount(p.target.bytes)));
            }
            if let Some(p) = b.offer(true) {
                page.push(Field::new("banana.rollback", "回退上一版").value(p.target.tag));
            }
            page.push(check_button(false).note(format!(
                "上次成功检查 · {}",
                when((b.last > 0).then_some(b.last))
            )));
            page.push(
                Field::new("banana.proxy", "网络代理").note("运行器和准备工具使用 wDeck 代理"),
            );
        }
        page
    }

    pub(super) fn update_page(&self, screen: &Screen) -> Page {
        let u = &self.updater;
        match screen {
            Screen::Armada | Screen::Confirm(_) if !u.armada_supported() => {
                Page::new("updates.system", "系统更新").note("系统更新由当前发行版管理")
            }
            Screen::Hub => self.hub(),
            Screen::Armada => self.armada_page(),
            Screen::Steam => self.steam_page(),
            Screen::Frontend => self.frontend_page(),
            Screen::Banana(game, _) => self.banana_page(*game),
            Screen::BananaInstall(p) if p.rollback => confirm(
                "回退 Banana Native？",
                format!("全局切换至 {}。在用游戏退出后生效，游戏文件和存档保留。", p.target.tag),
                "回退", true,
            ),
            Screen::BananaInstall(p) => confirm(
                "安装 Banana Native 社区构建？",
                format!("{} · {}。从 Eden 下载，全局使用。同源 SHA-256 仅校验完整性，无法独立验证发布者。游戏退出后自动切换，准备工具需另行下载。", p.target.tag, amount(p.target.bytes)),
                "下载并安装", false,
            ),
            Screen::BananaPrepare(p) => confirm(
                if p.play { "准备并启动游戏？" } else { "提前准备游戏？" },
                "准备占用较多内存，请至少留 2 GiB 空间，实际用量因游戏而异。可能经 wDeck 代理从 GitHub、PyPI、微软等另行下载工具，安装包校验不涵盖这些下载。可取消，离开后不会自动启动。",
                if p.play { "准备并启动" } else { "开始准备" }, false,
            ),
            Screen::PrepareFrontend(proposal) => {
                let current = u.frontend.running().unwrap_or_default();
                if proposal.withdraw {
                    confirm(
                        "撤回版本切换？",
                        format!("下次仍启动 {current}，两个版本的文件都会保留。"),
                        "撤回",
                        false,
                    )
                } else if let Some(size) = proposal.bytes {
                    confirm("准备 wDeck 更新？",format!("{current} → {} · 包大小 {}。首次准备需留 {}，下次启动生效，保留当前版。",proposal.target,amount(size),amount(size+320*1024*1024)),"准备更新",false)
                } else {
                    confirm(
                        "回退 wDeck？",
                        format!(
                            "{current} → {}。下次启动生效，游戏库和存档保持不变。",
                            proposal.target
                        ),
                        "回退",
                        true,
                    )
                }
            }
            Screen::Preferences => Page::new("updates.preferences", "更新设置").fields([
                Field::new("frequency", "自动检查更新").choice(
                    ["关闭", "每次启动", "每天一次", "每周一次"],
                    Schedule::ALL
                        .iter()
                        .position(|s| *s == u.schedule())
                        .unwrap_or(2),
                ),
                Field::new("notify", "发现更新时通知").toggle(u.notify()),
                Field::new("proxy", "网络代理"),
            ]),
            Screen::Confirm(c) => prompt(c),
            Screen::OpenSteam(restart) => confirm(
                if *restart {
                    "重启 Steam？"
                } else {
                    "启动 Steam 更新？"
                },
                "Steam 将自行检查、下载并安装客户端更新，过程中可能重启客户端。",
                if *restart {
                    "重启 Steam"
                } else {
                    "启动 Steam"
                },
                false,
            ),
        }
    }
    pub(super) fn update_field(
        &mut self,
        r: Role,
        screen: &Screen,
        key: &str,
        value: &str,
    ) -> Result<()> {
        if r != Role::Home {
            return Ok(());
        }
        if !self.updater.armada_supported()
            && (matches!(screen, Screen::Armada | Screen::Confirm(_))
                || (screen == &Screen::Hub && key == "armada"))
        {
            return if key == "cancel" { self.pop(r) } else { Ok(()) };
        }
        match (screen, key) {
            (_, "cancel") => return self.pop(r),
            (Screen::Hub, "updates.banana") => {
                return self.push(r, View::Updates(Screen::Banana(None, uuid::Uuid::new_v4())));
            }
            (Screen::Banana(..), "banana.proxy") => return self.push(r, View::Proxy),
            (Screen::Banana(..), "online") => self.updater.banana.check(false),
            (Screen::Banana(..), "banana.cancel") => self.updater.banana.cancel(),
            (Screen::Banana(..), "banana.install" | "banana.rollback") => {
                let Some(proposal) = self.updater.banana.offer(key == "banana.rollback") else {
                    return Ok(());
                };
                return self.push(r, View::Updates(Screen::BananaInstall(Box::new(proposal))));
            }
            (Screen::Banana(Some(id), view), "banana.prepare") => {
                let g = self.game(&id.to_string())?;
                return self.confirm_banana(&g, *view, false);
            }
            (Screen::BananaInstall(_) | Screen::BananaPrepare(_), "yes") => {
                if self.updater.frontend.writing()
                    || self.updater.active()
                    || self.control.leaving.is_some()
                    || self.control.idle.sleep_in_progress(Instant::now())
                {
                    self.inform("请先完成系统任务");
                    return Ok(());
                }
                match screen {
                    Screen::BananaInstall(p) => {
                        self.updater.banana.submit(p);
                        self.library();
                    }
                    Screen::BananaPrepare(p) => self.submit_banana(p),
                    _ => unreachable!(),
                }
                return self.pop(r);
            }
            (Screen::Hub, "version.wdeck") => return self.push(r, View::Updates(Screen::Frontend)),
            (Screen::Frontend, "frontend.cancel") => self.updater.frontend.cancel(),
            (Screen::Frontend, "frontend.install" | "frontend.rollback") => {
                let Some(proposal) = self.updater.frontend.offer(key == "frontend.rollback") else {
                    return Ok(());
                };
                return self.push(r, View::Updates(Screen::PrepareFrontend(proposal)));
            }
            (Screen::PrepareFrontend(proposal), "yes") => {
                if !self.frontend_available() {
                    self.inform("请先结束游戏、Steam 和正在进行的任务");
                    return Ok(());
                }
                self.updater.frontend.submit(proposal);
                return self.pop(r);
            }
            (Screen::Hub, "armada") => return self.push(r, View::Updates(Screen::Armada)),
            (Screen::Hub, "client") => return self.push(r, View::Updates(Screen::Steam)),
            (Screen::Hub, "preferences") => {
                return self.push(r, View::Updates(Screen::Preferences))
            }
            (Screen::Hub, "updates.games") => return self.push(r, View::Runtimes(0)),
            (Screen::Hub, "updates.diagnostics") => return self.push(r, View::Diagnostics),
            (Screen::Hub, "updates.check") => self.scan_runtimes(),
            (Screen::Preferences, "proxy") => return self.push(r, View::Proxy),
            (Screen::Preferences, _) => self.updater.option(&self.db, key, value)?,
            (Screen::Frontend, "online") => self.updater.frontend.request(Request::Check),
            (Screen::Hub | Screen::Armada | Screen::Steam, "online") => {
                if screen == &Screen::Hub {
                    self.updater.frontend.request(Request::Check);
                    self.updater.banana.check(false);
                }
                if self.updater.armada_supported() && screen != &Screen::Steam {
                    self.updater.job_error.clear();
                    self.updater.os_probe(Request::Check);
                }
                if screen != &Screen::Armada {
                    self.updater.client_probe(&self.paths.home, Request::Check);
                }
            }
            (Screen::Armada, "reboot") => return self.push(r, View::Confirm("restart".into())),
            (Screen::Armada, "install" | "rollback" | "channel") => {
                let u = &self.updater;
                let Some(l) = &u.system.local else {
                    return Ok(());
                };
                let action = match key {
                    "install" => match u
                        .candidate()
                        .filter(|c| c.available && c.enough_space != Some(false))
                    {
                        Some(c) => Action::Install(c.clone()),
                        None => return Ok(()),
                    },
                    "rollback" => Action::Rollback,
                    _ => match value
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| l.channels.get(i))
                        .filter(|s| *s != &l.channel)
                    {
                        Some(s) => Action::Channel(s.clone()),
                        None => return Ok(()),
                    },
                };
                return self.push(
                    r,
                    View::Updates(Screen::Confirm(Box::new(Proposal {
                        local: l.clone(),
                        action,
                        key: u.system.key.clone(),
                    }))),
                );
            }
            (Screen::Confirm(c), "yes") => {
                if self.busy()
                    || self.control.leaving.is_some()
                    || self.control.idle.sleep_in_progress(Instant::now())
                {
                    self.inform("请先结束游戏、Steam 和其他正在进行的任务");
                    return Ok(());
                }
                self.updater.submit((**c).clone());
                self.cards();
                return self.pop(r);
            }
            (Screen::Steam, "steam.open") => {
                self.updater.watch_steam(&self.paths.home);
                return self.steam();
            }
            (Screen::Steam, "steam.restart" | "steam.update") => {
                return self.push(r, View::Updates(Screen::OpenSteam(key == "steam.restart")))
            }
            (Screen::OpenSteam(restart), "yes") => {
                self.pop(r)?;
                if self.updater.active()
                    || self.updater.frontend.writing()
                    || self.control.leaving.is_some()
                {
                    return Ok(());
                }
                if *restart {
                    if !self.tasks.present("steam") || self.updater.phase != Some(Phase::Pending) {
                        self.inform("客户端状态已变，请重新检查");
                        return Ok(());
                    }
                    self.restart_steam()?;
                } else {
                    self.updater.watch_steam(&self.paths.home);
                    return self.steam();
                }
            }
            _ => return Ok(()),
        }
        self.render_page(r)
    }
}
