//! Delivery is driven by the live TextInput, after it resolves focus and the
//! selection. No keyboard shortcuts, clipboard operations or form submission.
use super::*;

#[derive(Default)]
pub(super) struct Request {
    ready: Option<(EditorTicket, Selection, Instant)>,
    pending: Option<(EditorTicket, Option<EditorText>)>,
    applied: Option<EditorTicket>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Selection {
    revision: u64,
    anchor: i32,
    cursor: i32,
    version: i32,
}

const EXPIRY: Duration = Duration::from_secs(2);

fn replacement(
    value: &str,
    anchor: i32,
    cursor: i32,
    text: &str,
    limit: usize,
) -> Option<(String, i32)> {
    let begin = usize::try_from(anchor.min(cursor)).ok()?;
    let end = usize::try_from(anchor.max(cursor)).ok()?;
    let before = value.get(..begin)?;
    let after = value.get(end..)?;
    if text.is_empty()
        || text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        || before.chars().count() + text.chars().count() + after.chars().count() > limit
    {
        return None;
    }
    let caret = i32::try_from(begin + text.len()).ok()?;
    Some(([before, text, after].concat(), caret))
}

impl Context {
    fn selection(&self, offer: EditorTicket, anchor: i32, cursor: i32) -> Option<Selection> {
        let Some(Edit::Field {
            revision,
            remote: true,
            conflicted: false,
            ..
        }) = &self.edit
        else {
            return None;
        };
        (self.role.is_management()
            && !self.frame.pending()
            && self.management_current(*revision)
            && self.w.get_editing()
            && self.w.get_active()
            && self.link.generation == offer.generation
            && self.editor_token == offer.editor
            && offer.editor != 0
            && self.w.get_word_bar().spelling.is_empty())
        .then(|| Selection {
            anchor,
            cursor,
            revision: *revision,
            version: self.w.get_edit_version(),
        })
    }

    pub(super) fn remote_editor(&mut self, offer: EditorTicket, text: Option<EditorText>) {
        if self.selection(offer, 0, 0).is_none() {
            self.send(Command::RemoteEditor {
                offer,
                reply: EditorReply::Rejected,
            });
            return;
        }
        let id = self.w.get_insertion().wrapping_add(1).max(1);
        self.insertion.pending = Some((offer, text));
        self.w.set_insertion(id);
        slint::Timer::single_shot(EXPIRY, move || {
            RT.with(|slot| {
                if let Ok(mut rt) = slot.try_borrow_mut() {
                    if let Some(rt) = rt.as_mut().filter(|rt| rt.c.w.get_insertion() == id) {
                        rt.c.insertion = Request::default();
                    }
                }
            });
        });
    }

    pub(super) fn deliver(&mut self, id: i32, anchor: i32, cursor: i32, ready: bool) -> i32 {
        if id != self.w.get_insertion() {
            return -1;
        }
        let Some((offer, text)) = self.insertion.pending.take() else {
            return -1;
        };
        let selection = self.selection(offer, anchor, cursor).filter(|_| ready);
        let previous = self.insertion.ready.take();
        if let Some(selection) = selection {
            if let Some(text) = text {
                if previous
                    .is_some_and(|(o, s, t)| o == offer && s == selection && t.elapsed() < EXPIRY)
                {
                    if let Some((value, caret)) = replacement(
                        self.w.get_value().as_str(),
                        anchor,
                        cursor,
                        &text.0,
                        self.editor_limit,
                    ) {
                        self.w.set_value(value.as_str().into());
                        if self.w.get_value().as_str() == value {
                            self.insertion.applied = Some(offer);
                            return caret;
                        }
                        self.send(Command::RemoteEditor {
                            offer,
                            reply: EditorReply::Unknown,
                        });
                        return -1;
                    }
                }
            } else {
                self.insertion.ready = Some((offer, selection, Instant::now()));
                self.send(Command::RemoteEditor {
                    offer,
                    reply: EditorReply::Ready,
                });
                return -1;
            }
        }
        self.send(Command::RemoteEditor {
            offer,
            reply: EditorReply::Rejected,
        });
        -1
    }

    pub(super) fn delivered(&mut self, id: i32, ok: bool) {
        if let Some(offer) = self.insertion.applied.take() {
            let reply = if ok && id == self.w.get_insertion() {
                EditorReply::Applied
            } else {
                EditorReply::Unknown
            };
            self.send(Command::RemoteEditor { offer, reply });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_uses_utf8_offsets_and_field_character_limit() {
        assert_eq!(
            replacement("甲乙c", 6, 3, "🧭!", 4),
            Some(("甲🧭!c".into(), 8))
        );
        assert_eq!(replacement("甲乙c", 3, 3, "🧭!", 4), None);
        assert_eq!(replacement("甲乙c", 0, 2, "!", 4), None);
        assert_eq!(replacement("abc", -1, 1, "!", 4), None);
        assert_eq!(replacement("abc", 2, 2, "\n", 4), None);
    }
}
