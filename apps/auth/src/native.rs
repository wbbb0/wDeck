//! The native listener and its private GLib context stay on one worker.
use super::conversation::{Driver, Signal};
use super::*;
use std::ffi::c_void;
use std::ptr::NonNull;

#[repr(C)]
struct Raw {
    kind: u32,
    value: u32,
    ids: [u32; 16],
    text: [u8; 1025],
}

unsafe extern "C" {
    fn wd_open(id: *const u8, target: *const u8) -> *mut c_void;
    fn wd_free(agent: *mut c_void);
    fn wd_next(agent: *mut c_void, event: *mut Raw) -> i32;
    fn wd_choose(agent: *mut c_void, index: u32) -> i32;
    fn wd_answer(agent: *mut c_void, text: *const u8) -> i32;
    fn wd_reconcile(agent: *mut c_void, cancel: i32) -> u8;
    fn wd_status(id: *const u8, target: *const u8) -> u8;
}

fn state(code: u8) -> Status {
    match code {
        1 => Status::Verifying,
        2 => Status::Accepted,
        3 => Status::Complete,
        4 => Status::Denied,
        5 => Status::Cancelled,
        6 => Status::Failed,
        7 => Status::Desktop,
        _ => Status::Unknown,
    }
}

pub(super) fn status(key: Operation) -> Status {
    // The C binding reads exactly the fixed-size arrays during this call.
    state(unsafe { wd_status(key.id.as_ptr(), key.target.as_ptr()) })
}

pub(super) struct Agent(NonNull<c_void>);

impl Agent {
    pub(super) fn open(key: Operation) -> Option<Self> {
        // wd_open copies the binding. Self uniquely owns the returned reference.
        NonNull::new(unsafe { wd_open(key.id.as_ptr(), key.target.as_ptr()) }).map(Self)
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        unsafe { wd_free(self.0.as_ptr()) }
    }
}

impl Raw {
    fn decode(&self) -> Option<Signal> {
        Some(match self.kind {
            1 => Signal::Identities(self.ids.get(..self.value as usize)?.to_vec()),
            2 | 3 => {
                let bytes = self.text.split(|&b| b == 0).next()?;
                let label = std::str::from_utf8(bytes).ok()?.trim();
                if label.is_empty()
                    || label.chars().any(|c| {
                        (c.is_control() && c != '\n')
                            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                    })
                {
                    return None;
                }
                if self.kind == 2 {
                    Signal::Prompt(label.into(), self.value != 0)
                } else {
                    Signal::Notice(label.into(), self.value != 0)
                }
            }
            4 => Signal::Closed,
            5 => Signal::Receipt(state(u8::try_from(self.value).ok()?)),
            6 => Signal::Lost,
            _ => return None,
        })
    }
}

impl Driver for Agent {
    fn next(&mut self) -> Option<Signal> {
        let mut raw = Raw {
            kind: 0,
            value: 0,
            ids: [0; 16],
            text: [0; 1025],
        };
        // C fills at most one fixed-size event, never retaining the pointer.
        (unsafe { wd_next(self.0.as_ptr(), &mut raw) } != 0)
            .then(|| raw.decode().unwrap_or(Signal::Unsupported))
    }

    fn choose(&mut self, index: usize) -> bool {
        // Only an index into this challenge's retained identities is accepted.
        unsafe { wd_choose(self.0.as_ptr(), index as u32) != 0 }
    }

    fn answer(&mut self, value: &Answer) -> bool {
        // The buffer is NUL-terminated and wiped on drop after this call.
        unsafe { wd_answer(self.0.as_ptr(), value.0.as_ptr()) != 0 }
    }

    fn cancel(&mut self) -> Status {
        state(unsafe { wd_reconcile(self.0.as_ptr(), 1) })
    }

    fn status(&mut self) -> Status {
        state(unsafe { wd_reconcile(self.0.as_ptr(), 0) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_payloads_do_not_create_prompts_or_receipts() {
        let mut raw = Raw {
            kind: 2,
            value: 0,
            ids: [0; 16],
            text: [0; 1025],
        };
        for label in ["", "\u{202e}abc", "a\u{1b}b"] {
            raw.text.fill(0);
            raw.text[..label.len()].copy_from_slice(label.as_bytes());
            assert!(raw.decode().is_none());
        }
        raw.text[0] = 255;
        assert!(raw.decode().is_none());
        raw.kind = 1;
        raw.value = 17;
        assert!(raw.decode().is_none());
        raw.kind = 5;
        assert!(matches!(
            raw.decode(),
            Some(Signal::Receipt(Status::Unknown))
        ));
        raw.value = 4;
        assert!(matches!(
            raw.decode(),
            Some(Signal::Receipt(Status::Denied))
        ));
    }
}
