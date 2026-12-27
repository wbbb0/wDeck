//! Repair bad units in the private data copies, never the sealed inputs.
use crate::regular;
use anyhow::{ensure, Result};
use std::io::Seek;
use std::path::Path;
use unrar_rs::{assess_recovery_record, repair_from_recovery_record, RarError};
use wdeck_storage::Limits;

const PATCH_BYTES: u64 = 64 * 1024 * 1024;

pub fn repair(root: &Path, password: Option<&str>, limits: Limits) -> Result<bool> {
    let mut changed = false;
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let mut file = regular(&entry.path(), true)?;
        let size = file.metadata()?.len();
        ensure!(size <= limits.bytes);
        let assessment = match assess_recovery_record(&mut file, password) {
            Ok(Some(value)) => value,
            // An unreadable record is not an authorization to mutate a file.
            // A separately verified REV set may still be usable.
            Err(RarError::Io(e)) if e.kind() != std::io::ErrorKind::UnexpectedEof => {
                return Err(e.into())
            }
            _ => continue,
        };
        if assessment.damaged_units.is_empty()
            || !assessment.is_repairable()
            || assessment.layout.protected_size > size
            || (assessment.damaged_units.len() as u64).saturating_mul(assessment.layout.unit_size)
                > PATCH_BYTES
        {
            continue;
        }
        file.rewind()?;
        let repair = match repair_from_recovery_record(&mut file, password) {
            Ok(Some(value)) => value,
            Err(RarError::Io(e)) => return Err(e.into()),
            _ => continue,
        };
        ensure!(
            assessment == repair.assessment
                && repair.patches.len() == assessment.damaged_units.len()
        );
        let mut last = 0;
        for patch in &repair.patches {
            let range = assessment.layout.unit_range(patch.unit);
            ensure!(
                patch.offset >= last
                    && range.start == patch.offset
                    && !patch.bytes.is_empty()
                    && range.end.checked_sub(range.start) == Some(patch.bytes.len() as u64)
                    && assessment.damaged_units.binary_search(&patch.unit).is_ok()
            );
            last = range.end;
        }
        repair.write_in_place(&mut file)?;
        file.sync_all()?;
        file.rewind()?;
        ensure!(file.metadata()?.len() == size);
        if assess_recovery_record(&mut file, password)?.is_some_and(|a| {
            a.layout == assessment.layout && a.damaged_units.is_empty() && a.unchecked_bytes == 0
        }) {
            changed = true;
        } else {
            return Ok(false);
        }
    }
    Ok(changed)
}
