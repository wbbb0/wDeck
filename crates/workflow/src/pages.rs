use crate::model::{Slot, Step, Task, DRAFT_TASK, IMAGE_PAGE_SIZE};
use crate::{job_source_kind, selected_source_kind, RESELECT_SOURCE};
use anyhow::{anyhow, Result};
use std::path::PathBuf;
use wdeck_metadata::{ImageKind, SearchSource, Visibility};
use wdeck_protocol::{Emphasis, Field, Nav, Page, Runner, Style};
use wdeck_storage::{vn_destination, ImportMode, Issue, JobState, MoveRoots, WorkPhase};

fn button(key: &str, label: &str) -> Field {
    Field::new(key, label).action()
}

pub(crate) fn status(task: &Task) -> &'static str {
    match task.step {
        Step::Source => "来源与方案",
        Step::Creating if task.issue.is_some() => "等待创建任务",
        Step::Creating => "正在核对导入位置",
        Step::Preparing if matches!(task.issue, Some(Issue::NeedPassword | Issue::BadPassword)) => {
            "等待密码"
        }
        Step::Preparing if task.issue == Some(Issue::MissingVolume) => "等待补齐分卷",
        Step::Preparing if task.issue == Some(Issue::NoSpace) => "等待腾出空间",
        Step::Preparing if task.issue == Some(Issue::SourceUnavailable) => "等待来源可访问",
        Step::Preparing if task.issue.is_some() => "等待处理",
        Step::Preparing => preparing(task.mode, task.progress.map(|progress| progress.phase)),
        Step::Entry => "条目与入口",
        Step::Metadata => "游戏资料",
        Step::Artwork => "封面和图标",
        Step::Confirm | Step::MoveConfirm => "等待确认",
        Step::ReplaceConfirm => "目标已存在",
        Step::TrashConfirm => "清理原件",
        Step::Trashing => "正在将原件移至回收站",
        Step::Publishing
            if task
                .prepared
                .as_ref()
                .is_some_and(|job| job.state == JobState::Publishing) =>
        {
            "正在核对入库结果"
        }
        Step::Publishing => match task.mode {
            ImportMode::Reference => "正在校验并登记原位置",
            ImportMode::Move => "正在核对并移动目录",
            ImportMode::Copy | ImportMode::ExtractRar => "正在校验并入库",
        },
        Step::Done if task.cleanup_message.is_some() => "原件处理完成",
        Step::Done if task.existing.is_none() && task.mode == ImportMode::Reference => "已登记",
        Step::Done => "已入库",
        Step::Cancelling if matches!(task.mode, ImportMode::Copy | ImportMode::ExtractRar) => {
            "取消中 · 清理暂存"
        }
        Step::Cancelling => "正在取消任务",
        Step::Review => "等待核对入库结果",
    }
}

fn preparing(mode: ImportMode, phase: Option<WorkPhase>) -> &'static str {
    let phase = phase.unwrap_or(match mode {
        ImportMode::Reference | ImportMode::Move => WorkPhase::Scan,
        ImportMode::Copy => WorkPhase::Copy,
        ImportMode::ExtractRar => WorkPhase::ReadVolumes,
    });
    match (phase, mode) {
        (WorkPhase::Scan, ImportMode::Reference) => "正在扫描原位置",
        (WorkPhase::Scan, ImportMode::Move) => "正在检查待移动目录",
        (WorkPhase::Scan, _) => "正在扫描来源",
        (WorkPhase::Copy, _) => "正在复制到暂存",
        (WorkPhase::ReadVolumes, _) => "正在将 RAR 分卷缓存到暂存区",
        (WorkPhase::Extract, _) => "正在解包到暂存",
        (WorkPhase::Verify, ImportMode::Reference | ImportMode::Move) => "正在校验原文件",
        (WorkPhase::Verify, _) => "正在校验暂存文件",
    }
}

pub(crate) fn prepared_status(mode: ImportMode) -> &'static str {
    match mode {
        ImportMode::Reference => "原位置扫描完成",
        ImportMode::Move => "目录检查完成，确认后才会移动",
        ImportMode::Copy => "文件已复制到暂存",
        ImportMode::ExtractRar => "文件已解包到暂存",
    }
}

fn source_mode(mode: ImportMode) -> (&'static str, &'static str) {
    match mode {
        ImportMode::Reference => ("索引现有文件", "只索引本地文件，不创建副本"),
        ImportMode::Copy => ("复制到暂存", "先复制到目标库的暂存区，确认后入库"),
        ImportMode::ExtractRar => ("解包到暂存", "先解包到目标库的暂存区，确认后入库"),
        ImportMode::Move => ("检查待移动目录", "核对新旧路径并确认后才移动"),
    }
}

fn blocked_reason(block: wdeck_storage::PlanBlock) -> &'static str {
    use wdeck_storage::PlanBlock;
    match block {
        PlanBlock::Source(Issue::Unsupported) => "来源不支持原地登记，可选择复制或解包",
        PlanBlock::Source(issue) => self::issue(issue),
        PlanBlock::Target(Issue::Unsupported | Issue::UnsafePath) => {
            "目标需为受支持且与来源独立的本地库"
        }
        PlanBlock::Target(_) => "目标库不可访问，请重新选择",
        PlanBlock::ArchiveSource => "压缩包需先解包才有可用入口",
        PlanBlock::NotArchive => "解包需要选择 RAR 文件或分卷",
        PlanBlock::NoDecoder => "RAR 后端不可用，可先解包后再导入",
        PlanBlock::MoveRoots => "移动需符合 Downloads 或 Games 的本地目录范围",
        PlanBlock::MoveVolume => "来源和目标不在同一合规本地挂载",
        PlanBlock::NoSpace => "目标可用空间小于预计写入量",
    }
}

fn byte_label(bytes: Option<u64>) -> String {
    match bytes {
        None => "待确定".into(),
        Some(0) => "0 B".into(),
        Some(bytes @ 1..=1023) => format!("{bytes} B"),
        Some(bytes @ 1024..=1_048_575) => format!("{:.1} KiB", bytes as f64 / 1024.),
        Some(bytes @ 1_048_576..=1_073_741_823) => format!("{:.1} MiB", bytes as f64 / 1_048_576.),
        Some(bytes) => format!("{:.1} GiB", bytes as f64 / 1_073_741_824.),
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

pub(crate) fn task_issue(task: &Task, failure: Issue) -> &'static str {
    if failure == Issue::SourceUnavailable {
        if let Some(error) = task.network_error {
            return error.message();
        }
    }
    match (task.mode, failure) {
        (ImportMode::Reference, Issue::Unsupported) => {
            "此来源不支持原地登记。请取消本次登记，重新添加时选择「复制到库」。"
        }
        (ImportMode::Move, Issue::Busy) => "请先关闭正在使用此目录的程序",
        (ImportMode::Move, Issue::Unsupported | Issue::UnsafePath | Issue::Limit) => {
            "此目录不符合移动条件。跨盘或无法检查的来源可选择复制。"
        }
        (ImportMode::Move, Issue::Review) if task.step == Step::Confirm => "请重新确认移动",
        _ => issue(failure),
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

fn search(page: &mut Page, task: &Task, metadata_running: bool) {
    page.row([
        Field::new("query", "VNDB 查询词或 ID")
            .section("VNDB")
            .edit(240)
            .keep_edit()
            .value(&task.query),
        button("lookup", "向 VNDB 查询").off(task.query.trim().is_empty() || metadata_running),
        Field::new("query-id", "按 VNDB 编号直达")
            .edit(240)
            .keep_edit()
            .note("v123、r123 或作品链接 · 确定后查询")
            .off(metadata_running),
    ]);
    rows(
        page,
        task.search_terms()
            .into_iter()
            .enumerate()
            .map(|(index, term)| {
                let source = match term.source {
                    SearchSource::Package => "包名",
                    SearchSource::Directory => "目录名",
                    SearchSource::Executable => "入口文件名",
                    SearchSource::ProductName => "EXE 产品名",
                    SearchSource::FileDescription => "EXE 文件描述",
                    SearchSource::CompanyName => "EXE 公司名",
                };
                button(&format!("term-{index}"), &term.text).note(source)
            }),
        2,
        Some("本地候选词 · 选中后可查询"),
    );
    rows(
        page,
        task.recent_queries
            .iter()
            .enumerate()
            .map(|(index, term)| button(&format!("recent-query-{index}"), term)),
        2,
        Some("本次编辑最近查询"),
    );
}

fn rows(
    page: &mut Page,
    fields: impl IntoIterator<Item = Field>,
    columns: usize,
    mut section: Option<&str>,
) {
    let mut fields = fields.into_iter();
    loop {
        let mut row: Vec<_> = fields.by_ref().take(columns).collect();
        let Some(first) = row.first_mut() else {
            break;
        };
        if let Some(title) = section.take() {
            first.section = title.into();
        }
        page.row(row);
    }
}

pub(crate) fn page(key: &str, task: &Task, move_roots: &MoveRoots, metadata_running: bool) -> Page {
    let move_available = task.source_directory != Some(false)
        && task
            .source
            .as_ref()
            .is_some_and(|source| move_roots.allows(source));
    let move_library = move_roots.allows_library(&task.root);
    let mut page = Page::new(
        format!("{key}/{}/{:?}", task.id, task.step),
        if key == DRAFT_TASK && task.existing.is_none() {
            "添加游戏".into()
        } else {
            task.title()
        },
    )
    .style(
        if matches!(
            task.step,
            Step::Confirm | Step::MoveConfirm | Step::ReplaceConfirm | Step::TrashConfirm
        ) {
            Style::Confirm
        } else {
            Style::Wizard
        },
    );
    page.revision = task.revision;
    if !matches!(
        task.step,
        Step::Source | Step::Entry | Step::Metadata | Step::Artwork
    ) {
        page.note = status(task).into();
    }
    page.error = task
        .issue
        .map(|failure| task_issue(task, failure))
        .unwrap_or(&task.message)
        .into();
    page.steps = if task.relocation.is_some() {
        vec!["检查目录".into(), "确认移动".into()]
    } else if task.existing.is_some() {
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
        Step::Creating => 0,
        Step::Preparing => {
            if task.relocation.is_some() {
                0
            } else {
                1
            }
        }
        Step::Entry | Step::Metadata => {
            if task.existing.is_some() {
                1
            } else {
                2
            }
        }
        Step::Artwork => {
            let art = &task.art;
            page.art = match task.preview.as_ref() {
                Some((_, path)) => path.clone(),
                None => [&art.cover, &art.hero, &art.icon]
                    .into_iter()
                    .find(|p| !p.is_empty())
                    .cloned()
                    .unwrap_or_default(),
            };
            if task.existing.is_some() {
                2
            } else {
                3
            }
        }
        _ => page.steps.len() - 1,
    };
    let mut footer = Vec::new();
    match task.step {
        Step::Source => {
            let (start_label, mode_note) = source_mode(task.mode);
            let known_kind = selected_source_kind(task).is_some();
            if task.existing.is_some() {
                page.push(
                    Field::new("editing-game", "游戏")
                        .readonly()
                        .value(&task.name),
                );
            } else {
                let source = task
                    .source
                    .as_ref()
                    .and_then(|source| source.file_name())
                    .and_then(|name| name.to_str());
                let choices = [
                    (ImportMode::Reference, "原地登记"),
                    (ImportMode::Copy, "复制到库"),
                    (ImportMode::ExtractRar, "解包 RAR"),
                    (ImportMode::Move, "移动到库"),
                ];
                let show_move = move_available || task.mode == ImportMode::Move;
                let modes = choices
                    .iter()
                    .take(if show_move { 4 } else { 3 })
                    .map(|(mode, label)| {
                        if task
                            .preview_plan
                            .is_some_and(|plan| plan.blocked(*mode).is_some())
                        {
                            format!("{label} · 不可用")
                        } else {
                            (*label).into()
                        }
                    })
                    .collect::<Vec<String>>();
                page.row([
                    button("pick-source", "选择来源")
                        .section("文件来源")
                        .value(source.unwrap_or("尚未选择")),
                    if task.remote.is_some() {
                        Field::new("mode", "网络来源 · 只读")
                            .value(if task.mode == ImportMode::ExtractRar {
                                "下载并解包 RAR"
                            } else {
                                "下载到库"
                            })
                            .readonly()
                    } else {
                        Field::new("mode", "文件处理")
                            .note(mode_note)
                            .choice(modes, mode_index(task.mode))
                    },
                ]);
                if task.mode != ImportMode::Reference {
                    page.row([
                        button("pick-root", "目标库")
                            .section("存放位置")
                            .value(task.root.to_string_lossy()),
                        Field::new("vn-folder", "按 VN 目录整理").toggle(task.vn_folder),
                    ]);
                }
                if let Some(summary) = &task.remote_summary {
                    page.push(Field::new("download", "预计下载").value(summary).readonly());
                }
                if task.source.is_some() && task.remote.is_none() {
                    let check_unavailable = if !known_kind {
                        Some(RESELECT_SOURCE)
                    } else {
                        task.plan_check.is_some().then_some("正在核对来源与目标")
                    };
                    let preview = task.preview_plan;
                    let estimate = preview
                        .and_then(|plan| plan.write_bytes(task.mode))
                        .or_else(|| {
                            matches!(task.mode, ImportMode::Reference | ImportMode::Move)
                                .then_some(0)
                        });
                    page.row([
                        Field::new("plan-write", "预计写入文件")
                            .value(byte_label(estimate))
                            .readonly(),
                        Field::new("plan-space", "目标库可用空间")
                            .value(byte_label(preview.and_then(|plan| plan.available)))
                            .readonly(),
                    ]);
                    page.push(
                        button(
                            "plan-check",
                            if preview.is_some() {
                                "刷新来源与空间"
                            } else {
                                "核对来源与空间"
                            },
                        )
                        .unavailable_if(
                            check_unavailable.is_some(),
                            check_unavailable.unwrap_or_default(),
                        ),
                    );
                    if task.plan_check.is_some() {
                        page.progress = "正在核对来源与空间".into();
                    }
                    if let Some(preview) = preview {
                        for (index, (mode, label)) in choices.into_iter().enumerate() {
                            if let Some(reason) = preview.blocked(mode) {
                                page.push(
                                    Field::new(format!("plan-mode-{index}"), label)
                                        .note(blocked_reason(reason))
                                        .readonly(),
                                );
                            }
                        }
                    }
                }
            }
            let unavailable = if task.existing.is_some() {
                None
            } else if task.source.is_none() {
                Some("请选择来源")
            } else if !known_kind {
                Some(RESELECT_SOURCE)
            } else if task.plan_check.is_some() {
                Some("正在核对导入位置")
            } else if task.mode == ImportMode::Move && !(move_available && move_library) {
                Some("移动需符合 Downloads 或 Games 的本地目录范围")
            } else {
                task.preview_plan
                    .and_then(|plan| plan.blocked(task.mode))
                    .map(blocked_reason)
            };
            footer.push(
                button(
                    "start",
                    if task.existing.is_some() {
                        "编辑资料"
                    } else {
                        start_label
                    },
                )
                .primary()
                .unavailable_if(unavailable.is_some(), unavailable.unwrap_or_default()),
            );
            page.primary = "start".into();
        }
        Step::Creating => {
            if let Some(source) = &task.source {
                page.path("create-source", "来源", source);
            }
            if task.issue.is_some() {
                page.push(
                    button("retry-create", "重新核对并创建任务")
                        .unavailable_if(selected_source_kind(task).is_none(), RESELECT_SOURCE),
                );
            } else {
                page.note = "正在核对导入位置。".into();
            }
        }
        Step::Preparing => {
            if let Some(progress) = task
                .progress
                .filter(|progress| progress.bytes != 0 || progress.entries != 0)
            {
                let label = match progress.phase {
                    WorkPhase::Scan if task.mode == ImportMode::Reference => "已索引文件大小",
                    WorkPhase::Scan => "已扫描",
                    WorkPhase::Copy if task.remote.is_some() => "已下载",
                    WorkPhase::Copy => "已复制",
                    WorkPhase::ReadVolumes => "已缓存",
                    WorkPhase::Extract => "已解包",
                    WorkPhase::Verify => "已校验",
                };
                page.progress = format!(
                    "{label} {} · {} 项",
                    byte_label(Some(progress.bytes)),
                    progress.entries
                );
            }
            if matches!(
                task.network_error,
                Some(
                    wdeck_protocol::NetworkError::Password
                        | wdeck_protocol::NetworkError::Denied
                        | wdeck_protocol::NetworkError::Vault
                )
            ) {
                page.push(
                    Field::new("network-password", "输入连接密码并重试")
                        .password()
                        .primary(),
                );
                page.cursor = "network-password".into();
                page.push(button("retry", "使用当前连接重试").footer(Nav::Y, Emphasis::Normal));
            } else if matches!(task.issue, Some(Issue::NeedPassword | Issue::BadPassword)) {
                page.push(
                    Field::new("remember", "本次会话记住密码").toggle(task.remember_password),
                );
                page.push(
                    Field::new("password", "输入密码并重试")
                        .password()
                        .primary(),
                );
                page.cursor = "password".into();
            } else if task.issue.is_some() {
                let missing_scope = task
                    .prepared
                    .as_ref()
                    .is_some_and(|job| job_source_kind(task, job).is_none());
                page.push(
                    button("retry", "重新准备文件")
                        .primary()
                        .unavailable_if(missing_scope, RESELECT_SOURCE)
                        .footer(Nav::Y, Emphasis::Primary),
                );
                page.primary = "retry".into();
            }
            if task.relocation.is_none() {
                search(&mut page, task, metadata_running);
            }
        }
        Step::Entry => {
            let entries = task
                .prepared
                .as_ref()
                .and_then(|job| job.prepared.as_ref())
                .map(|p| p.entries.as_slice())
                .unwrap_or_default();
            let runner = Field::new("runner", "运行器")
                .choice(["Proton", "Linux 本地", "Java"], runner_index(task.runner));
            if entries.is_empty() {
                page.push(runner.section("启动设置"));
            } else {
                let selected = entries
                    .iter()
                    .position(|entry| Some(&entry.path) == task.entry.as_ref());
                page.row([
                    Field::new("entry", "启动入口").section("启动设置").choice(
                        std::iter::once("请选择".into()).chain(
                            entries
                                .iter()
                                .map(|entry| entry.path.to_string_lossy().into_owned()),
                        ),
                        selected.map_or(0, |index| index + 1),
                    ),
                    runner,
                ]);
            }
            page.push(
                Field::new("entry-path", "输入相对入口路径")
                    .edit(1024)
                    .keep_edit()
                    .value(
                        task.entry
                            .as_ref()
                            .map(|path| path.to_string_lossy())
                            .unwrap_or_default(),
                    ),
            );
            footer.push(
                button("entry-next", "下一步")
                    .primary()
                    .off(task.entry.is_none()),
            );
            page.primary = "entry-next".into();
        }
        Step::Metadata => {
            page.row([
                Field::new("name", "游戏名")
                    .section("基础资料")
                    .edit(240)
                    .keep_edit()
                    .value(&task.name),
                Field::new("maker", "制作组")
                    .edit(240)
                    .keep_edit()
                    .value(&task.maker),
            ]);
            let mut executable = Vec::new();
            if let Some(pe) = &task.pe {
                if let Some(product) = pe.evidence.product_name.as_ref() {
                    executable.push(button("pe-name", "采用 EXE 产品名").note(product));
                }
                if let Some(company) = pe.evidence.company_name.as_ref() {
                    executable.push(button("pe-maker", "采用 EXE 公司名").note(company));
                }
            }
            if task.can_inspect_pe() {
                executable.push(button("inspect-pe", "读取入口的本地资料").off(metadata_running));
            }
            rows(&mut page, executable, 2, Some("入口资料"));
            search(&mut page, task, metadata_running);
            rows(
                &mut page,
                task.works.iter().enumerate().map(|(index, work)| {
                    button(&format!("work-{index}"), &work.title)
                        .note(format!(
                            "{} · {}",
                            work.id,
                            work.released.as_deref().unwrap_or("发行日未知")
                        ))
                        .off(metadata_running)
                }),
                2,
                None,
            );
            if task.works_page > 0 {
                let mut controls = Vec::new();
                if task.works_page > 1 {
                    controls.push(button("works-prev", "上一页作品").off(metadata_running));
                }
                if task.works_more {
                    controls.push(button("works-next", "更多作品").off(metadata_running));
                }
                if !controls.is_empty() {
                    page.row(controls);
                }
            }
            if let Some(work) = &task.work {
                page.row([
                    Field::new("chosen-work", "已选作品")
                        .readonly()
                        .value(&work.title),
                    button("releases", "查询发行版").off(metadata_running),
                ]);
                let makers = work.archive_developers(task.release.as_ref());
                if makers.len() > 1 {
                    rows(
                        &mut page,
                        makers.iter().take(12).enumerate().map(|(index, maker)| {
                            button(&format!("maker-vndb-{index}"), maker.display_name())
                        }),
                        2,
                        Some("制作组候选"),
                    );
                }
            }
            rows(
                &mut page,
                task.releases.iter().enumerate().map(|(index, release)| {
                    button(&format!("release-{index}"), release.display_title())
                        .note(&release.id)
                        .off(metadata_running)
                }),
                2,
                Some("发行版本"),
            );
            if task.releases_more {
                page.push(button("more-releases", "加载更多发行版").off(metadata_running));
            }
            if let Some(release) = &task.release {
                page.push(
                    Field::new("chosen-release", "已选发行版")
                        .readonly()
                        .value(release.display_title()),
                );
            }
            if task.metadata_undo.is_some() {
                page.push(
                    button("undo-metadata", "撤销上次采用的 VNDB 资料").off(metadata_running),
                );
            }
            footer.push(
                button("metadata-next", "下一步")
                    .primary()
                    .off(task.name.trim().is_empty() || task.pending_meta.is_some()),
            );
            page.primary = "metadata-next".into();
        }
        Step::Artwork => {
            if let Some((_, image)) = &task.reveal {
                page.style = Style::Confirm;
                page.id.push_str("/reveal");
                page.art.clear();
                page.title = match image.visibility() {
                    Visibility::Spoiler => "显示可能剧透的截图？",
                    Visibility::Sensitive => "显示可能含敏感内容的图片？",
                    _ => "显示尚未分级的图片？",
                }
                .into();
                page.steps.clear();
                page.note = format!(
                    "{} × {} · 允许读取这张图片并预览",
                    image.width, image.height
                );
                page.push(button("reveal-cancel", "保持隐藏").cancel());
                page.push(
                    button("reveal-preview", "预览这张图片")
                        .confirm(Emphasis::Warning)
                        .off(metadata_running),
                );
                page.cursor = "reveal-cancel".into();
                return page;
            }
            let pending = metadata_running;
            page.row([
                button("local-cover", "选择本地竖图")
                    .section("本地素材")
                    .off(pending),
                button("local-hero", "选择本地横图").off(pending),
                button("local-icon", "选择本地图标").off(pending),
            ]);
            let can_inspect = task.can_inspect_pe();
            if can_inspect {
                let label = if task.pe.is_some() {
                    "重新读取 EXE 图标"
                } else {
                    "读取 EXE 图标"
                };
                page.push(button("inspect-pe", label).section("EXE 图标").off(pending));
            }
            rows(
                &mut page,
                task.icon_choices()
                    .into_iter()
                    .enumerate()
                    .map(|(index, (group, frame))| {
                        button(
                            &format!("pe-icon-{index}"),
                            &format!("{} × {}", frame.width, frame.height),
                        )
                        .note(format!(
                            "{} · {} 位{}",
                            group.id,
                            frame.bit_depth,
                            if frame.id == group.preferred_frame {
                                " · 推荐"
                            } else {
                                ""
                            }
                        ))
                        .off(pending)
                    }),
                3,
                (!can_inspect).then_some("EXE 图标"),
            );
            if let Some((slot, path)) = &task.preview {
                let label = match slot {
                    Slot::Cover => "预览竖图",
                    Slot::Hero => "预览横图",
                    Slot::Icon => "预览图标",
                };
                page.row([
                    Field::new("art-preview", label).image(path).off(true),
                    button("adopt-preview", "采用这张图片"),
                    button("discard-preview", "丢弃预览"),
                ]);
                page.cursor = "adopt-preview".into();
            }
            for (slot, title, stem, current) in [
                (Slot::Cover, "VNDB 竖图", "cover", task.cover_page),
                (Slot::Hero, "VNDB 横图", "hero", task.hero_page),
            ] {
                let images = task.image_list(slot);
                let start = current * IMAGE_PAGE_SIZE;
                let more = images.len() > start + IMAGE_PAGE_SIZE;
                rows(
                    &mut page,
                    images
                        .into_iter()
                        .skip(start)
                        .take(IMAGE_PAGE_SIZE)
                        .enumerate()
                        .map(|(index, image)| {
                            let visibility = match image.visibility() {
                                Visibility::Visible => match image.kind {
                                    ImageKind::WorkCover => "作品封面",
                                    ImageKind::PackageFront => "包装封面",
                                    ImageKind::DigitalCover => "数字版封面",
                                    ImageKind::Screenshot => "截图",
                                },
                                Visibility::Sensitive => "敏感内容",
                                Visibility::Unknown => "未评级",
                                Visibility::Spoiler => "可能剧透",
                            };
                            button(
                                &format!("art-{stem}-{index}"),
                                &format!(
                                    "{} · {} × {}",
                                    start + index + 1,
                                    image.width,
                                    image.height
                                ),
                            )
                            .note(visibility)
                            .off(pending)
                        }),
                    3,
                    Some(title),
                );
                let mut controls = Vec::new();
                if current > 0 {
                    controls.push(button(&format!("{stem}-prev"), "上一页图片").off(pending));
                }
                if more {
                    controls.push(button(&format!("{stem}-next"), "更多图片").off(pending));
                }
                if !controls.is_empty() {
                    page.row(controls);
                }
            }
            let chosen = [
                ("chosen-cover", "已选竖图", &task.art.cover),
                ("chosen-hero", "已选横图", &task.art.hero),
                ("chosen-icon", "已选图标", &task.art.icon),
            ]
            .into_iter()
            .filter(|(_, _, path)| !path.is_empty());
            for (index, (key, label, path)) in chosen.enumerate() {
                let artwork = Field::new(key, label).image(path).off(true);
                page.row([
                    if index == 0 {
                        artwork.section("已采用素材")
                    } else {
                        artwork
                    },
                    button(
                        &format!("clear-{key}"),
                        &format!("移除{}", label.trim_start_matches("已选")),
                    )
                    .off(pending),
                ]);
            }
            if task.art_undo.is_some() {
                page.push(button("undo-art", "撤销上次素材更改").off(pending));
            }
            footer.push(
                button("art-next", "下一步")
                    .primary()
                    .off(task.pending_meta.is_some() || task.preview.is_some()),
            );
            page.primary = "art-next".into();
        }
        Step::Confirm => {
            if task.existing.is_none() {
                page.note = match task.mode {
                    ImportMode::Reference => "原地登记，文件保留在当前位置",
                    ImportMode::Copy => "复制到库，保留原目录",
                    ImportMode::Move => "移动到库，下一步核对原位置和新位置",
                    ImportMode::ExtractRar => "解包入库，保留压缩包",
                }
                .into();
                if let Some(path) = &task.source {
                    page.path("origin", "来源", path);
                }
            }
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
                            .keep_edit()
                            .value(&task.destination_name),
                    );
                }
                match destination(task) {
                    Ok(path) => page.path("target", "发布路径", &task.root.join(path)),
                    Err(_) => page.note = "请补全制作组或选择普通库目录".into(),
                }
            }
            if let Some(entry) = task.entry.as_deref().filter(|_| task.existing.is_none()) {
                page.path("entry-final", "启动入口", entry);
            }
            let blocked = task.name.trim().is_empty()
                || task.existing.is_none()
                    && (task.entry.is_none()
                        || task.mode != ImportMode::Reference && destination(task).is_err());
            let label = if task.existing.is_some() {
                "保存资料"
            } else if task.mode == ImportMode::Move {
                "继续确认移动"
            } else {
                "确认入库"
            };
            page.push(button("confirm", label).primary().off(blocked));
            page.primary = "confirm".into();
        }
        Step::MoveConfirm => {
            page.note =
                "移动后旧路径将失效。请先关闭正在使用此目录的程序。仅检查可见的本用户进程。".into();
            if let Some(source) = &task.source {
                page.path("move-source", "原位置", source);
            }
            if let Ok(relative) = destination(task) {
                page.path("move-target", "新位置", &task.root.join(relative));
            }
            page.push(
                button("confirm-move", "确认移动")
                    .primary()
                    .off(!move_available || !move_library || destination(task).is_err()),
            );
            page.primary = "confirm-move".into();
            page.cursor = "move-source-0".into();
        }
        Step::Publishing if task.issue.is_some() => page.push(button("reconcile", "重新核对入库")),
        Step::Cancelling | Step::Done if task.issue.is_some() => {
            page.push(button("retry-cleanup", "重新清理暂存"))
        }
        Step::ReplaceConfirm => {
            page.title = "替换整个目标目录？".into();
            page.steps.clear();
            page.note = "旧目录及全部内容将移至回收站，文件不会合并。".into();
            if let Some(candidate) = &task.replacement {
                page.path("replace-target", "目标", &candidate.path);
                page.push(
                    Field::new("old-size", "现有内容")
                        .value(if candidate.bytes < 1024 {
                            format!("{} B", candidate.bytes)
                        } else if candidate.bytes < 1_048_576 {
                            format!("{:.1} KiB", candidate.bytes as f64 / 1024.)
                        } else {
                            format!("{:.2} MiB", candidate.bytes as f64 / 1048576.)
                        })
                        .readonly(),
                );
                if let Some(source) = &task.source {
                    page.path("replace-source", "来源", source);
                }
                page.push(button("replace", "确认替换").footer(Nav::Y, Emphasis::Danger));
                page.cursor = "replace-target-0".into();
            }
        }
        Step::TrashConfirm => {
            page.steps.clear();
            page.title = "将原件移至回收站？".into();
            page.note = "只处理下列原件，已入库的游戏会保留。".into();
            if let Some(job) = &task.prepared {
                let sources = wdeck_storage::cleanup_sources(job, move_roots);
                if task.mode == ImportMode::ExtractRar {
                    if let Some(parent) = job.plan.source.parent() {
                        page.path("trash-parent", "所在目录", parent);
                    }
                    for (i, path) in sources.iter().enumerate() {
                        if let Some(name) = path.file_name() {
                            page.path(&format!("trash-{i}"), "分卷", std::path::Path::new(name));
                        }
                    }
                    page.cursor = "trash-parent-0".into();
                } else if let Some(path) = sources.first() {
                    page.path("trash-0", "原件", path);
                    page.cursor = "trash-0-0".into();
                }
                page.push(
                    button("trash", "移至回收站")
                        .footer(Nav::Y, Emphasis::Danger)
                        .off(sources.is_empty()),
                );
            }
        }
        Step::Done => {
            if let Some(message) = &task.cleanup_message {
                page.note = message.clone();
            } else if let Some(job) = task
                .prepared
                .as_ref()
                .filter(|_| matches!(task.mode, ImportMode::Copy | ImportMode::ExtractRar))
            {
                let sources = wdeck_storage::cleanup_sources(job, move_roots);
                if !sources.is_empty() {
                    page.note = if task.mode == ImportMode::Copy {
                        "已入库。是否清理复制前的原件？"
                    } else {
                        "已入库。是否清理原压缩分卷？"
                    }
                    .into();
                    page.push(button("close", "保留原件并关闭").confirm(Emphasis::Primary));
                    page.push(
                        button(
                            "review-trash",
                            &format!("清理原件…（{} 项）", sources.len()),
                        )
                        .footer(Nav::X, Emphasis::Warning),
                    );
                    page.cursor = "close".into();
                    return page;
                }
                page.note = "已入库。此来源不支持安全清理，原件已保留。".into();
            }
        }
        Step::Review if task.mode == ImportMode::Move => {
            page.note = "移动结果不确定。重新检查只核对路径和登记状态，不再次移动。".into();
            if let Some(source) = &task.source {
                page.path("review-origin", "原位置", source);
            }
            if let Some(target) = task
                .prepared
                .as_ref()
                .and_then(|j| super::destination_for_plan(&j.plan))
            {
                page.path("review-target", "新位置", &target);
            }
            page.push(button("recheck-move", "重新核对移动结果"));
            page.push(button("abandon-move", "原目录仍在时放弃移动").note("保留两处所有文件"));
        }
        Step::Publishing | Step::Cancelling | Step::Review | Step::Trashing => {}
    }
    if task.issue.is_some()
        && task.relocation.is_none()
        && task.existing.is_none()
        && matches!(task.step, Step::Creating | Step::Preparing | Step::Confirm)
    {
        page.push(button("reopen-plan", "保留资料并重选处理方式"));
    }
    if matches!(
        task.step,
        Step::Artwork | Step::MoveConfirm | Step::ReplaceConfirm | Step::TrashConfirm
    ) || task.step == Step::Metadata && task.existing.is_none()
        || task.step == Step::Confirm && task.relocation.is_none()
    {
        footer.push(button("back", "上一步").footer(Nav::X, Emphasis::Normal));
    }
    let can_close = (page.style != Style::Confirm
        && !matches!(
            task.step,
            Step::Cancelling | Step::Trashing | Step::TrashConfirm
        ))
        || (task.step == Step::Confirm && task.relocation.is_some());
    if can_close
        && !task
            .prepared
            .as_ref()
            .is_some_and(|job| job.state == JobState::Publishing)
    {
        let (nav, tone) = match task.step {
            Step::Done => (Nav::Y, Emphasis::Primary),
            Step::Review => (Nav::Lb, Emphasis::Normal),
            _ if page.dialog() => (Nav::B, Emphasis::Normal),
            _ => (Nav::Lb, Emphasis::Warning),
        };
        footer.push(
            button(
                "close",
                if matches!(task.step, Step::Done | Step::Review) {
                    "关闭"
                } else if task.relocation.is_some() {
                    "取消移动"
                } else if task.mode == ImportMode::Reference
                    && task.issue == Some(Issue::Unsupported)
                {
                    "取消原地登记"
                } else {
                    "取消导入"
                },
            )
            .footer(nav, tone),
        );
    }
    if page.style == Style::Wizard {
        page.row(footer);
    } else {
        for field in footer {
            page.push(field);
        }
    }
    if matches!(
        task.step,
        Step::Source
            | Step::Entry
            | Step::Metadata
            | Step::Artwork
            | Step::Confirm
            | Step::MoveConfirm
    ) {
        if let Some(field) = page.fields.iter_mut().find(|f| f.key == page.primary) {
            let emphasis = if task.step == Step::MoveConfirm {
                Emphasis::Warning
            } else {
                Emphasis::Primary
            };
            field.footer = Some(wdeck_protocol::FooterAction {
                show_hint: true,
                nav: Nav::Y,
                emphasis,
            });
        }
    }
    if task.step == Step::Confirm {
        page.cursor = if task.existing.is_none() && task.mode != ImportMode::Reference {
            "vn-folder"
        } else {
            "final-name"
        }
        .into();
    }
    page
}

pub(crate) fn mode_index(mode: ImportMode) -> usize {
    match mode {
        ImportMode::Reference => 0,
        ImportMode::Copy => 1,
        ImportMode::Move => 3,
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

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_metadata::{ImageCandidate, ImageKind, MatchBasis, WorkCandidate};

    fn field<'a>(page: &'a Page, key: &str) -> &'a Field {
        page.fields.iter().find(|field| field.key == key).unwrap()
    }

    #[test]
    fn source_and_artwork_pair_related_controls_and_keep_permissions() {
        let mut task = Task::new("/library".into());
        task.source = Some("/download/Game".into());
        task.source_directory = Some(true);
        task.mode = ImportMode::Copy;
        let roots = MoveRoots::default();
        let source = page(DRAFT_TASK, &task, &roots, false);
        assert_eq!(field(&source, "pick-source").section, "文件来源");
        assert_eq!(field(&source, "pick-root").section, "存放位置");
        for key in ["mode", "vn-folder", "close"] {
            assert!(field(&source, key).inline);
        }
        assert!(!field(&source, "start").inline);
        assert!(source.accepts(source.revision, "mode", "1"));
        assert!(source.accepts(source.revision, "start", ""));

        task.step = Step::Artwork;
        task.art.icon = "/artwork/icon.png".into();
        let artwork = page("import:test", &task, &roots, false);
        assert_eq!(field(&artwork, "local-cover").section, "本地素材");
        assert!(field(&artwork, "local-hero").inline);
        assert!(field(&artwork, "local-icon").inline);
        assert_eq!(field(&artwork, "chosen-icon").section, "已采用素材");
        assert!(field(&artwork, "clear-chosen-icon").inline);
        assert!(field(&artwork, "back").inline);
        assert_eq!(field(&artwork, "back").footer.unwrap().nav, Nav::X);
        assert_eq!(field(&artwork, "art-next").footer.unwrap().nav, Nav::Y);
        assert!(field(&artwork, "close").inline);
        assert_eq!(artwork.primary, "art-next");
    }

    #[test]
    fn blocked_preparation_distinguishes_waiting_credentials_and_volumes() {
        let mut task = Task::new("/games".into());
        task.step = Step::Preparing;
        task.issue = Some(Issue::NeedPassword);
        assert_eq!(status(&task), "等待密码");
        let password = page("import:test", &task, &MoveRoots::default(), false);
        assert!(!field(&password, "password").keep_edit);
        assert!(field(&password, "query").keep_edit);
        task.issue = Some(Issue::MissingVolume);
        assert_eq!(status(&task), "等待补齐分卷");
        let volume = page("import:test", &task, &MoveRoots::default(), false);
        assert!(volume.field("retry").is_some() && volume.field("password").is_none());
    }

    #[test]
    fn metadata_fields_opt_into_renewal_for_the_same_task_and_value() {
        let roots = MoveRoots::default();
        let mut task = Task::new("/library".into());
        task.step = Step::Metadata;
        task.query = "original query".into();
        let initial = page(DRAFT_TASK, &task, &roots, false);
        for key in ["query", "query-id", "name", "maker"] {
            assert!(field(&initial, key).keep_edit);
        }
        task.bump();
        task.message = "fixture read finished".into();
        let refreshed = page(DRAFT_TASK, &task, &roots, false);
        assert_eq!(initial.id, refreshed.id);
        assert_ne!(initial.revision, refreshed.revision);
        for key in ["query", "query-id", "name", "maker"] {
            assert_eq!(field(&initial, key), field(&refreshed, key));
        }
        let mut other = Task::new("/library".into());
        other.step = Step::Metadata;
        let replaced = page(DRAFT_TASK, &other, &roots, false);
        assert_ne!(initial.id, replaced.id);
    }

    #[test]
    fn import_phase_distinguishes_read_only_scans_from_writes() {
        let mut task = Task::new("/library".into());
        task.step = Step::Preparing;
        let roots = MoveRoots::default();
        for (mode, phase, note, counter) in [
            (
                ImportMode::Reference,
                WorkPhase::Scan,
                "正在扫描原位置",
                "已索引文件大小",
            ),
            (
                ImportMode::Move,
                WorkPhase::Scan,
                "正在检查待移动目录",
                "已扫描",
            ),
            (
                ImportMode::Copy,
                WorkPhase::Copy,
                "正在复制到暂存",
                "已复制",
            ),
            (
                ImportMode::ExtractRar,
                WorkPhase::ReadVolumes,
                "正在将 RAR 分卷缓存到暂存区",
                "已缓存",
            ),
            (
                ImportMode::ExtractRar,
                WorkPhase::Extract,
                "正在解包到暂存",
                "已解包",
            ),
        ] {
            task.mode = mode;
            task.progress = Some(wdeck_storage::Progress {
                phase,
                bytes: 4096,
                entries: 2,
            });
            let rendered = page("import:test", &task, &roots, false);
            assert_eq!(rendered.note, note);
            assert_eq!(rendered.progress, format!("{counter} 4.0 KiB · 2 项"));
        }
        assert_eq!(
            source_mode(ImportMode::Move),
            ("检查待移动目录", "核对新旧路径并确认后才移动")
        );
    }

    #[test]
    fn metadata_results_wrap_into_pairs_without_reordering() {
        let mut task = Task::new("/library".into());
        task.step = Step::Metadata;
        task.works = (0..3)
            .map(|index| WorkCandidate {
                id: format!("v{}", index + 1),
                title: format!("作品 {index}"),
                titles: Vec::new(),
                aliases: Vec::new(),
                original_language: "ja".into(),
                released: None,
                platforms: Vec::new(),
                developers: Vec::new(),
                matched_by: MatchBasis::Title,
                selected_release: None,
                images: Vec::new(),
            })
            .collect();
        let rendered = page("import:test", &task, &MoveRoots::default(), false);
        assert_eq!(field(&rendered, "name").section, "基础资料");
        assert!(field(&rendered, "maker").inline);
        assert_eq!(field(&rendered, "query").section, "VNDB");
        assert!(field(&rendered, "lookup").inline);
        let candidates: Vec<_> = rendered
            .fields
            .iter()
            .filter(|field| field.key.starts_with("work-"))
            .map(|field| (field.key.as_str(), field.inline))
            .collect();
        assert_eq!(
            candidates,
            [("work-0", false), ("work-1", true), ("work-2", false)]
        );
    }

    #[test]
    fn confirmation_steps_keep_full_width_paths_and_safety_controls() {
        let mut task = Task::new("/library".into());
        task.source = Some("/download/Game".into());
        task.entry = Some("Game.exe".into());
        task.mode = ImportMode::Move;
        task.name = "作品".into();
        let roots = MoveRoots::default();
        for (step, path, primary) in [
            (Step::Confirm, "origin-0", "confirm"),
            (Step::MoveConfirm, "move-source-0", "confirm-move"),
        ] {
            task.step = step;
            let rendered = page("import:test", &task, &roots, false);
            assert_eq!(rendered.style, Style::Confirm);
            assert_eq!(rendered.primary, primary);
            assert_eq!(
                field(&rendered, primary).footer.as_ref().unwrap().nav,
                Nav::Y
            );
            assert!(!rendered.fields.iter().any(|f| f.key == "close"));
            assert_eq!(field(&rendered, path).detail, "/download/Game");
            assert!(rendered
                .fields
                .iter()
                .all(|field| !field.inline && field.section.is_empty()));
        }

        task.step = Step::Artwork;
        task.reveal = Some((
            Slot::Cover,
            ImageCandidate {
                id: "test".into(),
                url: String::new(),
                width: 480,
                height: 640,
                kind: ImageKind::DigitalCover,
                work_id: None,
                release_id: None,
                languages: None,
                photo: false,
                sexual: None,
                violence: None,
                votes: None,
            },
        ));
        let reveal = page("import:test", &task, &roots, false);
        assert_eq!(reveal.style, Style::Confirm);
        assert_eq!(reveal.cursor, "reveal-cancel");
        assert_eq!(
            reveal
                .fields
                .iter()
                .map(|field| field.key.as_str())
                .collect::<Vec<_>>(),
            ["reveal-cancel", "reveal-preview"]
        );
        assert!(reveal
            .fields
            .iter()
            .all(|field| !field.inline && field.section.is_empty()));
    }
}
