//! A seal authorizes local retries, not arbitrary additions to a volume set.
//! Persist only canonical slot identifiers and opaque remote identity hashes.
use super::*;
use crate::rar::RECOVERY_MAX_VOLUMES;
use std::collections::BTreeMap;

const PROOF: &str = "archive.proof";
const MAX_PROOF: u64 = 1024 * 1024;
type Slots = BTreeMap<PathBuf, [u8; 32]>;

fn changed() -> anyhow::Error {
    problem(Issue::SourceChanged, "RAR volume identity changed")
}

#[derive(Serialize, Deserialize)]
pub(super) struct Proof {
    seal: [u8; 32],
    slots: Slots,
}

impl Proof {
    fn check(&self, manifest: &Tree) -> Result<()> {
        if self.slots.len() != manifest.items.len()
            || self.slots.len() > RECOVERY_MAX_VOLUMES
            || manifest
                .items
                .iter()
                .any(|item| !self.slots.contains_key(&item.path))
        {
            return Err(changed());
        }
        Ok(())
    }

    pub fn open(room: &Dir, manifest: &Tree) -> Result<Option<Self>> {
        let name = OsStr::new(PROOF);
        if !room.has_name(name)? {
            return Ok(None);
        }
        let file = room.read(name)?;
        if file.metadata()?.len() > MAX_PROOF {
            return Err(changed());
        }
        let mut buf = Vec::new();
        file.take(MAX_PROOF + 1).read_to_end(&mut buf)?;
        let proof: Self = serde_json::from_slice(&buf).map_err(|_| changed())?;
        if proof.seal != manifest.content_digest() {
            return Err(changed());
        }
        proof.check(manifest)?;
        Ok(Some(proof))
    }
}

#[derive(Default)]
pub(super) struct Supplements {
    originals: Option<Proof>,
    base: u64,
    parity: bool,
    current: Option<Slots>,
}

impl Supplements {
    pub fn recovery(proof: Proof, base: u64, parity: bool) -> Self {
        Self {
            originals: Some(proof),
            base,
            parity,
            current: None,
        }
    }
    pub fn extend_proof(self, extras: &Tree) -> Result<Proof> {
        let mut proof = self.originals.ok_or_else(changed)?;
        let current = self.current.ok_or_else(changed)?;
        for item in &extras.items {
            let hash = *current.get(&item.path).ok_or_else(changed)?;
            if proof.slots.insert(item.path.clone(), hash).is_some() {
                return Err(changed());
            }
        }
        Ok(proof)
    }
    pub fn base_bytes(&self) -> u64 {
        self.base
    }
    pub fn originals(&self) -> usize {
        self.originals.as_ref().map_or(0, |p| p.slots.len())
    }
    pub fn check_extra(&self, path: &Path) -> Result<()> {
        if let Some(proof) = &self.originals {
            if path.extension().is_some_and(|e| e == "rev") != self.parity
                || proof.slots.contains_key(path)
                || !self.current.as_ref().is_some_and(|s| s.contains_key(path))
                || path.file_name() != Some(path.as_os_str())
            {
                return Err(changed());
            }
        }
        Ok(())
    }
    pub fn seal(self, room: &Dir, manifest: &Tree, seal: [u8; 32]) -> Result<()> {
        let path = OsStr::new(PROOF);
        if room.has_name(path)? {
            room.unlink(path, false)?
        }
        if let Some(slots) = self.current {
            let proof = Proof { seal, slots };
            proof.check(manifest)?;
            let encoded = serde_json::to_vec(&proof)?;
            if encoded.len() as u64 > MAX_PROOF {
                return Err(changed());
            }
            let mut file = room.create_file(path, 0o600)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
        }
        room.sync()?;
        Ok(())
    }
}

impl Sink<'_> {
    pub fn recovering(&self) -> bool {
        self.attachments.originals.is_some()
    }
    pub fn recovery_volumes(&self) -> bool {
        self.attachments.parity
    }
    pub fn sealed(&self, path: &Path) -> bool {
        self.attachments
            .originals
            .as_ref()
            .is_some_and(|p| p.slots.contains_key(path))
    }

    /// Called with the full current list for a recovery pass and with just
    /// the primary data volumes on the initial pass.
    pub fn archive_identity(&mut self, slots: Slots) -> Result<()> {
        if !self.archive
            || slots.is_empty()
            || slots.len() > RECOVERY_MAX_VOLUMES
            || self.attachments.current.is_some()
        {
            return Err(changed());
        }
        if let Some(proof) = &self.attachments.originals {
            if proof.slots.iter().any(|(k, v)| slots.get(k) != Some(v)) {
                return Err(changed());
            }
        }
        for path in slots.keys() {
            let name = path.to_str().ok_or_else(changed)?;
            if !name.starts_with("archive.")
                || path.file_name() != Some(path.as_os_str())
                || (!name.ends_with(".rev")
                    && crate::rar::normalized_selected(name).ok().as_deref() != Some(name))
            {
                return Err(changed());
            }
        }
        self.attachments.current = Some(slots);
        Ok(())
    }
}
