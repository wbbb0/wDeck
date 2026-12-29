use super::*;
use wdeck_protocol::ExeFeedback;

fn bytes(n: u64) -> String {
    if n.is_multiple_of(1024 * 1024 * 1024) && n != 0 {
        format!("{} GiB", n / (1024 * 1024 * 1024))
    } else if n.is_multiple_of(1024 * 1024) {
        format!("{} MiB", n / (1024 * 1024))
    } else {
        format!("{:.1} MiB（{} 字节）", n as f64 / 1048576.0, n)
    }
}

fn explain(limit: PeLimit) -> String {
    let max = limit.maximum();
    let data = |label, n| format!("{label}为 {}，上限为 {}", bytes(n), bytes(max));
    match limit {
        PeLimit::File(n) => data("文件大小", n),
        PeLimit::Resources(n) => data("资源区大小", n),
        PeLimit::Frame(n) => data("单帧大小", n),
        PeLimit::IconBytes(n) => data("图标累计检查量", n),
        PeLimit::Groups(n) => format!("图标组数量为 {n}，上限为 {max}"),
        PeLimit::GroupFrames(n) => format!("组内帧数为 {n}，上限为 {max}"),
        PeLimit::Frames(n) => format!("需检查至少 {n} 帧，上限为 {max}"),
    }
}

impl Task {
    pub(crate) fn retry_icon(&self) -> bool {
        self.icons.terminal.is_none()
            && self.icons.limit.is_none()
            && (self.icons.waiting.is_some()
                || matches!(self.probe, Probe::Failed(_))
                || self.existing.is_some() && self.probe == Probe::Idle)
    }

    pub(crate) fn exe_feedback(&self) -> Option<ExeFeedback> {
        use sha2::{Digest, Sha256};
        if !self.can_inspect_pe() {
            return None;
        }
        if !self.in_gallery() {
            return (self.icons.notice != 0).then_some(ExeFeedback::Available(self.icons.notice));
        }
        let entry = self
            .entry
            .as_ref()
            .or_else(|| self.existing.as_ref().map(|e| &e.entry))?;
        let name = entry.file_name()?.to_string_lossy();
        let (title, message, automatic) = match self.icons.limit {
            Some(Limit::Network(n, cap)) => {
                let why = if cap == EXE_PREVIEW_LIMIT {
                    format!("网络预读上限为 {}", bytes(cap))
                } else {
                    format!(
                        "本次导入累计预读上限为 {}，剩余 {}",
                        bytes(DRAFT_LIMIT),
                        bytes(cap)
                    )
                };
                (
                    "暂时无法提取 EXE 图标",
                    format!(
                        "{name} 为 {}，{why}。文件下载完成后，若仍在编辑资料，将自动提取。",
                        bytes(n)
                    ),
                    true,
                )
            }
            Some(Limit::Pe(reason)) => (
                "无法提取 EXE 图标",
                format!("{name} 的{}。", explain(reason)),
                true,
            ),
            None => {
                let pe = &self.pe.as_ref()?.evidence;
                if pe.icon_limits.is_empty() {
                    return None;
                }
                let reasons = pe
                    .icon_limits
                    .iter()
                    .map(|&limit| explain(limit))
                    .collect::<Vec<_>>()
                    .join("。");
                let empty = pe.icon_groups.is_empty();
                (
                    if empty {
                        "无法提取 EXE 图标"
                    } else {
                        "部分 EXE 图标无法读取"
                    },
                    format!("{name} 的{reasons}。"),
                    empty,
                )
            }
        };
        let mut hash = Sha256::new();
        hash.update(self.id.as_bytes());
        hash.update(entry.as_os_str().as_encoded_bytes());
        // The formal copy can have a different job generation from the
        // pre-read. Bind PE limits to inspected bytes, not to that transition.
        if let Some(binding) = self
            .icons
            .terminal
            .as_ref()
            .map(|old| &old.binding)
            .or_else(|| self.pe.as_ref().map(|pe| &pe.evidence.binding))
        {
            let (length, digest) = binding.version();
            hash.update(length.to_le_bytes());
            hash.update(digest);
        } else if let Some(job) = &self.prepared {
            hash.update(job.generation.to_le_bytes());
        }
        hash.update(message.as_bytes());
        let id = u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap());
        Some(ExeFeedback::Limit {
            id,
            title: title.into(),
            message,
            automatic,
            request: self.icons.request,
        })
    }
}
