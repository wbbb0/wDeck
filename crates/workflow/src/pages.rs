use crate::model::{Step, Task};
use crate::{job_source_kind, selected_source_kind, RESELECT_SOURCE};
use anyhow::Result;
use std::path::PathBuf;
use wdeck_metadata::SearchSource;
use wdeck_protocol::{Emphasis, Field, Nav, Page, Runner, Style};
use wdeck_storage::{ImportMode, Issue, JobState, MoveRoots, WorkPhase};

fn button(key: &str, label: &str) -> Field {
    Field::new(key, label).action()
}

pub(crate) fn cancel_confirmation(task: &Task) -> Page {
    let mut page = Page::new(format!("cancel-import/{}", task.id), "取消本次导入？")
        .style(Style::Confirm)
        .note("清除本次暂存，保留原文件和已入库的游戏。")
        .fields([
            button("continue-import", "继续导入").cancel(),
            button("confirm-cancel", "取消导入").confirm(Emphasis::Warning),
        ]);
    page.cursor = "continue-import".into();
    page.revision = task.revision;
    page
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
        Step::Preparing if task.remote.is_some() && task.progress.is_none() => "正在检查来源",
        Step::Preparing => task.mode.map_or("正在核对资料", |mode| {
            preparing(mode, task.progress.map(|progress| progress.phase))
        }),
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
            Some(ImportMode::Move) => "正在核对并移动目录",
            Some(ImportMode::Copy | ImportMode::ExtractRar) => "正在校验并入库",
            None => "核对游戏资料",
        },
        Step::Done if task.cleanup_message.is_some() => "原件处理完成",
        Step::Done => "已入库",
        Step::Cancelling
            if matches!(task.mode, Some(ImportMode::Copy | ImportMode::ExtractRar)) =>
        {
            "取消中 · 清理暂存"
        }
        Step::Cancelling => "正在取消任务",
        Step::Review => "等待核对入库结果",
    }
}

fn preparing(mode: ImportMode, phase: Option<WorkPhase>) -> &'static str {
    let phase = phase.unwrap_or(match mode {
        ImportMode::Move => WorkPhase::Scan,
        ImportMode::Copy => WorkPhase::Copy,
        ImportMode::ExtractRar => WorkPhase::ReadVolumes,
    });
    match (phase, mode) {
        (WorkPhase::Scan, ImportMode::Move) => "正在检查待移动目录",
        (WorkPhase::Scan, _) => "正在扫描来源",
        (WorkPhase::Copy, _) => "正在复制到暂存",
        (WorkPhase::ReadVolumes, _) => "正在将 RAR 分卷缓存到暂存区",
        (WorkPhase::CheckRecovery, _) => "检查 RAR 恢复数据",
        (WorkPhase::Recover, _) => "正在恢复分卷",
        (WorkPhase::Reextract, _) => "重新解包并校验",
        (WorkPhase::Extract, _) => "正在解包到暂存",
        (WorkPhase::VerifySource, _) => "正在校验来源",
        (WorkPhase::Verify, ImportMode::Move) => "正在校验原文件",
        (WorkPhase::Verify, _) => "正在校验暂存文件",
    }
}

pub(crate) fn prepared_status(mode: ImportMode) -> &'static str {
    match mode {
        ImportMode::Move => "目录检查完成，确认后才会移动",
        ImportMode::Copy => "文件已复制到暂存",
        ImportMode::ExtractRar => "文件已解包到暂存",
    }
}

fn mode_label(mode: ImportMode) -> &'static str {
    match mode {
        ImportMode::Copy => "复制到库",
        ImportMode::ExtractRar => "解包 RAR",
        ImportMode::Move => "移动到库",
    }
}

fn source_mode(mode: ImportMode) -> (&'static str, &'static str) {
    match mode {
        ImportMode::Copy => ("复制到暂存", "先复制到目标库的暂存区，确认后入库"),
        ImportMode::ExtractRar => ("解包到暂存", "先解包到目标库的暂存区，确认后入库"),
        ImportMode::Move => ("检查待移动目录", "核对新旧路径并确认后才移动"),
    }
}

fn blocked_reason(block: wdeck_storage::PlanBlock) -> &'static str {
    use wdeck_storage::PlanBlock;
    match block {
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

pub(crate) fn verified_label(progress: wdeck_storage::Progress) -> String {
    format!(
        "已校验 {} · {} 项",
        byte_label(Some(progress.bytes)),
        progress.entries
    )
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

pub(crate) fn handling(task: &Task) -> &'static str {
    match task.mode {
        Some(ImportMode::Copy) if task.source_directory == Some(false) => "复制到库，保留原文件",
        Some(ImportMode::Copy) => "复制到库，保留原目录",
        Some(ImportMode::Move) => "移动到库",
        Some(ImportMode::ExtractRar) => "解包入库，保留压缩包",
        None => "未选择文件处理方式",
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
        Issue::MissingVolume => "分卷或恢复数据不足，请补齐同组原卷或恢复卷后重试",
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
    if task.recheck_failed {
        return "导入位置复核未通过，文件尚未入库";
    }
    if failure == Issue::SourceUnavailable {
        if let Some(error) = task.network_error {
            return error.message();
        }
    }
    if failure == Issue::UnsafePath && task.remote.is_some() {
        return "来源包含不支持的链接、特殊文件或不安全的路径，请重新选择";
    }
    match (task.mode, failure) {
        (Some(ImportMode::Move), Issue::Busy) => "请先关闭正在使用此目录的程序",
        (Some(ImportMode::Move), Issue::Unsupported | Issue::UnsafePath | Issue::Limit) => {
            "此目录不符合移动条件。跨盘或无法检查的来源可选择复制。"
        }
        (Some(ImportMode::Move), Issue::Review) if task.step == Step::Confirm => "请重新确认移动",
        _ => issue(failure),
    }
}

fn password_field(task: &Task) -> Option<Field> {
    if matches!(
        task.network_error,
        Some(
            wdeck_protocol::NetworkError::Password
                | wdeck_protocol::NetworkError::Denied
                | wdeck_protocol::NetworkError::Vault
        )
    ) {
        Some(Field::new("network-password", "输入连接密码并重试").password())
    } else if matches!(task.issue, Some(Issue::NeedPassword | Issue::BadPassword)) {
        Some(Field::new("password", "输入密码并重试").password())
    } else {
        None
    }
}

fn create_retry(task: &Task) -> Field {
    button(
        "retry-create",
        if task.needs_move_check() {
            "重新核对移动来源"
        } else {
            "重新核对并创建任务"
        },
    )
    .unavailable_if(selected_source_kind(task).is_none(), RESELECT_SOURCE)
}

fn prepare_retry(task: &Task) -> Field {
    let missing_scope = task
        .prepared
        .as_ref()
        .is_some_and(|job| job_source_kind(task, job).is_none());
    button(
        "retry",
        if task.needs_move_check() {
            "重新核对移动来源"
        } else if task.remote.is_some() {
            "重试导入"
        } else {
            "重新准备文件"
        },
    )
    .unavailable_if(missing_scope, RESELECT_SOURCE)
}

pub(crate) fn failure_title(task: &Task) -> &'static str {
    if task.step == Step::Preparing && password_field(task).is_some() {
        "导入需要密码"
    } else {
        "导入未完成"
    }
}

pub(crate) fn sample_confirmation(task: &Task) -> Page {
    let mut page = Page::new(format!("network-resume/{}", task.id), "验证片段并继续？")
        .style(Style::Confirm)
        .note("SMB 无法确认整个文件版本，普通重试会完整读取。未抽到的改动可能让新旧数据混在一起。");
    if let Some(progress) = task.download_status {
        if progress.durable > 0 {
            page.push(
                Field::new("resume-retained", "预计可复用")
                    .note(byte_label(Some(progress.durable)))
                    .readonly(),
            );
        }
        if let Some(total) = progress.total {
            page.push(
                Field::new("resume-needed", "预计至少读取")
                    .note(byte_label(Some(total.saturating_sub(progress.durable))))
                    .readonly(),
            );
        }
    }
    page.push(Field::new("sample-back", "返回").cancel());
    page.push(Field::new("sample-confirm", "验证后继续").confirm(Emphasis::Warning));
    page.revision = task.revision;
    page
}

fn sample_retry(task: &Task) -> Option<Field> {
    (task.remote.is_some()
        && task.step == Step::Preparing
        && task.issue.is_some()
        && !task.recheck_failed
        && task.download_status.is_none_or(|status| !status.completed)
        && !matches!(task.issue, Some(Issue::NeedPassword | Issue::BadPassword))
        && task.prepared.as_ref().is_some_and(|job| {
            matches!(job.state, JobState::Pending | JobState::Waiting) && job.source_kind.is_some()
        }))
    .then(|| {
        button("sample-retry", "验证片段并继续")
            .note("来源需登录时，先在文件管理的原连接上重新登录")
    })
}

fn retained_text(task: &Task) -> Option<String> {
    task.download_status
        .filter(|value| !value.completed && value.durable > 0)
        .map(|value| format!("已保留 {}，重试时核对", byte_label(Some(value.durable))))
}

pub(crate) fn failure(task: &Task, can_sample: bool, in_operation: bool) -> Page {
    let issue = task.issue.expect("a failure dialog requires an issue");
    let mut page = Page::new(format!("import-failure/{}", task.id), failure_title(task))
        .style(Style::Dialog)
        .note(task_issue(task, issue));
    page.revision = task.revision;
    let phase = match task.step {
        Step::Preparing if task.recheck_failed => "复核导入位置",
        Step::Creating => "核对导入位置",
        Step::Preparing => match task.mode {
            Some(ImportMode::Copy) if task.remote.is_some() => "下载或校验文件",
            Some(ImportMode::Copy) => "复制或校验文件",
            Some(ImportMode::ExtractRar) => "读取或解包 RAR",
            Some(ImportMode::Move) => "检查待移动的目录",
            None => "核对游戏资料",
        },
        Step::Confirm | Step::Publishing => "发布到游戏库",
        _ => "核对入库结果",
    };
    page.push(
        Field::new("failure-phase", "处理阶段")
            .readonly()
            .note(phase),
    );
    for (index, line) in task
        .failure_detail
        .as_deref()
        .into_iter()
        .chain(task.failure_summary.as_deref())
        .flat_map(|text| {
            let mut rest = text;
            std::iter::from_fn(move || {
                if rest.is_empty() {
                    return None;
                }
                let end = rest.char_indices().nth(24).map_or(rest.len(), |(i, _)| i);
                let line = &rest[..end];
                rest = &rest[end..];
                Some(line)
            })
        })
        .take(8)
        .enumerate()
    {
        page.push(Field::new(format!("failure-detail-{index}"), line).readonly());
    }
    let retry = match task.step {
        Step::Creating => Some(create_retry(task)),
        Step::Publishing if !in_operation && task.submitted() => {
            Some(button("reconcile", "重新核对入库"))
        }
        Step::Preparing => match password_field(task) {
            Some(field) => {
                if field.key == "password" {
                    page.push(
                        Field::new("remember", "本次会话记住密码").toggle(task.remember_password),
                    );
                }
                page.cursor = field.key.clone();
                page.push(field.primary());
                None
            }
            None => Some(prepare_retry(task)),
        },
        _ => None,
    };
    if let Some(field) = retry.filter(|field| !field.disabled) {
        page.push(field.confirm(Emphasis::Primary));
    }
    if let Some(text) = retained_text(task) {
        page.push(Field::new("download-retained", text).readonly());
    }
    if let Some(field) = can_sample.then(|| sample_retry(task)).flatten() {
        page.push(field);
    }
    // A submitted task opens directly here. Closing it returns to the
    // library, so cancellation must be reachable without a wizard behind it.
    if !in_operation && task.submitted() && task.can_cancel_import() {
        page.push(button("cancel-import", "取消导入"));
    }
    page.push(Field::new("failure-dismiss", "关闭").cancel());
    page
}

pub(crate) fn failure_link() -> Field {
    button("failure-details", "查看失败详情").child()
}

pub(crate) fn destination(task: &Task) -> Result<PathBuf> {
    wdeck_storage::game_destination(&task.category, &task.destination_name)
}

pub(super) fn local_terms(page: &mut Page, task: &Task) {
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
        Some("本地候选词"),
    );
    rows(
        page,
        task.recent_queries
            .iter()
            .enumerate()
            .map(|(index, term)| button(&format!("recent-query-{index}"), term)),
        2,
        Some("最近查询"),
    );
}

pub(super) fn rows(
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

pub(crate) fn page(
    key: &str,
    task: &Task,
    move_roots: &MoveRoots,
    metadata_running: bool,
    can_sample: bool,
) -> Page {
    let step = task.page_step();
    let move_available = task.move_available(move_roots);
    let mut page = Page::new(
        format!("{key}/{}/{:?}", task.id, step),
        if task.is_draft() {
            "添加游戏".into()
        } else {
            task.title()
        },
    )
    .style(
        if matches!(
            step,
            Step::Confirm | Step::MoveConfirm | Step::ReplaceConfirm | Step::TrashConfirm
        ) {
            Style::Confirm
        } else {
            Style::Wizard
        },
    );
    page.revision = task.revision;
    if !matches!(
        step,
        Step::Source | Step::Entry | Step::Metadata | Step::Artwork
    ) {
        page.note = status(task).into();
    }
    page.error = task
        .issue
        .map(|failure| task_issue(task, failure))
        .unwrap_or(&task.message)
        .into();
    if matches!(step, Step::Preparing | Step::Publishing) {
        // Network byte accounting belongs to ImportHeader, including during
        // metadata editing. Keep legacy counters for other operations.
        if let Some(progress) = task.progress.filter(|progress| {
            progress.download.is_none() && (progress.bytes != 0 || progress.entries != 0)
        }) {
            let label = match progress.phase {
                WorkPhase::Scan => "已扫描",
                WorkPhase::Copy if task.remote.is_some() => "已下载",
                WorkPhase::Copy => "已复制",
                WorkPhase::ReadVolumes => "已缓存",
                WorkPhase::CheckRecovery => "已复制",
                WorkPhase::Recover => "已读取恢复数据",
                WorkPhase::Reextract => "已解包",
                WorkPhase::Extract => "已解包",
                WorkPhase::VerifySource if task.mode == Some(ImportMode::ExtractRar) => {
                    "已校验分卷"
                }
                WorkPhase::VerifySource => "已校验来源",
                WorkPhase::Verify
                    if matches!(task.mode, Some(ImportMode::Copy | ImportMode::ExtractRar)) =>
                {
                    "已校验暂存"
                }
                WorkPhase::Verify => "已校验",
            };
            page.progress = format!(
                "{label} {} · {} 项",
                byte_label(Some(progress.bytes)),
                progress.entries
            );
        }
    }
    if task.in_editor() {
        if task.editing_during_prepare() {
            if page.progress.is_empty() {
                page.progress = page.note.clone();
            }
            page.note.clear();
        }
        return crate::editor::render(page, task, metadata_running);
    }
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
    page.step = match step {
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
        _ => page.steps.len() - 1,
    };
    let mut footer = Vec::new();
    match step {
        Step::Source => {
            let (start_label, mode_note) = task
                .mode
                .map_or(("选择来源", "请选择文件或目录"), source_mode);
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
                let choices = task.source_modes(move_available);
                let mut modes = choices
                    .iter()
                    .map(|&mode| {
                        let label = mode_label(mode);
                        let label = if task
                            .preview_plan
                            .is_some_and(|plan| plan.blocked(mode).is_some())
                        {
                            format!("{label} · 不可用")
                        } else {
                            label.into()
                        };
                        (crate::mode_value(mode).to_owned(), label)
                    })
                    .collect::<Vec<_>>();
                let mut selected = choices.iter().position(|mode| Some(*mode) == task.mode);
                if selected.is_none()
                    && task.mode == Some(ImportMode::Move)
                    && choices.contains(&ImportMode::Copy)
                {
                    // The empty value is display-only; changing to Copy requires an explicit choice.
                    modes.insert(0, (String::new(), "移动到库 · 不可用".into()));
                    selected = Some(0);
                }
                let mode_unavailable = if selected.is_none() {
                    Some("请重新选择来源")
                } else if choices.len() == 1 {
                    task.preview_plan
                        .and_then(|plan| plan.blocked(choices[0]))
                        .map(blocked_reason)
                } else {
                    None
                };
                page.row([
                    button("pick-source", "选择来源")
                        .child()
                        .section("文件来源")
                        .value(source.unwrap_or_default()),
                    if task.source_directory == Some(false)
                        && task.mode == Some(ImportMode::Copy)
                        && choices == [ImportMode::Copy]
                        && task.remote.is_none()
                    {
                        Field::new("mode", "复制到独立游戏目录")
                            .note("保留原文件")
                            .readonly()
                    } else if task.remote.is_some() {
                        Field::new("mode", "网络来源 · 只读")
                            .value(if task.mode == Some(ImportMode::ExtractRar) {
                                "下载并解包 RAR"
                            } else {
                                "下载到库"
                            })
                            .readonly()
                    } else {
                        Field::new("mode", "文件处理")
                            .note(mode_note)
                            .choice_with_values(modes, selected.unwrap_or(0))
                            .unavailable_if(
                                mode_unavailable.is_some(),
                                mode_unavailable.unwrap_or_default(),
                            )
                    },
                ]);
                page.push(
                    Field::new("library-root", "目标库")
                        .section("存放位置")
                        .value(task.root.to_string_lossy())
                        .readonly(),
                );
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
                        .and_then(|plan| task.mode.and_then(|mode| plan.write_bytes(mode)))
                        .or_else(|| (task.mode == Some(ImportMode::Move)).then_some(0));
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
                        .note(
                            if task.is_draft()
                                && task.move_in_scope(move_roots)
                                && task.preview_plan.is_none()
                                && task.plan_check.is_none()
                            {
                                "如需移动，请先核对来源与空间"
                            } else {
                                ""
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
                        for &mode in choices {
                            if let Some(reason) = preview.blocked(mode) {
                                page.push(
                                    Field::new(
                                        format!("plan-mode-{}", crate::mode_value(mode)),
                                        mode_label(mode),
                                    )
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
            } else if !known_kind || task.mode.is_none() {
                Some(RESELECT_SOURCE)
            } else if task.plan_check.is_some() {
                Some("正在核对导入位置")
            } else if !task
                .mode
                .is_some_and(|mode| task.source_modes(move_available).contains(&mode))
            {
                Some("文件处理方式已不可用，请重新选择来源")
            } else {
                task.preview_plan
                    .and_then(|plan| task.mode.and_then(|mode| plan.blocked(mode)))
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
            if task.discovering_entries() {
                entry_fields(&mut page, task);
            } else {
                if let Some(source) = &task.source {
                    page.path("create-source", "来源", source);
                }
                if task.issue.is_some() {
                    page.push(create_retry(task));
                } else {
                    page.note = "正在核对导入位置。".into();
                }
            }
        }
        Step::Preparing => {
            if let Some(field) = password_field(task) {
                if field.key == "password" {
                    page.push(
                        Field::new("remember", "本次会话记住密码").toggle(task.remember_password),
                    );
                } else {
                    page.push(button("retry", "使用当前连接重试").footer(Nav::Y, Emphasis::Normal));
                }
                page.cursor = field.key.clone();
                page.push(field.primary());
            } else if task.issue.is_some() {
                page.push(
                    prepare_retry(task)
                        .primary()
                        .footer(Nav::Y, Emphasis::Primary),
                );
                page.primary = "retry".into();
            }
            if let Some(field) = can_sample.then(|| sample_retry(task)).flatten() {
                page.push(field);
            }
            if task.new_import() && !task.submitted() && task.issue.is_none() {
                entry_fields(&mut page, task);
            }
        }
        Step::Entry => entry_fields(&mut page, task),
        Step::Metadata | Step::Artwork => unreachable!(),
        Step::Confirm => {
            if task.existing.is_none() {
                page.note = handling(task).into();
                if let Some(path) = &task.source {
                    page.path("origin", "来源", path);
                }
            }
            page.push(
                Field::new("final-name", "游戏名")
                    .value(&task.name)
                    .readonly(),
            );
            if task.issue == Some(Issue::Conflict) {
                if let Some(next) = &task.editor.suggested_folder {
                    page.push(button("suffix-folder", "使用自动编号").note(next));
                }
            }
            if task.new_import() {
                if let Some(platform) = task.runner.platform() {
                    page.push(
                        Field::new(
                            "platform-confirm",
                            format!("确认这是 {} 游戏", platform.label()),
                        )
                        .note("NUP 容器不区分平台")
                        .toggle(task.platform_confirmed),
                    );
                }
            }
            crate::editor::review(&mut page, task);
            if let Some(entry) = task.entry.as_deref().filter(|_| task.existing.is_none()) {
                page.path("entry-final", "启动入口", entry);
            }
            let blocked = task.new_import()
                && task.runner.platform().is_some()
                && !task.platform_confirmed
                || crate::editor::blocked(task)
                || task.name.trim().is_empty()
                || task.existing.is_none() && (task.entry.is_none() || destination(task).is_err());
            let label = if task.managed_target().is_ok_and(|x| x.is_some()) {
                "继续核对移动"
            } else if task.existing.is_some() {
                "保存资料"
            } else if task.mode == Some(ImportMode::Move) {
                "继续确认移动"
            } else {
                "确认导入"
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
                    .off(!move_available || destination(task).is_err()),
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
            page.note = "整个旧目录将移至回收站，不合并文件。".into();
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
                if task.mode == Some(ImportMode::ExtractRar) {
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
                .filter(|_| matches!(task.mode, Some(ImportMode::Copy | ImportMode::ExtractRar)))
            {
                let sources = wdeck_storage::cleanup_sources(job, move_roots);
                if !sources.is_empty() {
                    page.note = if task.mode == Some(ImportMode::Copy) {
                        "清理复制前的原件？"
                    } else {
                        "清理原压缩分卷？"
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
                if task.single_package() {
                    page.note = "已保留原文件".into();
                } else if job.prepared.as_ref().is_some_and(|p| p.archive_recovered()) {
                    page.note = "已用恢复数据解包并通过校验，原压缩包和恢复卷已保留".into();
                } else {
                    page.note = "已保留原件".into();
                }
            }
        }
        Step::Review if task.mode == Some(ImportMode::Move) => {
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
    if task.import_failed() {
        page.push(failure_link());
    }
    if task
        .relocation
        .as_ref()
        .is_some_and(|g| g.managed.is_some())
        && (step == Step::Confirm
            || task.issue.is_some() && matches!(step, Step::Creating | Step::Preparing))
    {
        footer.push(button("back", "返回编辑").footer(Nav::X, Emphasis::Normal));
    }
    if task.submitted() && step == Step::Confirm {
        page.push(button("edit-submission", "修改资料"));
    }
    if task.issue.is_some()
        && task.relocation.is_none()
        && task.existing.is_none()
        && matches!(step, Step::Creating | Step::Preparing | Step::Confirm)
    {
        page.push(button("reopen-plan", "保留资料并重选处理方式"));
    }
    if matches!(
        step,
        Step::Artwork | Step::MoveConfirm | Step::ReplaceConfirm | Step::TrashConfirm
    ) || step == Step::Metadata && task.existing.is_none()
        || step == Step::Confirm && task.relocation.is_none()
    {
        footer.push(if step == Step::Confirm && task.new_import() {
            button(
                "back",
                if task.submitted() {
                    "关闭"
                } else {
                    "返回修改"
                },
            )
            .cancel()
        } else {
            button("back", "上一步").footer(Nav::X, Emphasis::Normal)
        });
    }
    let can_close = (page.style != Style::Confirm
        && !matches!(step, Step::Cancelling | Step::Trashing | Step::TrashConfirm))
        || (step == Step::Confirm && task.relocation.is_some());
    if can_close
        && (!task.new_import() || matches!(step, Step::Done | Step::Review))
        && !task
            .prepared
            .as_ref()
            .is_some_and(|job| job.state == JobState::Publishing)
    {
        let (nav, tone) = match step {
            Step::Done => (Nav::Y, Emphasis::Primary),
            Step::Review => (Nav::Lb, Emphasis::Normal),
            _ if page.dialog() => (Nav::B, Emphasis::Normal),
            _ => (Nav::Lb, Emphasis::Warning),
        };
        footer.push(
            button(
                "close",
                if matches!(step, Step::Done | Step::Review) {
                    "关闭"
                } else if task.relocation.is_some() {
                    "取消移动"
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
        step,
        Step::Source
            | Step::Entry
            | Step::Metadata
            | Step::Artwork
            | Step::Confirm
            | Step::MoveConfirm
    ) {
        if let Some(field) = page.fields.iter_mut().find(|f| f.key == page.primary) {
            let emphasis = if step == Step::MoveConfirm {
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
    if step == Step::Confirm {
        page.cursor = "final-name".into();
    }
    page
}

pub(super) fn entry_fields(page: &mut Page, task: &Task) {
    use crate::entry::PAGE;
    page.title = "选择启动文件".into();
    let manual = task
        .prepared
        .as_ref()
        .and_then(|j| j.prepared.as_ref())
        .is_some_and(|p| p.entries.is_empty());
    let offset = task.editor.entry_offset;
    let mut rows = task.entry_options().enumerate().skip(offset).peekable();
    page.note = if manual {
        if rows.peek().is_none() {
            "所选范围内没有文件，请更换来源"
        } else {
            "请选择启动文件"
        }
    } else if task.discovering_entries()
        || task.collecting_entries() && task.mode == Some(ImportMode::Copy)
    {
        if rows.peek().is_some() {
            "文件校验完成后可入库"
        } else if task.discovery_finished {
            "未找到常见启动文件，等待文件清单"
        } else {
            "正在查找启动文件"
        }
    } else if rows.peek().is_none() {
        "正在处理文件"
    } else {
        ""
    }
    .into();
    if manual && rows.peek().is_some() {
        page.push(
            Field::new("runner", "运行器")
                .choice(["Proton", "Linux 本地", "Java"], runner_index(task.runner)),
        );
    }
    for (index, (path, kind)) in rows.by_ref().take(PAGE) {
        let label = path.file_name().unwrap_or_default().to_string_lossy();
        let mut row = Field::new(format!("entry-file-{index}"), label)
            .action()
            .note(path.to_string_lossy())
            .value(
                kind.map(super::runner_for)
                    .map(runner_label)
                    .unwrap_or_default(),
            );
        if task.entry.as_deref() == Some(path) {
            row = row.primary();
            page.cursor.clone_from(&row.key);
        }
        page.push(row);
    }
    if offset > 0 {
        page.push(button("entries-prev", "上一页"));
    }
    if rows.next().is_some() {
        page.push(button("entries-next", "下一页"));
    }
    if task.step == Step::Entry {
        page.push(button("reopen-plan", "更换文件来源"));
    }
}

pub(crate) fn runner_label(runner: Runner) -> &'static str {
    match runner {
        Runner::Proton => "Proton",
        Runner::Native => "Linux 本地",
        Runner::Steam => "Steam",
        Runner::Java => "Java",
        Runner::Emulated(p) => p.runner_name(),
    }
}

pub(crate) fn runner_index(runner: Runner) -> usize {
    match runner {
        Runner::Proton | Runner::Steam | Runner::Emulated(_) => 0,
        Runner::Native => 1,
        Runner::Java => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Slot;
    use wdeck_metadata::{ImageCandidate, ImageKind, MatchBasis, WorkCandidate};

    fn field<'a>(page: &'a Page, key: &str) -> &'a Field {
        page.fields.iter().find(|field| field.key == key).unwrap()
    }

    #[test]
    fn source_and_artwork_pair_related_controls_and_keep_permissions() {
        let mut task = Task::new("/library".into());
        task.source = Some("/download/Game".into());
        task.source_directory = Some(true);
        task.mode = Some(ImportMode::Copy);
        let roots = MoveRoots::default();
        let source = page(&crate::task_key(task.id), &task, &roots, false, false);
        assert_eq!(field(&source, "pick-source").section, "文件来源");
        assert_eq!(field(&source, "library-root").section, "存放位置");
        assert!(!source.accepts(source.revision, "library-root", ""));
        assert!(!source.accepts(source.revision, "pick-root", ""));
        assert!(source.field("vn-folder").is_none());
        assert!(field(&source, "mode").inline);
        assert!(source.field("close").is_none());
        assert!(!field(&source, "start").inline);
        assert!(source.accepts(source.revision, "mode", "1"));
        assert!(source.accepts(source.revision, "start", ""));

        task.switch(2);
        task.art.icon = "/artwork/icon.png".into();
        let artwork = page("import:test", &task, &roots, false, false);
        assert_eq!(artwork.step, 2);
        assert!(field(&artwork, "local-cover").checked(""));
        assert!(field(&artwork, "show-icon").checked(""));
        assert_eq!(field(&artwork, "tab-prev").footer.unwrap().nav, Nav::Lb);
        assert_eq!(field(&artwork, "tab-next").footer.unwrap().nav, Nav::Rb);
        assert_eq!(field(&artwork, "back").footer.unwrap().nav, Nav::B);
        assert_eq!(field(&artwork, "confirm").footer.unwrap().nav, Nav::Y);
        assert!(artwork.field("close").is_none());
        assert_eq!(artwork.primary, "confirm");
    }

    #[test]
    fn source_modes_use_stable_values_and_reject_removed_or_unavailable_modes() {
        let roots = MoveRoots::default();
        let mut task = Task::new("/library".into());
        let empty = page("import:test", &task, &roots, false, false);
        assert!(!empty.accepts(empty.revision, "start", ""));
        for value in ["0", "1", "2", "3"] {
            assert!(!empty.accepts(empty.revision, "mode", value));
        }
        assert!(empty.field("library-root").is_some());

        for (source, directory, mode, accepted) in [
            ("/download/Game", true, ImportMode::Copy, "1"),
            (
                "/download/Game.part1.rar",
                false,
                ImportMode::ExtractRar,
                "2",
            ),
        ] {
            task.source = Some(source.into());
            task.source_directory = Some(directory);
            task.mode = Some(mode);
            let rendered = page("import:test", &task, &roots, false, false);
            for value in ["0", "1", "2", "3"] {
                assert_eq!(
                    rendered.accepts(rendered.revision, "mode", value),
                    value == accepted
                );
            }
            assert!(rendered.accepts(rendered.revision, "start", ""));
            assert!(!serde_json::to_string(&rendered)
                .unwrap()
                .contains("原地登记"));
        }

        task.source = Some("/download/Game.exe".into());
        task.source_directory = Some(false);
        task.mode = Some(ImportMode::Copy);
        let single = page("import:test", &task, &roots, false, false);
        for value in ["0", "1", "2", "3"] {
            assert!(!single.accepts(single.revision, "mode", value));
        }
        assert!(single.accepts(single.revision, "start", ""));

        task.mode = Some(ImportMode::Move);
        let stale = page("import:test", &task, &roots, false, false);
        assert!(!stale.accepts(stale.revision, "start", ""));
        assert!(stale.accepts(stale.revision, "mode", "1"));
        assert!(!stale.accepts(stale.revision, "mode", "3"));
        assert!(!stale.accepts(stale.revision, "mode", ""));
        assert_eq!(task.mode, Some(ImportMode::Move));
        assert_eq!(create_retry(&task).label, "重新核对移动来源");
        assert_eq!(prepare_retry(&task).label, "重新核对移动来源");
        task.mode = None;
        let missing = page("import:test", &task, &roots, false, false);
        assert!(!missing.accepts(missing.revision, "start", ""));
    }

    #[test]
    fn blocked_plan_keeps_selected_mode_and_disables_start() {
        let mut task = Task::new("/library".into());
        task.source = Some(PathBuf::from(format!("/missing-import-source-{}", task.id)));
        task.source_directory = Some(true);
        task.mode = Some(ImportMode::Copy);
        let roots = MoveRoots::default();
        task.preview_plan = Some(wdeck_storage::preview_import(
            task.source.as_deref().unwrap(),
            &task.root,
            &roots,
            false,
            &wdeck_storage::Cancellation::default(),
        ));
        let rendered = page("import:test", &task, &roots, false, false);
        assert!(!rendered.accepts(rendered.revision, "start", ""));
        assert!(rendered.field("plan-mode-1").is_some());
        assert_eq!(field(&rendered, "mode").choice_index("1"), Some(0));
        assert!(!rendered.accepts(rendered.revision, "mode", "1"));
        assert!(matches!(
            &field(&rendered, "mode").control,
            wdeck_protocol::Control::Choice { items, index: 0 }
                if items == &["复制到库 · 不可用"]
        ));
    }

    #[test]
    fn blocked_preparation_distinguishes_waiting_credentials_and_volumes() {
        let mut task = Task::new("/games".into());
        task.step = Step::Preparing;
        task.issue = Some(Issue::NeedPassword);
        assert_eq!(status(&task), "等待密码");
        let password = page("import:test", &task, &MoveRoots::default(), false, false);
        assert!(!field(&password, "password").keep_edit);
        assert!(password.field("query").is_none());
        task.issue = Some(Issue::MissingVolume);
        assert_eq!(status(&task), "等待补齐分卷");
        let volume = page("import:test", &task, &MoveRoots::default(), false, false);
        assert!(volume.field("retry").is_some() && volume.field("password").is_none());
    }

    #[test]
    fn failure_dialog_can_request_a_secret_and_contains_only_approved_diagnostics() {
        let mut task = Task::new("/fixtures/private-library".into());
        task.source = Some("/fixtures/private-source/locked.rar".into());
        task.message = "internal message with sensitive text".into();
        task.mode = Some(ImportMode::ExtractRar);
        task.step = Step::Preparing;
        task.issue = Some(Issue::BadPassword);
        task.failure_detail = Some("压缩包密码未能解锁档案".into());
        let dialog = failure(&task, false, false);
        assert_eq!(dialog.title, "导入需要密码");
        assert_eq!(dialog.cursor, "password");
        assert!(matches!(
            dialog.field("password").unwrap().control,
            wdeck_protocol::Control::Text { secret: true, .. }
        ));
        assert!(dialog.field("password").unwrap().value.is_empty());
        assert!(dialog.accepts(dialog.revision, "failure-dismiss", ""));
        let data = serde_json::to_string(&dialog).unwrap();
        assert!(data.contains("压缩包密码未能解锁档案"));
        for private in ["private-library", "private-source", "sensitive text"] {
            assert!(!data.contains(private));
        }
    }

    #[test]
    fn metadata_fields_opt_into_renewal_for_the_same_task_and_value() {
        let roots = MoveRoots::default();
        let mut task = Task::new("/library".into());
        task.step = Step::Metadata;
        task.query = "original query".into();
        let key = crate::task_key(task.id);
        let initial = page(&key, &task, &roots, false, false);
        assert!(field(&initial, "query").keep_edit);
        assert!(initial.field("query-id").is_none());
        task.bump();
        task.message = "fixture read finished".into();
        let refreshed = page(&key, &task, &roots, false, false);
        assert_eq!(initial.id, refreshed.id);
        assert_ne!(initial.revision, refreshed.revision);
        assert!(initial.preserves_edit(&refreshed, "query"));
        let mut other = Task::new("/library".into());
        other.step = Step::Metadata;
        let replaced = page(&crate::task_key(other.id), &other, &roots, false, false);
        assert_ne!(initial.id, replaced.id);
    }

    #[test]
    fn import_phase_distinguishes_read_only_scans_from_writes() {
        let mut task = Task::new("/library".into());
        task.step = Step::Preparing;
        let roots = MoveRoots::default();
        for (mode, phase, note, counter) in [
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
            task.mode = Some(mode);
            task.progress = Some(wdeck_storage::Progress {
                total: None,
                phase,
                bytes: 4096,
                entries: 2,
                download: None,
            });
            let rendered = page("import:test", &task, &roots, false, false);
            assert_eq!(status(&task), note);
            assert_eq!(rendered.progress, format!("{counter} 4.0 KiB · 2 项"));
        }
        assert_eq!(
            source_mode(ImportMode::Move),
            ("检查待移动目录", "核对新旧路径并确认后才移动")
        );
    }

    #[test]
    fn metadata_results_fill_the_right_column_without_reordering() {
        let mut task = Task::new("/library".into());
        task.step = Step::Metadata;
        task.editor.provider = Some(wdeck_metadata::Provider::Vndb);
        task.editor
            .searches
            .entry(wdeck_metadata::Provider::Vndb)
            .or_default()
            .works = (0..3)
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
        let rendered = page("import:test", &task, &MoveRoots::default(), false, false);
        assert_eq!(rendered.fields[0].key, "query");
        assert_eq!(rendered.sources, 5);
        assert_eq!(rendered.fields[rendered.sources + 1].key, "search-vndb");
        assert!(field(&rendered, "source-vndb").primary);
        assert!(rendered.field("search-steam").is_none());
        assert!(rendered.field("maker").is_none());
        let candidates: Vec<_> = rendered
            .fields
            .iter()
            .filter(|field| field.key.starts_with("work-"))
            .map(|field| (field.key.as_str(), field.inline))
            .collect();
        assert_eq!(
            candidates,
            [("work-0", false), ("work-1", false), ("work-2", false)]
        );
    }

    #[test]
    fn confirmation_steps_keep_full_width_paths_and_safety_controls() {
        let mut task = Task::new("/library".into());
        task.source = Some("/download/Game".into());
        task.entry = Some("Game.exe".into());
        task.mode = Some(ImportMode::Move);
        task.name = "作品".into();
        let roots = MoveRoots::default();
        for (step, path, primary) in [
            (Step::Confirm, "origin-0", "confirm"),
            (Step::MoveConfirm, "move-source-0", "confirm-move"),
        ] {
            task.step = step;
            let rendered = page("import:test", &task, &roots, false, false);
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
        let reveal = page("import:test", &task, &roots, false, false);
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
