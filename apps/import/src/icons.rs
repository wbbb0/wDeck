//! Local to the selected wizard. The remote page and its scroll/focus
//! state stay mounted below this ordinary, dismissible confirmation.
use super::*;
use std::collections::BTreeSet;

const DIALOG: &str = "exe-icon-limit";

#[derive(Default)]
pub(super) struct Feedback {
    shown: BTreeSet<u64>,
    manual: u64,
    notice: u64,
    visible: Option<u64>,
}

impl Feedback {
    fn show_limit(&mut self, id: u64, automatic: bool, request: u64) -> bool {
        let requested = request != 0 && request > self.manual;
        if !requested && (!automatic || self.shown.len() >= 256 || self.shown.contains(&id)) {
            return false;
        }
        self.manual = self.manual.max(request);
        if self.shown.len() < 256 {
            self.shown.insert(id);
        }
        true
    }

    // Hidden tasks may receive a remote sheet without running a render pass.
    pub(super) fn discard_notice(&mut self, c: &Context) {
        if let Some(ExeFeedback::Available(token)) = c
            .remote
            .as_ref()
            .and_then(|panel| panel.page.exe_feedback.as_deref())
        {
            self.notice = self.notice.max(*token);
            c.w.invoke_expire_message();
        }
    }

    pub(super) fn render(&mut self, c: &mut Context) {
        let feedback = c
            .remote
            .as_ref()
            .filter(|panel| panel.page.metadata_editor && !panel.page.dialog())
            .and_then(|panel| panel.page.exe_feedback.as_deref());
        if c.local
            .as_ref()
            .is_some_and(|panel| panel.page.id == DIALOG)
            && !matches!(feedback, Some(ExeFeedback::Limit {id, ..}) if Some(*id) == self.visible)
        {
            c.local = None;
            self.visible = None;
        }
        if !c.active
            || !c.w.get_scene_visible()
            || c.w.get_motion_busy()
            || c.local.is_some()
            || c.w.get_editing()
            || c.w.get_progress_open()
        {
            return;
        }
        match feedback {
            Some(ExeFeedback::Available(token)) if *token > self.notice => {
                self.notice = *token;
                c.message("已提取 EXE 图标，可在图片素材中选择");
            }
            Some(ExeFeedback::Limit {
                id,
                title,
                message,
                automatic,
                request,
            }) if self.show_limit(*id, *automatic, *request) => {
                self.visible = Some(*id);
                c.show(
                    Page::new(DIALOG, title)
                        .style(Style::Confirm)
                        .note(message)
                        .fields([Field::new("exe-limit-dismiss", "知道了").cancel()]),
                );
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_automatic_limits_or_explicit_requests_open_the_dialog() {
        let mut state = Feedback::default();
        assert!(!state.show_limit(1, false, 0));
        assert!(state.show_limit(1, false, 3));
        assert!(!state.show_limit(1, false, 3));
        assert!(state.show_limit(2, true, 0));
        assert!(!state.show_limit(2, true, 0));
        assert!(!state.show_limit(1, true, 0));
        assert!(state.show_limit(2, true, 5));
    }
}
