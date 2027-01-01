use super::{bounded_text, title_or_fallback, Notices, Source, Toast, Uuid, MAX_BODY_BYTES};

type Target = (Uuid, u64);

/// Only numeric button positions and labels enter the shared feed. Attempts,
/// selected files and pause permissions never come from a client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DownloadAction {
    Open,
    Firefox(Uuid),
    Browser(Uuid, bool),
    Pause(Vec<Target>),
    Completed(Vec<Target>),
    Details(Target),
    Locate(Target),
}

impl DownloadAction {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Open | Self::Firefox(_) => "查看下载",
            Self::Browser(_, false) => "打开下载管理并添加",
            Self::Browser(_, true) => "替换当前草稿",
            Self::Pause(_) => "暂停全部 wDeck 下载",
            Self::Completed(_) => "查看已完成",
            Self::Details(_) => "查看下载",
            Self::Locate(_) => "打开所在位置",
        }
    }
}

impl Notices {
    pub(crate) fn retire_browser(&mut self, id: Uuid) -> bool {
        if let Some(index)=self.history.iter().position(|n|matches!(&n.source,Source::Download(buttons) if matches!(buttons.as_slice(),[DownloadAction::Browser(key,_)] if *key==id))){
            self.remove(index);
            self.serial += 1;
            return true;
        }
        false
    }
    pub(crate) fn download(
        &mut self,
        title: &str,
        body: &str,
        buttons: Vec<DownloadAction>,
    ) -> Toast {
        let title = title_or_fallback(title, "下载管理");
        let body = bounded_text(body, MAX_BODY_BYTES, true);
        // A failed retry updates its own row, keeping focus and read state.
        if let [DownloadAction::Details((id, _))] = buttons.as_slice() {
            let prior = self.history.iter().position(|n| match &n.source {
                Source::Download(old) => matches!(old.as_slice(),
                    [DownloadAction::Details((task, _))] if task == id),
                _ => false,
            });
            if let Some(index) = prior {
                self.history[index].source = Source::Download(buttons);
                self.history[index].closed = false;
                return self.replace(index, title, body);
            }
        }
        self.store(title, body, Source::Download(buttons))
    }

    fn summary(&self, id: &str) -> Option<usize> {
        self.history.iter().position(|n| {
            n.toast.id == id && matches!(
                &n.source, Source::Download(buttons) if matches!(buttons.first(), Some(DownloadAction::Open | DownloadAction::Firefox(_)))
            )
        })
    }

    /// No insertion on a miss. Clearing or evicting an activity notice
    /// suppresses it for the rest of this uninterrupted run.
    pub(crate) fn update_download_summary(
        &mut self,
        id: &str,
        body: String,
        buttons: Vec<DownloadAction>,
    ) -> bool {
        let Some(index) = self.summary(id) else {
            return false;
        };
        let item = &mut self.history[index];
        if item.toast.body == body
            && matches!(&item.source, Source::Download(old) if *old == buttons)
        {
            return false;
        }
        item.source = Source::Download(buttons);
        item.toast.body = body;
        self.serial += 1;
        item.toast.generation = self.serial;
        true
    }

    pub(crate) fn end_download_summary(&mut self, id: &str) -> bool {
        let Some(index) = self.summary(id) else {
            return false;
        };
        self.remove(index);
        self.serial += 1;
        true
    }

    pub(crate) fn retire_download(&mut self, target: Target) -> bool {
        let mut changed = false;
        for n in &mut self.history {
            if n.closed {
                continue;
            }
            let Source::Download(buttons) = &mut n.source else {
                continue;
            };
            match buttons.first_mut() {
                Some(DownloadAction::Details(old)) if *old == target => n.closed = true,
                Some(DownloadAction::Completed(batch)) if batch.contains(&target) => {
                    batch.retain(|k| *k != target);
                    n.closed = batch.is_empty();
                }
                _ => continue,
            }
            changed = true;
        }
        if changed {
            self.serial += 1;
        }
        changed
    }
}
