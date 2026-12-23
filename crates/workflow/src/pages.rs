use crate::model::{Slot, Step, Task, DRAFT_TASK};
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use wdeck_metadata::Visibility;
use wdeck_protocol::{Field, Page, Runner, Style};
use wdeck_storage::{vn_destination, ImportMode, Issue, JobState};

fn button(key: &str, label: &str) -> Field {
    Field::new(key, label).action()
}

pub(crate) fn status(task: &Task) -> &'static str {
    match task.step {
        Step::Source => "来源与方案",
        Step::Preparing if task.issue.is_some() => "等待处理",
        Step::Preparing => "正在准备文件",
        Step::Entry => "条目与入口",
        Step::Metadata => "游戏资料",
        Step::Artwork => "封面和图标",
        Step::Confirm => "等待确认",
        Step::Publishing => "正在入库或恢复",
        Step::Done => "已入库",
        Step::Cancelling => "正在清理暂存",
        Step::Review => "等待核对入库结果",
    }
}

pub(crate) fn issue(issue: Issue) -> &'static str {
    match issue {
        Issue::Cancelled => "导入已取消",
        Issue::Busy => "任务仍在处理",
        Issue::Conflict => "目标已存在或文件名冲突，可选其他名称",
        Issue::NoSpace => "库或暂存卷空间不足",
        Issue::NeedPassword => "请输入压缩包密码",
        Issue::BadPassword => "压缩包密码不匹配",
        Issue::MissingVolume => "RAR 卷组不完整，请补齐分卷后重试",
        Issue::SourceUnavailable => "来源或游戏库暂时不可用",
        Issue::SourceChanged => "文件已变化，请重新选择来源并导入",
        Issue::UnsafePath => "目录、链接或文件名不能安全处理",
        Issue::Limit => "数据达到处理上限",
        Issue::BackendUnavailable => "RAR 后端不可用，可先解压再添加",
        Issue::InvalidArchive => "RAR 包未通过校验",
        Issue::Unsupported => "目标文件系统不支持该操作",
        Issue::Review => "暂存或目标归属需要核对",
        Issue::Io => "读取或写入文件失败",
    }
}

pub(crate) fn destination(task: &Task) -> Result<PathBuf> {
    if task.vn_folder {
        vn_destination(&task.maker, &task.name)
    } else if !task.destination_name.is_empty() {
        if task.destination_name.contains(['/', '\\']) {
            return Err(anyhow!("请输入一个目录名称"));
        }
        Ok(PathBuf::from(task.destination_name.trim()))
    } else {
        let title = vn_destination("_", &task.name)?;
        Ok(PathBuf::from(title.file_name().unwrap()))
    }
}

fn search(page: &mut Page, task: &Task) {
    page.push(
        Field::new("query", "VNDB 查询词或 ID")
            .edit(240)
            .value(&task.query),
    );
    page.push(
        button("lookup", "向 VNDB 查询")
            .off(task.query.trim().is_empty() || task.pending_meta.is_some()),
    );
}

pub(crate) fn page(key: &str, task: &Task) -> Page {
    let mut page = Page::new(
        key,
        if key == DRAFT_TASK {
            "添加游戏".into()
        } else {
            task.title()
        },
    )
    .style(if task.step == Step::Confirm {
        Style::Confirm
    } else {
        Style::Wizard
    });
    page.revision = task.revision;
    page.note = status(task).into();
    page.error = task.issue.map(issue).unwrap_or(&task.message).into();
    page.steps = if task.existing.is_some() {
        ["来源", "资料", "外观", "确认"]
            .into_iter()
            .map(String::from)
            .collect()
    } else {
        ["来源", "文件", "条目与资料", "外观", "确认"]
            .into_iter()
            .map(String::from)
            .collect()
    };
    page.step = match task.step {
        Step::Source => 0,
        Step::Preparing => 1,
        Step::Entry | Step::Metadata => {
            if task.existing.is_some() {
                1
            } else {
                2
            }
        }
        Step::Artwork => {
            if task.existing.is_some() {
                2
            } else {
                3
            }
        }
        _ => page.steps.len() - 1,
    };
    match task.step {
        Step::Source => {
            if task.existing.is_none() {
                let source = task
                    .source
                    .as_ref()
                    .and_then(|source| source.file_name())
                    .and_then(|name| name.to_str());
                page.push(button("pick-source", "选择来源").value(source.unwrap_or("尚未选择")));
                page.push(
                    Field::new("mode", "文件处理")
                        .choice(["原地登记", "复制到库", "解包 RAR"], mode_index(task.mode)),
                );
                if task.mode != ImportMode::Reference {
                    page.push(button("pick-root", "目标库").value(task.root.to_string_lossy()));
                    page.push(Field::new("vn-folder", "按 VN 目录整理").toggle(task.vn_folder));
                }
            }
            page.push(
                button("start", "开始导入")
                    .primary()
                    .off(task.source.is_none()),
            );
            page.primary = "start".into();
        }
        Step::Preparing => {
            if let Some(progress) = task.progress {
                page.push(
                    Field::new("processed", "已处理")
                        .value(format!(
                            "{} KiB · {} 项",
                            progress.bytes / 1024,
                            progress.entries
                        ))
                        .readonly(),
                );
            }
            if matches!(task.issue, Some(Issue::NeedPassword | Issue::BadPassword)) {
                page.push(
                    Field::new("remember", "本次会话记住密码").toggle(task.remember_password),
                );
                page.push(
                    Field::new("password", "输入密码并重试")
                        .password()
                        .primary(),
                );
                page.primary = "password".into();
            } else if task.issue.is_some() {
                page.push(button("retry", "重新准备文件").primary());
                page.primary = "retry".into();
            }
            search(&mut page, task);
        }
        Step::Entry => {
            let entries = task
                .prepared
                .as_ref()
                .and_then(|job| job.prepared.as_ref())
                .map(|p| p.entries.as_slice())
                .unwrap_or_default();
            if !entries.is_empty() {
                let selected = entries
                    .iter()
                    .position(|entry| Some(&entry.path) == task.entry.as_ref());
                page.push(
                    Field::new("entry", "启动入口").choice(
                        std::iter::once("请选择".into()).chain(
                            entries
                                .iter()
                                .map(|entry| entry.path.to_string_lossy().into_owned()),
                        ),
                        selected.map_or(0, |index| index + 1),
                    ),
                );
            }
            page.push(
                Field::new("entry-path", "输入相对入口路径")
                    .edit(1024)
                    .value(
                        task.entry
                            .as_ref()
                            .map(|path| path.to_string_lossy())
                            .unwrap_or_default(),
                    ),
            );
            page.push(
                Field::new("runner", "运行器")
                    .choice(["Proton", "Linux 本地", "Java"], runner_index(task.runner)),
            );
            page.push(
                button("entry-next", "继续")
                    .primary()
                    .off(task.entry.is_none()),
            );
            page.primary = "entry-next".into();
        }
        Step::Metadata => {
            page.push(Field::new("name", "游戏名").edit(240).value(&task.name));
            page.push(Field::new("maker", "制作组").edit(240).value(&task.maker));
            if let Some(pe) = &task.pe {
                if let Some(product) = pe.product_name.as_ref() {
                    page.push(button("pe-name", "采用 EXE 产品名").note(product));
                }
                if let Some(company) = pe.company_name.as_ref() {
                    page.push(button("pe-maker", "采用 EXE 公司名").note(company));
                }
            }
            if task.runner == Runner::Proton && task.entry.is_some() {
                page.push(
                    button("inspect-pe", "读取入口的本地资料").off(task.pending_meta.is_some()),
                );
            }
            search(&mut page, task);
            for (index, work) in task.works.iter().enumerate() {
                page.push(button(&format!("work-{index}"), &work.title).note(format!(
                    "{} · {}",
                    work.id,
                    work.released.as_deref().unwrap_or("发行日未知")
                )));
            }
            if let Some(work) = &task.work {
                page.push(
                    Field::new("chosen-work", "已选作品")
                        .readonly()
                        .value(&work.title),
                );
                page.push(button("releases", "查询发行版").off(task.pending_meta.is_some()));
                let makers = work.archive_developers(task.release.as_ref());
                if makers.len() > 1 {
                    for (index, maker) in makers.iter().take(12).enumerate() {
                        page.push(button(&format!("maker-vndb-{index}"), maker.display_name()));
                    }
                }
            }
            for (index, release) in task.releases.iter().enumerate() {
                page.push(
                    button(&format!("release-{index}"), release.display_title()).note(&release.id),
                );
            }
            if task.releases_more {
                page.push(
                    button("more-releases", "加载更多发行版").off(task.pending_meta.is_some()),
                );
            }
            if let Some(release) = &task.release {
                page.push(
                    Field::new("chosen-release", "已选发行版")
                        .readonly()
                        .value(release.display_title()),
                );
            }
            page.push(
                button("metadata-next", "继续选择外观")
                    .primary()
                    .off(task.name.trim().is_empty() || task.pending_meta.is_some()),
            );
            page.primary = "metadata-next".into();
        }
        Step::Artwork => {
            page.push(button("local-cover", "选择本地竖图").off(task.pending_meta.is_some()));
            page.push(button("local-hero", "选择本地横图").off(task.pending_meta.is_some()));
            page.push(button("local-icon", "选择本地图标").off(task.pending_meta.is_some()));
            if let Some(pe) = &task.pe {
                for (index, group) in pe.icon_groups.iter().take(12).enumerate() {
                    page.push(
                        button(&format!("pe-icon-{index}"), "采用 EXE 图标")
                            .note(&group.id)
                            .off(task.pending_meta.is_some()),
                    );
                }
            }
            for (slot, label, prefix) in [
                (Slot::Cover, "竖图", "art-cover-"),
                (Slot::Hero, "横图", "art-hero-"),
            ] {
                for (index, image) in task.image_list(slot).iter().take(9).enumerate() {
                    let visibility = match image.visibility() {
                        Visibility::Visible => "",
                        Visibility::Sensitive => " · 敏感内容",
                        Visibility::Unknown => " · 未评级",
                        Visibility::Spoiler => " · 可能剧透",
                    };
                    page.push(
                        button(&format!("{prefix}{index}"), &format!("VNDB {label}"))
                            .note(format!("{} × {}{visibility}", image.width, image.height))
                            .off(task.pending_meta.is_some()),
                    );
                }
            }
            if task.reveal.is_some() {
                page.push(
                    button("reveal-use", "显示并采用这张图片")
                        .primary()
                        .off(task.pending_meta.is_some()),
                );
                page.push(button("reveal-cancel", "保持隐藏"));
            }
            for (key, label, path) in [
                ("chosen-cover", "已选竖图", &task.art.cover),
                ("chosen-hero", "已选横图", &task.art.hero),
                ("chosen-icon", "已选图标", &task.art.icon),
            ] {
                if !path.is_empty() {
                    page.push(Field::new(key, label).image(path).off(true));
                }
            }
            page.push(
                button("art-next", "核对入库")
                    .primary()
                    .off(task.pending_meta.is_some()),
            );
            page.primary = "art-next".into();
        }
        Step::Confirm => {
            page.push(
                Field::new("final-name", "游戏名")
                    .value(&task.name)
                    .readonly(),
            );
            if task.existing.is_none() && task.mode != ImportMode::Reference {
                page.push(Field::new("vn-folder", "按 VN 目录整理").toggle(task.vn_folder));
                if !task.vn_folder {
                    page.push(
                        Field::new("destination", "目标目录名")
                            .edit(240)
                            .value(&task.destination_name),
                    );
                }
                match destination(task) {
                    Ok(path) => page.push(
                        Field::new("target", "发布路径")
                            .value(path.to_string_lossy())
                            .readonly(),
                    ),
                    Err(_) => page.note = "请补全制作组或选择普通库目录".into(),
                }
            }
            if task.existing.is_none() {
                page.push(
                    Field::new("entry-final", "启动入口")
                        .value(
                            task.entry
                                .as_ref()
                                .map(|entry| entry.to_string_lossy())
                                .unwrap_or_default(),
                        )
                        .readonly(),
                );
            }
            let blocked = task.name.trim().is_empty()
                || task.existing.is_none()
                    && (task.entry.is_none()
                        || task.mode != ImportMode::Reference && destination(task).is_err());
            let label = if task.existing.is_some() {
                "保存资料"
            } else {
                "确认入库"
            };
            page.push(button("confirm", label).primary().off(blocked));
            page.primary = "confirm".into();
        }
        Step::Publishing if task.issue.is_some() => page.push(button("reconcile", "重新核对入库")),
        Step::Cancelling | Step::Done if task.issue.is_some() => {
            page.push(button("retry-cleanup", "重新清理暂存"))
        }
        Step::Publishing | Step::Cancelling | Step::Review | Step::Done => {}
    }
    if !matches!(
        task.step,
        Step::Source | Step::Cancelling | Step::Done | Step::Review
    ) {
        page.push(button("back", "返回"));
    }
    if task.step != Step::Cancelling
        && !task
            .prepared
            .as_ref()
            .is_some_and(|job| job.state == JobState::Publishing)
    {
        page.push(button(
            "close",
            if matches!(task.step, Step::Done | Step::Review) {
                "关闭"
            } else {
                "取消导入"
            },
        ));
    }
    page
}

pub(crate) fn mode_index(mode: ImportMode) -> usize {
    match mode {
        ImportMode::Reference => 0,
        ImportMode::Copy => 1,
        ImportMode::Move => 0,
        ImportMode::ExtractRar => 2,
    }
}

pub(crate) fn runner_index(runner: Runner) -> usize {
    match runner {
        Runner::Proton | Runner::Steam => 0,
        Runner::Native => 1,
        Runner::Java => 2,
    }
}
