//! Firefox only reports a basename. The user chooses a local file, and
//! Files supplies the directory identity and inode to check again on return.
use super::{now_ns, State, SECOND};
use crate::{
    file_requests::Check,
    pages::{
        self,
        download::{files::DownloadAction, Screen},
        View, DOWNLOADS,
    },
    Core, PickedPath, Role,
};
use anyhow::Result;
use crossbeam_channel::{bounded, Receiver, TryRecvError};
use uuid::Uuid;

pub(super) struct Selection {
    owner: String,
    target: (Uuid, u64, u64),
    until: u64,
    patch: bool,
    check: Option<Check>,
    result: Option<(u64, Receiver<Option<PickedPath>>)>,
}
impl State {
    pub(crate) fn completed_file(
        &self,
        id: Uuid,
        generation: u64,
        revision: u64,
    ) -> Option<&super::model::Task> {
        self.service.list.row(id).filter(|t| {
            t.generation == generation
                && t.revision == revision
                && !t.offline
                && t.exists
                && t.state == super::model::TaskState::Completed
                && !t.name.to_ascii_lowercase().ends_with(".part")
        })
    }
    pub(crate) fn defer_selection(
        &mut self,
        check: Check,
        target: (Uuid, u64, u64),
        patch: bool,
        owner: String,
    ) {
        self.service.selected = Some(Selection {
            owner,
            target,
            patch,
            until: now_ns() + 8 * SECOND,
            check: Some(check),
            result: None,
        });
    }
}
impl Core {
    pub(super) fn apply_browser_file(&mut self) -> Result<()> {
        let Some(mut op) = self.browser_downloads.service.selected.take() else {
            return Ok(());
        };
        let (id, g, r) = op.target;
        if now_ns() >= op.until
            || self.pages.management_task(DOWNLOADS) != Some(&op.owner)
            || !matches!(self.pages.view_ref(DOWNLOADS),Some(View::Download(Screen::Firefox(a,b,c,_))) if (*a,*b,*c)==op.target)
            || self.browser_downloads.completed_file(id, g, r).is_none()
        {
            return Ok(());
        }
        let epoch = self.focus.epoch;
        if !self.focus.valid(epoch, DOWNLOADS) {
            if op.check.is_some()
                && (self
                    .focus
                    .base()
                    .is_some_and(|t| t.role == Some(Role::Files))
                    || self
                        .focus
                        .target
                        .as_ref()
                        .is_some_and(|s| s.base.task == op.owner))
            {
                self.browser_downloads.service.selected = Some(op);
            }
            return Ok(());
        }
        if let Some(check) = op.check.take() {
            let (tx, rx) = bounded(1);
            if std::thread::Builder::new()
                .name("verify-browser-file".into())
                .spawn(move || {
                    let _ = tx.send(check.verify());
                })
                .is_err()
            {
                self.inform("无法验证已选文件");
                return Ok(());
            }
            op.result = Some((epoch, rx));
        }
        if let Some((e, rx)) = &op.result {
            if *e != epoch || !self.accepts_page_reply(pages::DOWNLOADS, epoch) {
                return Ok(());
            }
            match rx.try_recv() {
                Err(TryRecvError::Empty) => self.browser_downloads.service.selected = Some(op),
                Ok(Some(item)) => self.open_download_file(
                    item.path,
                    if op.patch {
                        DownloadAction::Patch
                    } else {
                        DownloadAction::Import
                    },
                )?,
                _ => self.inform("文件已变化，请重新选择"),
            }
        }
        Ok(())
    }
}
