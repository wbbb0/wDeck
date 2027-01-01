use super::*;
use members::Back;

pub(crate) fn amount(bytes: u64) -> String {
    let (scale, unit) = if bytes >= 1 << 30 {
        (1 << 30, "GiB")
    } else if bytes >= 1 << 20 {
        (1 << 20, "MiB")
    } else if bytes >= 1 << 10 {
        (1 << 10, "KiB")
    } else {
        return format!("{bytes} B");
    };
    format!("{:.2} {unit}", bytes as f64 / f64::from(scale))
}

fn picker(mut content: PatchPicker, error: &str) -> Page {
    if !error.is_empty() {
        content.note = error.into();
    }
    let mut page = Page::new("patch.picker", &content.title);
    page.patch = Some(Box::new(content));
    page
}

fn progress(name: &str, message: &str) -> Page {
    Page::new("patch.progress", "安装补丁")
        .note(name)
        .fields([Field::new("back", "返回").cancel()])
        .waiting(message)
}

impl Draft {
    fn summary(&self) -> Result<Page> {
        let source = self.source.as_ref().context("missing patch source")?;
        let target = self.target.as_ref().context("missing patch target")?;
        let subdirectory = self.subdirectory.as_ref().map(|(path, _)| path.as_path());
        let path =
            subdirectory.map_or_else(|| target.path().to_path_buf(), |p| target.path().join(p));
        Ok(preview::summary(
            &self.name,
            source.path(),
            &self.members.path(source.index())?,
            &path,
            subdirectory,
            source.input_bytes(),
            self.approved.as_deref(),
        ))
    }

    fn page(&self) -> Result<Page> {
        let name = &self.name;
        let mut page = match &self.screen {
            Screen::Entering | Screen::Checking(_) => progress(name, "正在检查 Steam 游戏…"),
            Screen::Scanning(_) => progress(name, "正在读取完整补丁目录…"),
            Screen::Previewing(_) => progress(name, "正在核对写入计划…"),
            Screen::VerifyingTarget(_) => progress(name, "正在核对安装目录…"),
            Screen::Source => picker(self.browse.picker(self.ticket, name, PatchMode::Source), &self.error),
            Screen::Target => picker(self.destination.picker(self.ticket, name, PatchMode::Target), &self.error),
            Screen::Members => {
                let source = self.source.as_ref().context("missing patch source")?;
                let file = source.path().file_name().unwrap_or_default().to_string_lossy();
                picker(self.members.show(source.index(), self.ticket, &file)?, &self.error)
            }
            Screen::ConfirmClear { .. } => Page::new("patch.clear", "清空选择并返回？")
                .style(Style::Confirm)
                .note("离开本层后需要重新勾选补丁内容。")
                .fields([
                    Field::new("back", "继续选择").cancel(),
                    Field::new("patch.clear", "清空并返回").confirm(Emphasis::Warning),
                ]),
            Screen::Preview => self.summary()?,
            Screen::Details(details) => details.page(self.approved.as_ref().context("missing patch preview")?),
            Screen::Password => {
                let mut password = Field::new("patch.password", "压缩包密码").password();
                password.control = Control::Text { secret: true, limit: 508 };
                Page::new("patch.password", "输入压缩包密码").note(name)
                    .fields([password, Field::new("back", "返回").cancel()])
            }
            Screen::Review(_) => Page::new("patch.review", "请核实上次安装")
                .note("上次安装未正常结算，请先在 Steam 中验证游戏文件。确认后只清除任务标记，不会恢复或删除任何文件。")
                .fields([
                    Field::new("back", "返回").cancel(),
                    Field::new("patch.ack", "已核实，返回").confirm(Emphasis::Warning),
                ]),
            Screen::Installing(_) => Page::new("patch.installing", "正在安装补丁")
                .note(name)
                .fields([
                    Field::new("patch.state", "正在校验、暂存并写入文件")
                        .note("返回后会继续安装。停止操作不会撤销已经写入的文件。").readonly(),
                    Field::new("back", "后台运行").cancel(),
                    Field::new("patch.stop", "停止安装").action().footer(Nav::Select, Emphasis::Warning),
                ]),
            Screen::Success(text) => Page::new("patch.result", "补丁安装完成")
                .note(text).fields([Field::new("back", "返回").cancel()]),
            Screen::Finished => Page::new("patch.result", "补丁安装结果")
                .note(name).fields([Field::new("back", "返回").cancel()]),
        };
        page.revision = self.ticket.revision;
        if page.patch.is_none() {
            page.error.clone_from(&self.error);
        }
        Ok(page)
    }

    fn members_back(&mut self, clear: bool) -> Next {
        match self.members.back(clear) {
            Back::Up => self.step(Screen::Members),
            Back::Ask => self.step(Screen::ConfirmClear { exit: false }),
            Back::Exit => return self.back_to_source(),
        }
        Next::Show
    }

    pub(super) fn back(&mut self, core: &mut Core, cancel: bool) -> Result<Next> {
        match &mut self.screen {
            Screen::Source | Screen::Target => return self.browse_back(core, cancel),
            Screen::Members if cancel && self.members.has_selection() => {
                self.step(Screen::ConfirmClear { exit: true })
            }
            Screen::Members if cancel => return Ok(self.back_to_source()),
            Screen::Members => return Ok(self.members_back(false)),
            Screen::ConfirmClear { .. } => self.step(Screen::Members),
            Screen::Details(details) => {
                if !details.back() {
                    self.step(Screen::Preview);
                }
            }
            Screen::Preview => {
                self.approved = None;
                self.step(Screen::Members);
            }
            Screen::VerifyingTarget(_) => self.step(Screen::Target),
            Screen::Previewing(id) => {
                core.patch_jobs.cancel(*id);
                self.step(Screen::Members);
            }
            Screen::Scanning(id) => {
                core.patch_jobs.cancel(*id);
                return Ok(self.back_to_source());
            }
            Screen::Password => return Ok(self.back_to_source()),
            // The read is cancelled on actual retirement. A failed return
            // keeps the previous step live. The writer belongs to Jobs.
            _ => return Ok(Next::Leave),
        }
        Ok(Next::Show)
    }

    fn field(&mut self, core: &mut Core, key: &str, value: String) -> Result<Next> {
        if key == "back" {
            return self.back(core, false);
        }
        match (&mut self.screen, key) {
            (Screen::Password, "patch.password") => {
                let password = Arc::new(SessionPassword::new(value)?);
                self.scan(core, Some(password))?;
            }
            (Screen::Preview, "patch.install") => return self.install(core),
            (Screen::Preview, "patch.target") => {
                let target = self.target.as_ref().context("missing patch target")?;
                let root = Location {
                    path: target.path().to_owned(),
                    check: None,
                };
                self.destination = Default::default();
                self.step(Screen::Target);
                return self.list(core, root, 0);
            }
            (Screen::Preview, "patch.details") => {
                let details =
                    preview::Details::new(self.approved.as_ref().context("missing patch preview")?);
                self.step(Screen::Details(details));
            }
            (Screen::Details(details), _) => {
                details.act(
                    self.approved.as_ref().context("missing patch preview")?,
                    key,
                );
            }
            (Screen::ConfirmClear { exit: true }, "patch.clear") => {
                return Ok(self.back_to_source())
            }
            (Screen::ConfirmClear { exit: false }, "patch.clear") => {
                return Ok(self.members_back(true))
            }
            (Screen::Review(id), "patch.ack")
                if core.patch_jobs.review(self.install) == Some(*id) =>
            {
                core.acknowledge_patch_review(*id)?;
                self.step(Screen::Finished);
                return Ok(Next::Leave);
            }
            (Screen::Installing(id), "patch.stop")
                if core.patch_jobs.running(self.install) == Some(*id) =>
            {
                core.patch_jobs.cancel(*id);
                self.error = "正在停止，请等待当前文件处理完成".into();
            }
            _ => return Ok(Next::Ignore),
        }
        Ok(Next::Show)
    }
}

impl Core {
    pub(crate) fn patch_page(&self, install: Uuid, request: u64) -> Page {
        self.patches
            .drafts
            .get(&install)
            .filter(|d| d.ticket.request == request)
            .and_then(|d| d.page().ok())
            .unwrap_or_else(|| {
                Page::new("patch.expired", "补丁向导已失效")
                    .fields([Field::new("back", "返回").cancel()])
            })
    }

    pub(crate) fn patch_back(&mut self, install: Uuid, request: u64) -> Result<()> {
        self.patch_field(install, request, "back", String::new())
    }

    pub(crate) fn patch_field(
        &mut self,
        install: Uuid,
        request: u64,
        key: &str,
        value: String,
    ) -> Result<()> {
        if !self.patches.drafts.get(&install).is_some_and(|d| {
            d.ticket.request == request && d.epoch == self.focus.epoch && self.patch_active(d)
        }) {
            return Ok(());
        }
        self.with_patch(install, |core, draft| draft.field(core, key, value))
    }
}
