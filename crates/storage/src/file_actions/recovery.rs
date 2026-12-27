use super::{
    changed, check_protection, guard_object, object_file, payload, refresh_guard, Execution,
    Intent, Kind, Object, Phase,
};
use crate::fs::Stamp;
use crate::operations::evidence::{Evidence, Location};
use crate::{Cancellation, Limits, Result, RootIdentity};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PreservedPath {
    Missing,
    Present,
    Verified,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Preservation {
    pub source: Option<PreservedPath>,
    pub destination: PreservedPath,
    pub stage: Option<PreservedPath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stage_root: Option<RootIdentity>,
}

fn observe(
    at: &Location,
    evidence: Option<&Evidence>,
    renamed: bool,
    cancel: &Cancellation,
) -> PreservedPath {
    let present = at
        .open()
        .and_then(|parent| Ok(parent.has_name(at.leaf()?)?));
    match present {
        Ok(false) => PreservedPath::Missing,
        Ok(true)
            if evidence.is_some_and(|evidence| {
                payload::verify(
                    &Object {
                        at: at.clone(),
                        evidence: evidence.clone(),
                    },
                    renamed,
                    cancel,
                )
                .is_ok()
            }) =>
        {
            PreservedPath::Verified
        }
        Ok(true) => PreservedPath::Present,
        Err(_) => PreservedPath::Unavailable,
    }
}

impl Intent {
    pub fn can_keep_visible(&self) -> bool {
        !self.complete()
            && (self.case_intermediate.is_none()
                || matches!(self.phase, Phase::Approved | Phase::Published)
                    && self.retirement.is_none()
                    && self.restore_ticket.is_none())
    }

    pub fn recycle_receipt_path(&self) -> Option<&std::path::Path> {
        let ticket = if self.complete() {
            self.restore_ticket.as_ref()
        } else {
            self.retirement.as_ref().or(self.restore_ticket.as_ref())
        }?;
        Some(ticket.info_path())
    }

    pub(super) fn verify_keep_recycle(&self, cancel: &Cancellation) -> Result<()> {
        if let Some(ticket) = self.retirement.as_ref() {
            return ticket.unused(self.source.as_ref().ok_or_else(changed)?, cancel);
        }
        if let Some(ticket) = self.restore_ticket.as_ref() {
            if ticket.expected(cancel) {
                return cancel.check();
            }
            if let Some(result) = self
                .result
                .as_ref()
                .filter(|_| self.phase == Phase::Published)
            {
                payload::verify(result, false, cancel)?;
                return cancel.check();
            }
            return Err(changed());
        }
        Ok(())
    }

    pub fn can_preserve_interrupted_copy(&self) -> bool {
        matches!(self.phase, Phase::Approved | Phase::Prepared)
            && (matches!(self.kind, Kind::Copy | Kind::NewFolder | Kind::NewFile)
                || self.kind == Kind::Move && self.cross_volume)
            && self.retirement.is_none()
            && self.restore_ticket.is_none()
    }

    pub fn can_discard_interrupted_copy(&self) -> bool {
        self.phase == Phase::Prepared
            && self.can_preserve_interrupted_copy()
            && self.staged.is_some()
            && self.result.is_none()
    }

    pub fn discard_interrupted_copy(
        &mut self,
        run: &Execution<'_>,
        checkpoint: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        check_protection(self, run.protected, run.cancel)?;
        self.discard_checked_stage(run.cancel, checkpoint)
    }

    pub fn preservation(&self) -> Option<&Preservation> {
        self.preservation.as_ref()
    }

    pub fn has_preserved_stage(&self) -> bool {
        self.preservation
            .as_ref()
            .is_some_and(|receipt| receipt.stage.is_some())
    }

    pub fn preserved_stage_path(&self) -> Option<PathBuf> {
        self.preservation.as_ref()?.stage?;
        Some(
            self.destination()?
                .parent()?
                .join(super::path::STAGING)
                .join(self.id.to_string()),
        )
    }

    /// Completes the journal entry without changing any filesystem object.
    pub fn preserve_interrupted_copy(&mut self, cancel: &Cancellation) -> Result<()> {
        if !self.can_preserve_interrupted_copy() {
            return Err(changed());
        }
        cancel.check()?;
        let target = self.destination.as_ref().ok_or_else(changed)?;
        let (stage, stage_root) =
            payload::observe_stage(self.stage_room.as_ref(), target, self.id, None)
                .unwrap_or((PreservedPath::Unavailable, None));
        let source = self
            .source
            .as_ref()
            .map(|source| observe(&source.at, Some(&source.evidence), false, cancel));
        let destination = if let Some(result) = &self.result {
            observe(target, Some(&result.evidence), false, cancel)
        } else {
            observe(
                target,
                self.staged.as_ref().map(|staged| &staged.object.evidence),
                true,
                cancel,
            )
        };
        cancel.check()?;
        self.preservation = Some(Preservation {
            source,
            destination,
            stage: (stage != PreservedPath::Missing).then_some(stage),
            stage_root: stage_root.filter(|_| stage != PreservedPath::Missing),
        });
        // A preserved room cannot be published by this operation again.
        self.staged = None;
        if stage == PreservedPath::Missing {
            self.stage_room = None;
        }
        self.phase = Phase::KeptBoth;
        self.reversible = false;
        Ok(())
    }

    /// Updates only the retained-room receipt. The old path may only be
    /// forgotten after a successful read on the recorded destination parent.
    pub fn recheck_preserved_stage(&mut self, cancel: &Cancellation) -> Result<()> {
        if self.phase != Phase::KeptBoth || !self.has_preserved_stage() {
            return Err(changed());
        }
        cancel.check()?;
        let target = self.destination.as_ref().ok_or_else(changed)?;
        let receipt = self.preservation.as_mut().ok_or_else(changed)?;
        let (stage, root) = payload::observe_stage(
            self.stage_room.as_ref(),
            target,
            self.id,
            receipt.stage_root.as_ref(),
        )
        .unwrap_or((PreservedPath::Unavailable, None));
        cancel.check()?;
        receipt.stage = (stage != PreservedPath::Missing).then_some(stage);
        receipt.stage_root = root
            .or_else(|| receipt.stage_root.take())
            .filter(|_| receipt.stage.is_some());
        if stage == PreservedPath::Missing {
            self.stage_room = None;
            self.staged = None;
        }
        Ok(())
    }

    pub fn case_intermediate_path(&self) -> Option<&std::path::Path> {
        self.case_intermediate.as_ref().map(|at| at.path.as_path())
    }

    pub fn can_recover_case_rename(&self) -> bool {
        self.phase == Phase::Approved
            && self.case_intermediate.is_some()
            && self.retirement.is_none()
            && self.restore_ticket.is_none()
    }

    fn case_objects(&self, cancel: &Cancellation) -> Result<CaseObjects> {
        let source = self.source.as_ref().ok_or_else(changed)?;
        let middle = self.case_intermediate.as_ref().ok_or_else(changed)?;
        let target = self.destination.as_ref().ok_or_else(changed)?;
        let parent = source.at.open()?;
        middle.validate_handle(&parent)?;
        target.validate_handle(&parent)?;
        let stamp = Stamp::of(&parent.metadata()?);
        let names = [source.at.leaf()?, middle.leaf()?, target.leaf()?];
        let mut seen = [false; 3];
        for (index, entry) in parent.read_dir()?.enumerate() {
            cancel.check()?;
            if index >= Limits::default().entries {
                return Err(changed());
            }
            let name = entry?.file_name();
            if let Some(index) = names
                .iter()
                .position(|expected| *expected == name.as_os_str())
            {
                seen[index] = true;
            }
        }
        source.at.validate_handle(&parent)?;
        if Stamp::of(&parent.metadata()?) != stamp {
            return Err(changed());
        }
        let make = |at: &Location| Object {
            at: at.clone(),
            evidence: source.evidence.clone(),
        };
        match seen {
            [true, false, false] => Ok(CaseObjects::Original(make(&source.at))),
            [false, true, false] => Ok(CaseObjects::Interim(make(middle))),
            [false, false, true] => Ok(CaseObjects::Destination(make(target))),
            _ => Err(changed()),
        }
    }

    fn record_case_destination(&mut self, object: &Object, cancel: &Cancellation) -> Result<()> {
        let result = payload::published(object, true, cancel)?;
        if !matches!(self.case_objects(cancel)?, CaseObjects::Destination(_)) {
            return Err(changed());
        }
        object_file(&result, false)?;
        self.result = Some(result);
        self.phase = Phase::Done;
        Ok(())
    }

    pub(super) fn keep_case_without_moving(&mut self, cancel: &Cancellation) -> Result<()> {
        if !self.can_keep_visible() || matches!(self.case_objects(cancel)?, CaseObjects::Interim(_))
        {
            return Err(changed());
        }
        // Exact directory entries prove no private name still holds the file.
        // The user explicitly keeps the visible name, including later edits.
        cancel.check()?;
        self.phase = Phase::KeptBoth;
        self.reversible = false;
        Ok(())
    }

    pub(super) fn inspect_case_rename(&mut self, cancel: &Cancellation) -> Result<()> {
        if let CaseObjects::Destination(object) = self.case_objects(cancel)? {
            self.record_case_destination(&object, cancel)?;
        }
        Ok(())
    }

    pub fn recover_case_rename(
        &mut self,
        run: &Execution<'_>,
        mut checkpoint: impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        if !self.can_recover_case_rename() {
            return Err(changed());
        }
        check_protection(self, run.protected, run.cancel)?;
        match self.case_objects(run.cancel)? {
            CaseObjects::Destination(object) => {
                self.record_case_destination(&object, run.cancel)?;
                return checkpoint(self);
            }
            CaseObjects::Original(object) => {
                let original = payload::published(&object, true, run.cancel)?;
                if !matches!(self.case_objects(run.cancel)?, CaseObjects::Original(_)) {
                    return Err(changed());
                }
                object_file(&original, false)?;
            }
            CaseObjects::Interim(object) => {
                let ready = payload::published(&object, true, run.cancel)?;
                let mut guard = guard_object(&ready, run.cancel)?;
                let source = self.source.as_ref().ok_or_else(changed)?;
                let parent = source.at.open()?;
                checkpoint(self)?;
                refresh_guard(&mut guard, &ready, run.cancel)?;
                check_protection(self, run.protected, run.cancel)?;
                source.at.require_empty(&parent)?;
                if !matches!(self.case_objects(run.cancel)?, CaseObjects::Interim(_)) {
                    return Err(changed());
                }
                refresh_guard(&mut guard, &ready, run.cancel)?;
                parent.rename_noreplace(ready.at.leaf()?, &parent, source.at.leaf()?)?;
                parent.sync()?;
                let restored = payload::published(source, true, run.cancel)?;
                if !matches!(self.case_objects(run.cancel)?, CaseObjects::Original(_)) {
                    return Err(changed());
                }
                object_file(&restored, false)?;
            }
        }
        self.phase = Phase::KeptBoth;
        self.reversible = false;
        checkpoint(self)
    }
}

enum CaseObjects {
    Original(Object),
    Interim(Object),
    Destination(Object),
}
