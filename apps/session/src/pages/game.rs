use super::*;
use crate::db::Record;
use perf::{Filter, Profile, Scaler};

fn select<T: Copy + Eq>(
    key: &str,
    title: &str,
    default: &str,
    items: &[T],
    now: Option<T>,
    label: impl Fn(T) -> String,
) -> Field {
    let index = now
        .and_then(|n| items.iter().position(|&v| v == n))
        .map_or(0, |i| i + 1);
    Field::new(key, title).choice(
        std::iter::once(default.into()).chain(items.iter().copied().map(label)),
        index,
    )
}
pub(super) fn selected<T: Copy>(items: &[T], s: &str) -> Result<Option<T>> {
    let n = s.parse::<usize>()?;
    if n == 0 {
        Ok(None)
    } else {
        Ok(Some(*items.get(n - 1).context("unsupported option")?))
    }
}
const PERCENT: &[u8] = &[50, 60, 67, 75, 80, 90, 100];
const LOCALES: &[(&str, &str)] = &[
    ("跟随系统", ""),
    ("日本語", "ja_JP.UTF-8"),
    ("简体中文", "zh_CN.UTF-8"),
    ("繁體中文", "zh_TW.UTF-8"),
    ("English", "en_US.UTF-8"),
];

impl Core {
    pub(super) fn profile_field(&self, p: Option<Profile>) -> Field {
        select(
            "profile",
            "性能预设",
            "跟随系统",
            &self.control.capabilities.profiles,
            p,
            |v| {
                match v {
                    Profile::Eco => "节能",
                    Profile::Balanced => "均衡",
                    Profile::Performance => "性能",
                }
                .into()
            },
        )
    }
    pub(super) fn fps_field(&self, fps: Option<u32>) -> Field {
        select(
            "fps",
            "帧率上限",
            "不限制",
            &self.control.capabilities.frame_limits,
            fps,
            |x| format!("{x} FPS"),
        )
    }
    pub(super) fn game_page(&self, r: &Record) -> Result<Page> {
        let options = &r.options;
        let game = &r.install;
        let key = r.id();
        let mut p = Page::new(format!("settings.{key}"), "游戏设置").note(&game.name);
        p.push(
            Field::new("layout", "按键布局")
                .value(self.layouts.name(&self.db, Some(&key)).unwrap_or_default())
                .glyph("gamepad"),
        );
        if !self.control.capabilities.profiles.is_empty() {
            p.push(self.profile_field(options.performance.profile));
        }
        if !self.control.capabilities.frame_limits.is_empty() {
            p.push(self.fps_field(options.performance.frame_limit));
        }
        if game.runner == Runner::Steam {
            p.push(Field::new("steam", "在 Steam 中管理").glyph("steam"));
            return Ok(p);
        }
        let n = &self.control.nested;
        if n.render_size {
            p.push(select(
                "size",
                "渲染比例",
                "原生",
                PERCENT,
                options.graphics.render_percent,
                |v| format!("{v}%"),
            ));
        }
        if !n.scalers.is_empty() {
            p.push(select(
                "scaler",
                "缩放模式",
                "默认",
                &n.scalers,
                options.graphics.scaler,
                |v| {
                    match v {
                        Scaler::Auto => "自动",
                        Scaler::Integer => "整数倍",
                        Scaler::Fit => "适应屏幕",
                        Scaler::Fill => "填充屏幕",
                        Scaler::Stretch => "拉伸",
                    }
                    .into()
                },
            ));
        }
        if !n.filters.is_empty() {
            p.push(select(
                "filter",
                "缩放滤镜",
                "默认",
                &n.filters,
                options.graphics.filter,
                |v| {
                    match v {
                        Filter::Linear => "线性",
                        Filter::Nearest => "最近邻",
                        Filter::Fsr => "FSR",
                        Filter::Nis => "NIS",
                        Filter::Pixel => "像素",
                        Filter::Sgsr => "SGSR",
                    }
                    .into()
                },
            ));
        }
        if options.graphics != Default::default() {
            p.push(Field::new("reset", "恢复原生画面").action());
        }
        p.push(
            Field::new("locale", "运行语言").choice(
                LOCALES.iter().map(|x| x.0),
                LOCALES
                    .iter()
                    .position(|x| x.1 == options.locale)
                    .unwrap_or(0),
            ),
        );
        p.push(
            Field::new("args", "启动参数")
                .edit(2048)
                .value(&options.args),
        );
        p.push(
            Field::new("cwd", "工作目录")
                .note("相对游戏目录，留空使用程序所在目录")
                .edit(512)
                .value(&options.working_dir),
        );
        if game.runner == Runner::Java {
            p.push(
                Field::new("java", "Java 路径")
                    .note("留空使用系统 Java")
                    .edit(512)
                    .value(&options.java),
            );
        }
        if game.runner == Runner::Proton {
            let runtime = self.control.fingerprint.as_ref();
            let outdated = options.runtime.as_ref().is_some_and(|f| Some(f) != runtime);
            p.push(
                Field::new(
                    "runtime",
                    if outdated {
                        "确认使用已更新的 Proton"
                    } else {
                        "Proton ARM64"
                    },
                )
                .value(runtime.map_or("未找到", |v| v.proton_build.as_str()))
                .off(runtime.is_none() || runtime == options.runtime.as_ref()),
            );
        }
        p.push(Field::new("saves", "存档与备份").glyph("folder"));
        if self.tasks.present(&key) && self.pages.changed_launch.contains(&key) {
            p.title.push_str(" · 下次启动");
        }
        Ok(p)
    }
    pub(super) fn details(&self, g: &Record) -> Page {
        let i = &g.install;
        let mut p = Page::new(format!("details.{}", i.id), &i.name)
            .style(Style::Detail)
            .note(&i.developer);
        p.art = i.art.cover.clone();
        p.push(
            Field::new("origin", "来源")
                .value(g.game(false).origin())
                .readonly(),
        );
        if let Some(s) = &g.steam {
            p.push(Field::new("appid", "Steam AppID").value(s).readonly());
        }
        p.push(
            Field::new("folder", "游戏目录")
                .note(i.root.to_string_lossy().as_ref())
                .glyph("folder")
                .off(!g.available),
        );
        if !i.entry.as_os_str().is_empty() {
            p.push(
                Field::new("entry", "启动程序")
                    .note(i.entry.to_string_lossy().as_ref())
                    .readonly(),
            );
        }
        if i.runner == Runner::Proton {
            p.push(
                Field::new("prefix", "独立前缀")
                    .note(self.paths.prefixes.join(g.id()).to_string_lossy().as_ref())
                    .glyph("folder"),
            );
        }
        p.push(Field::new("settings", "游戏设置"));
        p
    }
    pub(super) fn remove_page(&self, g: &Record) -> Page {
        let steam = g.steam.is_some();
        Page::new(
            "remove",
            if steam {
                "从游戏库隐藏？"
            } else {
                "从游戏库移除？"
            },
        )
        .note(format!("{} · 保留游戏文件、前缀和存档", g.install.name))
        .style(Style::Confirm)
        .fields([
            Field::new("back", "取消").cancel(),
            Field::new(
                "remove",
                if steam {
                    "隐藏游戏"
                } else {
                    "移除记录"
                },
            )
            .confirm(Emphasis::Danger),
        ])
    }
    pub(super) fn game_field(
        &mut self,
        role: Role,
        id: &str,
        key: &str,
        value: String,
    ) -> Result<()> {
        let mut g = self.game(id)?;
        if self.workflow.relocating(&g.install.id) {
            self.inform("请先完成或取消移动");
            return Ok(());
        }
        let settings = &mut g.options;
        let caps = &self.control.capabilities;
        let nested = &self.control.nested;
        match key {
            "layout" => return self.push(role, View::Layout(Some(id.into()))),
            "saves" => {
                if role == Role::Shell {
                    if self.archives.busy() {
                        self.inform("请等待进行中的存档操作完成");
                        return Ok(());
                    }
                    if let Some(View::Saves(_)) = self.pages.view(Role::Home) {
                        self.pop(Role::Home)?;
                    }
                    self.push(Role::Home, View::Saves(id.into()))?;
                    return self.go("home");
                }
                return self.push(role, View::Saves(id.into()));
            }
            "folder" => return self.open(role, Route::Files(Some(g.install.root))),
            "prefix" => {
                return self.open(
                    role,
                    Route::Files(Some(self.paths.prefixes.join(id).join("pfx"))),
                )
            }
            "settings" => return self.push(role, View::Game(id.into())),
            "steam" => return self.steam(),
            "back" => return self.pop(role),
            "remove" => {
                if self.tasks.present(id) {
                    self.inform("请先退出游戏");
                    return Ok(());
                }
                if self.workflow.editing(&g.install.id) {
                    self.inform("请先结束资料编辑");
                    return Ok(());
                }
                if g.steam.is_some() {
                    g.hidden = true;
                    db::save(&self.db, &g)?;
                } else {
                    if self.pending_backups.contains(id) || self.archives.busy_for(g.install.id) {
                        self.inform("请等待此游戏的存档操作完成");
                        return Ok(());
                    }
                    let _guard = match self.archives.removal_guard(g.install.id) {
                        Ok(guard) => guard,
                        Err(_) => {
                            self.inform("无法确认存档可安全移除，请先在存档页处理未完成的操作");
                            return Ok(());
                        }
                    };
                    self.db
                        .execute("DELETE FROM library WHERE id=? AND steam IS NULL", [id])?;
                }
                self.reload()?;
                return self.pop(role);
            }
            "profile" => settings.performance.profile = selected(&caps.profiles, &value)?,
            "fps" => settings.performance.frame_limit = selected(&caps.frame_limits, &value)?,
            "size" => settings.graphics.render_percent = selected(PERCENT, &value)?,
            "scaler" => settings.graphics.scaler = selected(&nested.scalers, &value)?,
            "filter" => settings.graphics.filter = selected(&nested.filters, &value)?,
            "reset" => settings.graphics = Default::default(),
            "runtime" => settings.runtime = self.control.fingerprint.clone(),
            "locale" => {
                settings.locale = LOCALES
                    .get(value.parse::<usize>()?)
                    .context("invalid locale")?
                    .1
                    .into()
            }
            "args" => {
                if shlex::split(&value).is_none() {
                    self.inform("请补全启动参数中的引号");
                    return Ok(());
                }
                settings.args = value;
            }
            "cwd" => {
                if !std::path::Path::new(&value).components().all(|v| {
                    matches!(
                        v,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                }) {
                    self.inform("请使用游戏目录下的相对路径");
                    return Ok(());
                }
                settings.working_dir = value;
            }
            "java" => {
                if !value.is_empty() && !std::path::Path::new(&value).is_absolute() {
                    self.inform("请输入 Java 的绝对路径");
                    return Ok(());
                }
                settings.java = value;
            }
            _ => return Ok(()),
        }
        if self.tasks.present(id) && !matches!(key, "fps" | "profile") {
            self.pages.changed_launch.insert(id.into());
        }
        self.save_game(&g)?;
        if matches!(key, "fps" | "profile") {
            self.update_performance()?;
        }
        self.render_page(role)
    }
}
