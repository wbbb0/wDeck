//! Bind the confirmation to attempts and effects, never to transfer counters.
//! Only the actor can turn a Firefox reservation into a runnable download.
use super::*;

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ExitReview {
    tasks: Vec<(Uuid, u64, String, &'static str)>,
    pending: Vec<Uuid>,
    browser: bool,
}

impl ExitReview {
    pub(crate) fn affected(&self) -> bool {
        !self.tasks.is_empty()
    }

    pub(crate) fn append(&self, page: &mut Page, keep_apps: bool) {
        for (i, (_, _, name, effect)) in self.tasks.iter().enumerate() {
            let mut field = Field::new(format!("exit.download.{i}"), name)
                .note(*effect)
                .readonly();
            if i == 0 {
                field = field.section("wDeck 下载");
            }
            page.push(field);
        }
        if !self.pending.is_empty() {
            page.push(
                Field::new(
                    "exit.pending",
                    format!("{} 项 Firefox 请求待确认", self.pending.len()),
                )
                .note("请求会保留，不会自动开始下载")
                .readonly(),
            );
        }
        if self.browser {
            page.push(
                Field::new("exit.firefox", "Firefox 下载")
                    .note(if keep_apps {
                        "仍由 Firefox 管理，重新连接后核对状态"
                    } else {
                        "退出浏览器可能中断下载，请先在 Firefox 中核对"
                    })
                    .readonly(),
            );
        }
    }
}

impl Core {
    pub(crate) fn download_review(&self) -> ExitReview {
        ExitReview {
            tasks: self
                .downloads
                .tasks
                .iter()
                .filter_map(|t| {
                    let detail = t.exit_detail()?;
                    Some((t.id(), t.record.attempt, t.record.name.clone(), detail))
                })
                .collect(),
            pending: self
                .browser_downloads
                .intents()
                .iter()
                .map(|i| i.id)
                .collect(),
            browser: self.firefox_observed(),
        }
    }

    pub(crate) fn download_exit_blocker(&self) -> Option<&'static str> {
        if self.browser_downloads.exit_busy() || self.downloads.locations != 0 {
            return Some("请等待 Firefox 操作或下载目录检查完成");
        }
        if self.pages.reviewing_download_rule()
            || !self.download_ui.draft.url.is_empty()
            || !self.download_ui.draft.name.is_empty()
            || self.download_ui.draft.replacement.is_some()
        {
            return Some("请先处理下载链接或 Firefox 扩展的规则草稿");
        }
        if self.downloads.pending_write() {
            return Some("请等待下载保存、清理或恢复完成");
        }
        None
    }

    pub(crate) fn freeze_downloads(&mut self) -> Result<(), &'static str> {
        self.check_browser_handoffs()
            .map_err(|_| "无法核实 Firefox 下载请求，请检查下载管理")?;
        self.close_browser_offers();
        // Keep the existing management instance usable on cancellation.
        // Only the user can resume a paused attempt.
        self.downloads.closing = true;
        Ok(())
    }

    pub(crate) fn pause_for_exit(&mut self) {
        self.downloads.pause(None);
        self.downloads.schedule(&self.db);
    }
}
