//! The public directory contains no installation IDs or local paths. A title
//! match can suggest a group, but it cannot authorize a translated edition.
use super::*;
use anyhow::ensure;
use sha2::{Digest, Sha256};
use wdeck_saves::{player::Report, sync::Store};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Group {
    pub id: Uuid,
    pub name: String,
    edition: String,
    structure: String,
    verified: bool,
}

pub(super) struct Match {
    family: String,
    group: Group,
}

fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn stable_id(key: &str) -> Uuid {
    let mut id = [0; 16];
    id.copy_from_slice(&Sha256::digest(key.as_bytes())[..16]);
    uuid::Builder::from_custom_bytes(id).into_uuid()
}

impl Match {
    pub fn identify(r: &db::Record, report: &Report, device: Uuid) -> Result<Self> {
        let g = &r.install;
        ensure!(r.steam.is_none() && g.runner != Runner::Steam);
        let title = g.name.split_whitespace().collect::<String>().to_lowercase();
        let entry = g
            .relative_entry()?
            .file_name()
            .and_then(|s| s.to_str())
            .context("entry")?
            .to_lowercase();
        let native = g.native_id.filter(|_| g.runner.platform().is_some());
        let family = hash(serde_json::to_vec(&(
            g.runner,
            g.vndb_work.as_deref(),
            native,
            (g.vndb_work.is_none() && native.is_none()).then_some(&title),
        ))?);
        let edition = hash(serde_json::to_vec(&(&family, &g.vndb_release, &entry))?);
        let mut paths = report
            .locations
            .iter()
            .map(|l| serde_json::to_vec(&l.selection))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        paths.sort();
        let structure = hash(serde_json::to_vec(&paths)?);
        let verified = (g.vndb_release.is_some() || native.is_some())
            && !["gemini", "chs", "cht", "_cn", "汉化", "简体", "繁体"]
                .iter()
                .any(|s| entry.contains(s) || title.contains(s));
        Ok(Self {
            family,
            group: Group {
                id: stable_id(&if verified {
                    format!("{edition}-{structure}")
                } else {
                    format!("{edition}-{device}")
                }),
                name: g
                    .name
                    .chars()
                    .take(100)
                    .filter(|c| !c.is_control())
                    .collect(),
                edition,
                structure,
                verified,
            },
        })
    }

    pub fn default_id(&self) -> Uuid {
        self.group.id
    }

    fn path(&self) -> Vec<String> {
        vec!["catalog".into(), self.family.clone()]
    }

    pub fn discover(
        &self,
        store: &mut dyn Store,
    ) -> Result<std::result::Result<(Uuid, bool), Vec<Group>>> {
        let mut path = self.path();
        let ids = store.list(&path)?;
        ensure!(ids.len() <= 64, "too many groups");
        let mut groups = Vec::new();
        for id in ids {
            let key = Uuid::parse_str(&id)?;
            ensure!(key.simple().to_string() == id);
            path.push(id);
            let data = store.get(&path, 4096)?.context("missing group")?;
            let g: Group = serde_json::from_slice(&data)?;
            ensure!(g.id == key && g.name.len() <= 400 && !g.name.chars().any(char::is_control));
            path.pop();
            groups.push(g);
        }
        groups.sort_by_key(|g| {
            (
                g.edition != self.group.edition,
                g.structure != self.group.structure,
                g.id,
            )
        });
        Ok(match groups.as_slice() {
            [] => Ok((self.group.id, false)),
            [g] if self.group.verified
                && g.verified
                && g.edition == self.group.edition
                && g.structure == self.group.structure =>
            {
                Ok((g.id, true))
            }
            _ => Err(groups),
        })
    }

    pub fn register(&self, store: &mut dyn Store, id: Uuid, linked: bool) -> Result<()> {
        let mut path = self.path();
        path.push(id.simple().to_string());
        let mut group = self.group.clone();
        group.id = id;
        let created = store.put(&path, &serde_json::to_vec(&group)?)?;
        let bytes = store.get(&path, 4096)?.context("missing group")?;
        let actual: Group = serde_json::from_slice(&bytes)?;
        ensure!(
            actual.id == id
                && if created {
                    actual == group
                } else {
                    linked || group.verified && group == actual
                },
            "unconfirmed association"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Memory(HashMap<Vec<String>, Vec<u8>>);
    impl Store for Memory {
        fn list(&mut self, p: &[String]) -> Result<Vec<String>> {
            Ok(self
                .0
                .keys()
                .filter(|k| k.starts_with(p))
                .map(|k| k[p.len()].clone())
                .collect())
        }
        fn get(&mut self, p: &[String], _: usize) -> Result<Option<Vec<u8>>> {
            Ok(self.0.get(p).cloned())
        }
        fn put(&mut self, p: &[String], b: &[u8]) -> Result<bool> {
            if self.0.contains_key(p) {
                return Ok(false);
            }
            self.0.insert(p.to_vec(), b.to_vec());
            Ok(true)
        }
        fn replace(&mut self, _: &[String], _: &[u8]) -> Result<()> {
            unreachable!()
        }
    }
    #[test]
    fn only_a_unique_verified_structure_can_join_automatically() -> Result<()> {
        let mut store = Memory::default();
        let id = stable_id("edition");
        let mut m = Match {
            family: hash("family"),
            group: Group {
                id,
                name: "Game".into(),
                edition: hash("edition"),
                structure: hash("layout"),
                verified: true,
            },
        };
        assert_eq!(m.discover(&mut store)?, Ok((id, false)));
        m.register(&mut store, id, false)?;
        assert_eq!(m.discover(&mut store)?, Ok((id, true)));
        m.group.verified = false;
        assert!(m.register(&mut store, id, false).is_err());
        assert!(m.discover(&mut store)?.is_err());
        m.group.verified = true;
        m.group.structure = hash("different");
        assert!(m.discover(&mut store)?.is_err());
        m.group.structure = hash("layout");
        m.register(&mut store, Uuid::new_v4(), true)?;
        assert_eq!(m.discover(&mut store)?.unwrap_err().len(), 2);
        Ok(())
    }
}
