//! The importer can show one bounded filename. Log only typed codes and numbers.
use anyhow::Error;
use std::fmt;
use uuid::Uuid;
use wdeck_protocol::{NetworkError, RemoteItem};
use wdeck_remote::{ReadFailure, ReadPhase};

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Connection,
    Selection,
    DirectoryScan,
    DirectoryRecheck,
    ArchiveScan,
    ArchiveRecheck,
    FileRead,
}

impl Phase {
    fn code(self) -> &'static str {
        match self {
            Self::Connection => "connection",
            Self::Selection => "selection",
            Self::DirectoryScan => "directory_scan",
            Self::DirectoryRecheck => "directory_recheck",
            Self::ArchiveScan => "archive_scan",
            Self::ArchiveRecheck => "archive_recheck",
            Self::FileRead => "file_read",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Connection => "打开来源连接",
            Self::Selection => "重新验证所选来源",
            Self::DirectoryScan => "读取远程目录",
            Self::DirectoryRecheck => "复制后复核目录",
            Self::ArchiveScan => "读取远程分卷列表",
            Self::ArchiveRecheck => "复制后复核分卷",
            Self::FileRead => "读取远程文件",
        }
    }
}

pub(crate) enum Reason {
    ConnectionChanged,
    LoginRevoked,
    Network,
    Omitted {
        count: usize,
    },
    Listing {
        before: usize,
        after: usize,
        change: EntryChange,
    },
}

pub(crate) enum EntryChange {
    Added,
    Removed,
    Type {
        before: bool,
        after: bool,
    },
    Metadata {
        before: EntryMetadata,
        after: EntryMetadata,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct EntryMetadata {
    size: Option<u64>,
    modified: Option<(i64, i64)>,
}

impl From<&RemoteItem> for EntryMetadata {
    fn from(item: &RemoteItem) -> Self {
        Self {
            size: item.size,
            modified: item.modified,
        }
    }
}

struct Failure {
    phase: Phase,
    name: Option<String>,
    reason: Reason,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.phase.code())
    }
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

pub(crate) fn attach(
    error: NetworkError,
    phase: Phase,
    name: Option<&str>,
    reason: Reason,
) -> Error {
    Error::new(error).context(Failure {
        phase,
        name: name.and_then(safe_name),
        reason,
    })
}

pub(crate) fn track(error: Error, phase: Phase, name: Option<&str>) -> Error {
    if error.downcast_ref::<NetworkError>().is_some() {
        error.context(Failure {
            phase,
            name: name.and_then(safe_name),
            reason: Reason::Network,
        })
    } else {
        error
    }
}

fn safe_name(name: &str) -> Option<String> {
    wdeck_remote::check_name(name).ok()?;
    // Exclude direction controls, invisible formatting and extra line breaks.
    if name.chars().any(|c| matches!(c, '\u{00ad}' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')) {
        return None;
    }
    let mut chars = name.chars();
    let mut short: String = chars.by_ref().take(48).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    Some(short)
}

fn size_text(value: Option<u64>) -> String {
    value.map_or_else(|| "未知".into(), |bytes| format!("{bytes} 字节"))
}

fn stamp_text(value: Option<(i64, i64)>) -> String {
    value.map_or_else(
        || "未知".into(),
        |(seconds, nanos)| format!("{seconds}.{nanos:09}"),
    )
}

#[derive(Debug)]
pub(crate) enum Recheck {
    Changing,
    Failed,
}

impl fmt::Display for Recheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Changing => "reservations changing",
            Self::Failed => "staging recheck failed",
        })
    }
}

pub(crate) fn detail(error: &Error) -> Option<String> {
    if let Some(check) = error.downcast_ref::<Recheck>() {
        return Some(
            match check {
                Recheck::Changing => "游戏库持续变化，请等其他任务结束后重试",
                Recheck::Failed
                    if wdeck_storage::issue(error) == wdeck_storage::Issue::Conflict =>
                {
                    "来源或游戏库与受保护目录重叠，请检查导入位置"
                }
                Recheck::Failed => "请检查来源、游戏库和暂存目录是否仍可访问",
            }
            .into(),
        );
    }
    let failure = error.downcast_ref::<Failure>()?;
    let operation = failure.phase.label();
    let name = failure
        .name
        .as_ref()
        .map_or_else(String::new, |s| format!("「{s}」"));
    let explanation = match (&failure.reason, error.downcast_ref::<ReadFailure>()) {
        (_, Some(failure)) => match *failure {
            ReadFailure::Operation { phase, error } => {
                let stage = match phase {
                    ReadPhase::Open => "打开文件",
                    ReadPhase::StatBefore => "读取前查询文件状态",
                    ReadPhase::Read => "传输文件内容",
                    ReadPhase::StatAfter => "读取后查询文件状态",
                    ReadPhase::Close => "关闭文件",
                };
                format!("{stage}失败。{}", error.message())
            }
            ReadFailure::LongRead { expected, read } => {
                format!("读取前大小为 {expected} 字节，已读 {read} 字节，超过预期。")
            }
            ReadFailure::EndOfFile {
                before,
                after,
                read,
            } if before.size != after.size => {
                format!(
                    "读取前后大小从 {} 变为 {} 字节，实际读取 {read} 字节。",
                    before.size, after.size
                )
            }
            ReadFailure::EndOfFile {
                before,
                after,
                read,
            } if before.modified != after.modified => {
                let before = stamp_text(Some(before.modified));
                let after = stamp_text(Some(after.modified));
                format!("读取前后修改时间从 {before} 变为 {after}，实际读取 {read} 字节。")
            }
            ReadFailure::EndOfFile { before, after, .. }
                if before.changed != after.changed || before.file_number != after.file_number =>
            {
                "文件在读取过程中被修改。".into()
            }
            ReadFailure::EndOfFile { before, read, .. } => {
                format!(
                    "预期读取 {} 字节，实际读取 {read} 字节后提前结束。",
                    before.size
                )
            }
        },
        (Reason::ConnectionChanged, _) => {
            "已保存的连接无法匹配此任务的来源，请重新选择来源。".into()
        }
        (Reason::LoginRevoked, _) => "本次传输的登录状态已失效，请重新登录。".into(),
        (Reason::Network, _) => {
            let code = *error.downcast_ref::<NetworkError>()?;
            if matches!(failure.phase, Phase::Selection) && code == NetworkError::Changed {
                "某级目录或所选条目已消失或改变类型，请重新选择来源。".into()
            } else {
                code.message().into()
            }
        }
        (Reason::Omitted { count }, _) => format!("目录包含 {count} 个无法复制的链接或特殊条目。"),
        (Reason::Listing { change, .. }, _) => match *change {
            EntryChange::Added => "发现传输开始后新增的条目。".into(),
            EntryChange::Removed => "传输开始时存在的条目已消失。".into(),
            EntryChange::Type { before, after } => {
                let kind = |directory| if directory { "目录" } else { "文件" };
                format!("条目类型从{}变为{}。", kind(before), kind(after))
            }
            EntryChange::Metadata { before, after } if before.size != after.size => {
                format!(
                    "条目大小从 {} 变为 {}。",
                    size_text(before.size),
                    size_text(after.size)
                )
            }
            EntryChange::Metadata { before, after } => {
                format!(
                    "条目修改时间从 {} 变为 {}。",
                    stamp_text(before.modified),
                    stamp_text(after.modified)
                )
            }
        },
    };
    Some(format!("{operation}{name}。{explanation}"))
}

pub(crate) fn log_detail(id: Uuid, generation: u64, error: &Error) {
    if let Some(line) = log_line(id, generation, error) {
        eprintln!("{line}");
    }
}

fn log_line(id: Uuid, generation: u64, error: &Error) -> Option<String> {
    let failure = error.downcast_ref::<Failure>()?;
    let code = error.downcast_ref::<NetworkError>()?;
    let stage = failure.phase.code();
    let observation = match (&failure.reason, error.downcast_ref::<ReadFailure>()) {
        (_, Some(failure)) => {
            let reason = failure.code();
            match *failure {
                ReadFailure::Operation { .. } => format!("reason={reason}"),
                ReadFailure::LongRead { expected, read } => format!("reason={reason} before_bytes={expected} read_bytes={read}"),
                ReadFailure::EndOfFile { before, after, read } => format!(
                    "reason={reason} before_bytes={} after_bytes={} read_bytes={read} before_mtime={:?} after_mtime={:?}",
                    before.size, after.size, before.modified, after.modified
                ),
            }
        }
        (Reason::ConnectionChanged, _) => "reason=connection_changed".into(),
        (Reason::LoginRevoked, _) => "reason=login_revoked".into(),
        (Reason::Network, _) => "reason=network_error".into(),
        (Reason::Omitted { count }, _) => format!("reason=unsupported_entry omitted={count}"),
        (
            Reason::Listing {
                before,
                after,
                change,
            },
            _,
        ) => {
            let entry = match *change {
                EntryChange::Added => "reason=entry_added".into(),
                EntryChange::Removed => "reason=entry_removed".into(),
                EntryChange::Type { before, after } => {
                    format!("reason=entry_type before_directory={before} after_directory={after}")
                }
                EntryChange::Metadata { before, after } => {
                    let reason = if before.size != after.size {
                        "entry_size"
                    } else {
                        "entry_mtime"
                    };
                    format!("reason={reason} before_bytes={:?} after_bytes={:?} before_mtime={:?} after_mtime={:?}", before.size, after.size, before.modified, after.modified)
                }
            };
            format!("{entry} before_entries={before} after_entries={after}")
        }
    };
    Some(format!(
        "wDeck import task={id} generation={generation} stage={stage} error={code:?} {observation}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_importer_gets_the_safe_filename_and_text() {
        let error = Error::new(NetworkError::Changed)
            .context("smb://private-user:private-secret@private-host/private-share")
            .context(ReadFailure::LongRead {
                expected: 50,
                read: 52,
            });
        let error = track(error, Phase::FileRead, Some("private-game.exe"));
        let detail = detail(&error).unwrap();
        assert!(detail.contains("private-game.exe"));
        assert!(detail.contains("50") && detail.contains("52"));
        let log = log_line(Uuid::nil(), 12, &error).unwrap();
        assert!(log.contains("wDeck import task=00000000-0000-0000-0000-000000000000 generation=12 stage=file_read error=Changed reason=long_read before_bytes=50 read_bytes=52"));
        assert!(!log.contains("private") && !log.contains("smb://"));
        assert_eq!(
            format!("{:?}", error.downcast_ref::<Failure>().unwrap()),
            "file_read"
        );
        assert_eq!(
            error.downcast_ref::<NetworkError>(),
            Some(&NetworkError::Changed)
        );
        assert!(log_line(Uuid::nil(), 12, &Error::msg("private-path")).is_none());
    }

    #[test]
    fn names_are_limited_and_unsafe_text_is_omitted() {
        let long = "界".repeat(70);
        let short = safe_name(&long).unwrap();
        assert_eq!(short.chars().count(), 49);
        assert!(short.ends_with('…'));
        for unsafe_name in [
            "path/file.exe",
            "host:share",
            "new\nline",
            "break\u{2028}line",
            "game\u{202e}exe",
        ] {
            assert_eq!(safe_name(unsafe_name), None);
        }
    }
}
