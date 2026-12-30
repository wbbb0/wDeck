//! Keep the file job independent of the foreground wizard and metadata requests.
use crate::model::{Step, Task};
use std::time::{Duration, Instant};
use wdeck_protocol::{ImportDownload, ImportHeader, ImportReread};
use wdeck_storage::{ImportMode, JobState, Progress, Reread, WorkPhase};

#[derive(Default, Clone)]
pub(crate) struct Rate {
    // An interval is based on newly transferred bytes, excluding retained data.
    sample: Option<(Instant, u64)>,
    speed: Option<f64>,
}

const STALL: Duration = Duration::from_secs(5);

impl Rate {
    pub(crate) fn sample(&mut self, p: Progress, previous: Option<Progress>, now: Instant) {
        let bytes = p.download.map_or(p.bytes, |d| d.downloaded);
        let baseline = Some((now, bytes));
        if previous.is_none_or(|old| {
            old.phase != p.phase
                || old.download.map(|d| d.retained) != p.download.map(|d| d.retained)
                || p.bytes < old.bytes
        }) {
            self.sample = baseline;
            self.speed = None;
            return;
        }
        let Some((then, start)) = self.sample else {
            self.sample = baseline;
            return;
        };
        let elapsed = now.saturating_duration_since(then);
        if elapsed >= STALL || bytes < start {
            self.sample = baseline;
            self.speed = None;
        } else if elapsed >= Duration::from_millis(400) && bytes > start {
            let seconds = elapsed.as_secs_f64();
            let speed = (bytes - start) as f64 / seconds;
            let weight = 1.0 - (-seconds / 2.0).exp();
            self.speed = Some(self.speed.map_or(speed, |v| v + weight * (speed - v)));
            self.sample = baseline;
        }
    }

    fn current(&self, now: Instant) -> Option<u64> {
        let (then, _) = self.sample?;
        (now.saturating_duration_since(then) < STALL)
            .then_some(self.speed?.round() as u64)
            .filter(|speed| *speed > 0)
    }
}

impl Task {
    pub(crate) fn can_cancel_import(&self) -> bool {
        self.new_import()
            && !self.editor.frozen
            && (matches!(
                self.step,
                Step::Source
                    | Step::Creating
                    | Step::Preparing
                    | Step::Entry
                    | Step::Metadata
                    | Step::Artwork
                    | Step::Confirm
            ) || self.step == Step::Publishing
                && self.submitted()
                && self
                    .prepared
                    .as_ref()
                    .is_some_and(|j| j.state == JobState::Ready))
            && self.prepared.as_ref().is_none_or(|j| {
                matches!(
                    j.state,
                    JobState::Pending | JobState::Ready | JobState::Waiting
                )
            })
    }

    pub(crate) fn header(&self, queued: Option<&str>) -> ImportHeader {
        let prepared = self
            .prepared
            .as_ref()
            .and_then(|j| j.prepared.as_ref())
            .map(|p| p.bytes);
        let step = match self.page_step() {
            Step::Creating | Step::Preparing if self.editing_during_prepare() => 2,
            Step::Creating if self.discovering_entries() => 1,
            Step::Source | Step::Creating => 0,
            Step::Preparing | Step::Entry => 1,
            Step::Metadata | Step::Artwork => 2,
            _ => 3,
        };
        let mut h = ImportHeader {
            task: self.id.to_string(),
            step,
            phase: match self.step {
                Step::Source => "等待开始",
                Step::Creating => queued.unwrap_or("检查位置"),
                Step::Preparing if self.issue.is_some() => "等待处理",
                Step::Preparing => queued.unwrap_or("准备中"),
                Step::Publishing => "正在入库",
                Step::Cancelling => "取消中",
                Step::Review => "等待核对",
                Step::Done | Step::TrashConfirm | Step::Trashing => "已入库",
                _ => "文件就绪",
            }
            .into(),
            details: !matches!(self.step, Step::Source | Step::Creating),
            ..Default::default()
        };
        if self.step == Step::Preparing && self.import_failed() {
            if let Some(d) = self
                .download_status
                .filter(|d| !d.completed && d.durable > 0)
            {
                h.download = Some(ImportDownload::PendingCheck { durable: d.durable });
                h.total = d.total;
            }
            return h;
        }
        if let Some(p) = self.progress {
            let (phase, total) = match p.phase {
                WorkPhase::Copy if p.download.is_some() => ("下载中", p.total),
                WorkPhase::Copy => (
                    "复制中",
                    p.total
                        .or_else(|| self.preview_plan.and_then(|p| p.source_bytes)),
                ),
                WorkPhase::Scan => ("扫描中", None),
                WorkPhase::ReadVolumes => ("读取分卷", None),
                WorkPhase::CheckRecovery => ("检查恢复数据", None),
                WorkPhase::Recover => ("恢复分卷", None),
                WorkPhase::Reextract | WorkPhase::Extract => ("解包中", None),
                WorkPhase::VerifySource if self.mode == Some(ImportMode::ExtractRar) => {
                    ("校验分卷", None)
                }
                WorkPhase::VerifySource | WorkPhase::Verify => ("校验中", prepared),
            };
            h.phase = queued.unwrap_or(phase).into();
            h.done = Some(p.bytes);
            h.total = total.filter(|n| *n >= p.bytes && *n > 0);
            if queued.is_none() {
                h.speed = self.rate.current(Instant::now());
                if self.step == Step::Preparing && p.phase == WorkPhase::Copy {
                    h.download =
                        p.download
                            .filter(|d| !d.completed)
                            .map(|d| ImportDownload::Active {
                                retained: d.retained,
                                downloaded: d.downloaded,
                                restarted: d.restarted.map(|reason| match reason {
                                    Reread::NoCheckpoint => ImportReread::NoCheckpoint,
                                    Reread::Source => ImportReread::Source,
                                    Reread::Local => ImportReread::Local,
                                    Reread::Unverified => ImportReread::Unverified,
                                }),
                            });
                }
            }
        } else if matches!(
            self.step,
            Step::Entry
                | Step::Metadata
                | Step::Artwork
                | Step::Confirm
                | Step::MoveConfirm
                | Step::ReplaceConfirm
                | Step::Done
                | Step::TrashConfirm
                | Step::Trashing
        ) {
            h.done = prepared;
            h.total = prepared;
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wdeck_storage::DownloadProgress;

    #[test]
    fn rates_exclude_retained_bytes_and_reset_on_stall_restart_or_new_phase() {
        let now = Instant::now();
        let sample = |retained, downloaded| Progress {
            phase: WorkPhase::Copy,
            total: Some(4096),
            bytes: retained + downloaded,
            entries: 0,
            download: Some(DownloadProgress {
                retained,
                downloaded,
                total: Some(4096),
                ..Default::default()
            }),
        };
        let mut rate = Rate::default();
        let a = sample(1024, 0);
        let b = sample(1024, 256);
        let after = |s| now + Duration::from_secs(s);
        rate.sample(a, None, now);
        assert_eq!(rate.current(now), None);
        rate.sample(b, Some(a), after(1));
        assert_eq!(rate.current(after(1)), Some(256));
        assert_eq!(rate.current(after(6)), None);
        rate.sample(a, Some(b), after(7));
        assert_eq!(rate.current(after(7)), None);
        rate.sample(b, Some(a), after(8));
        rate.sample(
            Progress {
                phase: WorkPhase::Verify,
                ..b
            },
            Some(b),
            after(9),
        );
        assert_eq!(rate.current(after(9)), None);
    }

    #[test]
    fn download_counts_belong_to_the_current_attempt_only() {
        let mut t = Task::new("/games".into());
        t.step = Step::Preparing;
        let d = DownloadProgress {
            total: Some(4096),
            retained: 1024,
            downloaded: 2048,
            durable: 2048,
            restarted: Some(Reread::Local),
            ..Default::default()
        };
        t.download_status = Some(d);
        t.progress = Some(Progress {
            phase: WorkPhase::Copy,
            bytes: 3072,
            total: d.total,
            entries: 2,
            download: Some(d),
        });
        let h = t.header(None);
        assert_eq!((h.done, h.total), (Some(3072), Some(4096)));
        assert_eq!(
            h.download,
            Some(ImportDownload::Active {
                retained: 1024,
                downloaded: 2048,
                restarted: Some(ImportReread::Local),
            })
        );
        t.progress = None;
        t.issue = Some(wdeck_storage::Issue::SourceUnavailable);
        let h = t.header(None);
        assert_eq!(
            h.download,
            Some(ImportDownload::PendingCheck { durable: 2048 })
        );
        assert_eq!((h.done, h.speed), (None, None));
        assert!(crate::pages::failure(&t, false, false)
            .field("download-retained")
            .is_some());
        t.issue = None;
        for state in [Some("等待网络传输"), None] {
            let h = t.header(state);
            assert_eq!((h.download, h.done, h.speed), (None, None, None));
        }
        t.issue = Some(wdeck_storage::Issue::SourceUnavailable);
        for marker in [
            DownloadProgress {
                completed: true,
                ..d
            },
            DownloadProgress { durable: 0, ..d },
        ] {
            t.download_status = Some(marker);
            assert!(t.header(None).download.is_none());
        }
        t.download_status = Some(d);
        t.step = Step::Cancelling;
        assert!(t.header(None).download.is_none());
    }

    #[test]
    fn no_percent_for_unknown_total_or_old_attempt() {
        let mut t = Task::new("/games".into());
        assert!(!t.header(None).details);
        t.step = Step::Preparing;
        t.progress = Some(Progress {
            phase: WorkPhase::Extract,
            total: None,
            bytes: 67,
            entries: 1,
            download: None,
        });
        let h = t.header(None);
        assert_eq!((h.step, h.total, h.done), (1, None, Some(67)));
        t.progress = None;
        t.step = Step::Publishing;
        assert!(!t.can_cancel_import());
        assert_eq!(t.header(None).total, None);
    }
}
