use crate::NetworkError;
use serde::{Deserialize, Serialize};

/// The private reader sends only bounded observations. Paths stay on the
/// request side of the pipe, and Samba's raw diagnostics stay in the reader.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReadFailure {
    Operation {
        phase: ReadPhase,
        error: NetworkError,
    },
    LongRead {
        expected: u64,
        read: u64,
    },
    EndOfFile {
        before: FileStamp,
        after: FileStamp,
        read: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReadPhase {
    Open,
    StatBefore,
    Read,
    StatAfter,
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub modified: (i64, i64),
    pub changed: Option<(i64, i64)>,
    pub file_number: Option<std::num::NonZeroU64>,
}

impl ReadFailure {
    pub(super) fn operation(phase: ReadPhase) -> impl Fn(NetworkError) -> Self + Copy {
        move |error| Self::Operation { phase, error }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Operation { phase, .. } => match phase {
                ReadPhase::Open => "open_file",
                ReadPhase::StatBefore => "stat_before_read",
                ReadPhase::Read => "read_file",
                ReadPhase::StatAfter => "stat_after_read",
                ReadPhase::Close => "close_file",
            },
            Self::LongRead { .. } => "long_read",
            Self::EndOfFile { before, after, .. } if before.size != after.size => {
                "file_size_changed"
            }
            Self::EndOfFile { before, after, .. } if before.modified != after.modified => {
                "file_mtime_changed"
            }
            Self::EndOfFile { before, after, .. }
                if before.changed != after.changed || before.file_number != after.file_number =>
            {
                "file_version_changed"
            }
            Self::EndOfFile { .. } => "short_read",
        }
    }

    pub(super) fn into_error(self) -> anyhow::Error {
        let error = match self {
            Self::Operation { error, .. } => error,
            _ => NetworkError::Changed,
        };
        anyhow::Error::new(error).context(self)
    }
}

impl std::fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::Reply;
    use wdeck_protocol::{receive, send, EVENT_LIMIT};

    #[test]
    fn read_failures_cross_the_reader_pipe_with_their_network_category() {
        let before = FileStamp {
            size: 50,
            modified: (10, 25),
            changed: Some((10, 25)),
            file_number: std::num::NonZeroU64::new(1),
        };
        for (failure, code, error) in [
            (
                ReadFailure::LongRead {
                    expected: 50,
                    read: 51,
                },
                "long_read",
                NetworkError::Changed,
            ),
            (
                ReadFailure::EndOfFile {
                    before,
                    after: before,
                    read: 48,
                },
                "short_read",
                NetworkError::Changed,
            ),
            (
                ReadFailure::EndOfFile {
                    before,
                    after: FileStamp { size: 49, ..before },
                    read: 49,
                },
                "file_size_changed",
                NetworkError::Changed,
            ),
            (
                ReadFailure::EndOfFile {
                    before,
                    after: FileStamp {
                        modified: (10, 26),
                        ..before
                    },
                    read: 50,
                },
                "file_mtime_changed",
                NetworkError::Changed,
            ),
            (
                ReadFailure::Operation {
                    phase: ReadPhase::StatBefore,
                    error: NetworkError::Missing,
                },
                "stat_before_read",
                NetworkError::Missing,
            ),
            (
                ReadFailure::Operation {
                    phase: ReadPhase::StatAfter,
                    error: NetworkError::Timeout,
                },
                "stat_after_read",
                NetworkError::Timeout,
            ),
        ] {
            let mut wire = Vec::new();
            send(&mut wire, &Reply::ReadError(failure), EVENT_LIMIT).unwrap();
            assert!(wire.len() < 256);
            let Reply::ReadError(received) = receive(&mut &wire[..], EVENT_LIMIT).unwrap() else {
                panic!("expected read failure");
            };
            assert_eq!(received, failure);
            assert_eq!(received.code(), code);
            let received = received.into_error();
            assert_eq!(received.downcast_ref::<ReadFailure>(), Some(&failure));
            assert_eq!(received.downcast_ref::<NetworkError>(), Some(&error));
        }
    }
}
