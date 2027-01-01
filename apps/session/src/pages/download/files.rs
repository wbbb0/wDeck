use super::Screen;
use crate::file_requests::Step;
use crate::pages::{View, DOWNLOADS, SETTINGS};
use crate::{Core, PickedPath, Role};
use anyhow::Result;
use std::path::{Path, PathBuf};
use wdeck_storage::{patch_archive, source_volume_group, EntryKind};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DownloadAction {
    Locate,
    Import,
    Patch,
}

/// Cheap menu eligibility only. Both consumers validate the actual source,
/// including split volumes and decoder availability, on their existing paths.
pub(crate) fn actions(path: &Path) -> (bool, bool) {
    (
        EntryKind::from_name(path).is_some() || source_volume_group(path).is_some(),
        patch_archive::available(path),
    )
}

impl Core {
    pub(super) fn download_directory_screen(&self, role: Role) -> Option<Screen> {
        match (role, self.pages.view_ref(role)?) {
            (DOWNLOADS, View::Download(Screen::Add)) => Some(Screen::Add),
            (DOWNLOADS | SETTINGS, View::Download(Screen::Settings)) => Some(Screen::Settings),
            _ => None,
        }
    }

    pub(crate) fn choose_download_directory(&mut self, role: Role) -> Result<()> {
        let Some(screen) = self.download_directory_screen(role) else {
            return Ok(());
        };
        self.request_file_pick(role, Step::DownloadFolder(screen), PathBuf::new())
    }

    /// The caller has resolved the published file on a worker and checked
    /// the original action. Only Locate is available outside Downloads.
    pub(crate) fn open_download_file(
        &mut self,
        path: PathBuf,
        action: DownloadAction,
    ) -> Result<()> {
        let active = self.accepts_page_reply(DOWNLOADS, self.focus.epoch)
            && self.focus.base().is_some_and(|t| t.role == Some(DOWNLOADS));
        let Some(View::Download(screen)) = self.pages.view(DOWNLOADS).filter(|_| active) else {
            return if action == DownloadAction::Locate {
                self.locate_download_file(path)
            } else {
                Ok(())
            };
        };
        let (import, patch) = actions(&path);
        match action {
            DownloadAction::Import if import => {
                let selected = PickedPath {
                    path,
                    directory: false,
                    entry_hint: None,
                };
                if !self.accept_import_source(&selected, true) {
                    return Ok(());
                }
                let items = self.workflow.add_from(&self.db, selected)?;
                self.import_result(items, true)
            }
            DownloadAction::Locate | DownloadAction::Patch
                if patch || action == DownloadAction::Locate =>
            {
                self.request_file_pick(
                    DOWNLOADS,
                    Step::DownloadFile {
                        screen,
                        patch: action == DownloadAction::Patch,
                    },
                    path,
                )
            }
            _ => {
                self.inform("当前文件不支持此操作");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_handoffs_reuse_import_and_patch_filename_filters() {
        for (name, expected) in [
            ("game.EXE", (true, false)),
            ("game.NUP", (true, false)),
            ("game.jar", (true, false)),
            ("game.part01.RAR", (true, true)),
            ("game.r00", (true, true)),
            ("update.ZIP", (false, true)),
            ("update.7z", (false, true)),
            ("game.rar.part", (false, false)),
            ("note.txt", (false, false)),
        ] {
            assert_eq!(
                actions(&Path::new("/downloads").join(name)),
                expected,
                "{name}"
            );
        }
    }
}
