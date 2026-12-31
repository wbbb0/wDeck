//! Count actual transport calls below Remote using valid content-addressed
//! records. Both cold and warm passes use the ordinary history validator.
use super::*;
use sha2::{Digest, Sha256};
use sync::{Operation, Request, Status};
use wdeck_protocol::RemoteItem;
use wdeck_saves::SaveIssue;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Counts {
    version_lists: usize,
    chunk_lists: usize,
    versions: usize,
    trees: usize,
    chunks: usize,
}

pub(super) struct Fixture {
    game: Uuid,
    device: Device,
    names: Vec<String>,
    records: HashMap<String, Vec<u8>>,
    tree: Vec<u8>,
    calls: Cell<Counts>,
    cancel_at: Option<usize>,
}

impl Fixture {
    fn new(count: usize, size: usize, last: usize) -> Self {
        let mut fixture = Self {
            game: Uuid::new_v4(),
            device: Device {
                id: Uuid::new_v4(),
                name: "peer".into(),
            },
            names: Vec::new(),
            records: HashMap::new(),
            tree: format!(
                r#"{{"entries":[{{"path":"slot","size":1,"chunks":["{}"]}}]}}"#,
                digest(b"x")
            )
            .into_bytes(),
            calls: Cell::default(),
            cancel_at: None,
        };
        for i in 0..count {
            fixture.append(
                fixture.names.last().cloned(),
                if i + 1 == count { last } else { size },
            );
        }
        fixture
    }

    fn append(&mut self, parent: Option<String>, size: usize) {
        let mut raw = serde_json::to_vec(&serde_json::json!({
            "game": self.game, "device": self.device, "time_ms": self.names.len(),
            "parents": parent.into_iter().collect::<Vec<_>>(), "tree": digest(&self.tree),
            "bytes": 1, "kind": "Save", "start": null
        }))
        .unwrap();
        assert!(raw.len() <= size);
        raw.resize(size, b' ');
        let id = digest(&raw);
        assert!(self.records.insert(id.clone(), raw).is_none());
        self.names.push(id);
    }

    pub(super) fn list(&self, p: &[String]) -> Result<Vec<RemoteItem>> {
        let mut calls = self.calls.get();
        let names = match p[2].as_str() {
            "versions" => {
                calls.version_lists += 1;
                self.names.clone()
            }
            "chunks" => {
                calls.chunk_lists += 1;
                vec![digest(b"x")]
            }
            _ => panic!("unexpected listing"),
        };
        self.calls.set(calls);
        Ok(names
            .into_iter()
            .map(|name| RemoteItem {
                name,
                directory: false,
                size: None,
                modified: None,
            })
            .collect())
    }

    pub(super) fn read(
        &self,
        p: &[String],
        limit: usize,
        stop: &Cancellation,
    ) -> Result<Option<Vec<u8>>> {
        let mut calls = self.calls.get();
        let data = match p[2].as_str() {
            "versions" => {
                calls.versions += 1;
                if Some(calls.versions) == self.cancel_at {
                    stop.cancel();
                }
                self.records[&p[3]].clone()
            }
            "trees" => {
                calls.trees += 1;
                self.tree.clone()
            }
            "chunks" => {
                calls.chunks += 1;
                b"x".to_vec()
            }
            _ => panic!("unexpected read"),
        };
        self.calls.set(calls);
        ensure!(data.len() <= limit);
        Ok(Some(data))
    }

    fn run(&self, cache: &Cache, operation: Operation) -> Result<Outcome> {
        self.calls.set(Counts::default());
        let stop = Cancellation::default();
        let mut transport = Remote {
            inner: Transport::Fixture(self),
            cache,
            stop: &stop,
            deadline: &Cell::new(Instant::now()),
            last_io: Cell::new(Instant::now()),
            checking: false,
            job: None,
        };
        let dir = tempfile::tempdir()?;
        let stage = dir.path().join("stage");
        private_dir(&stage)?;
        let output = stage.join("download");
        let result = sync::run(
            &mut transport,
            Request {
                game: self.game,
                device: &self.device,
                local: None,
                output: &output,
                base: None,
                operation,
                now_ms: 1000,
            },
            &stop,
            |_, _| {},
        )?;
        if result.status == Status::Downloaded {
            assert_eq!(std::fs::read(output.join("slot"))?, b"x");
        }
        Ok(result)
    }

    fn inspect(&self, cache: &Cache, reads: usize) -> Result<()> {
        let result = self.run(cache, Operation::Inspect)?;
        assert_eq!(result.status, Status::Behind);
        assert_eq!(
            self.calls.get(),
            Counts {
                version_lists: 1,
                chunk_lists: 1,
                versions: reads,
                trees: 1,
                chunks: 0
            }
        );
        Ok(())
    }
}

fn bounds(cache: &Cache) {
    let map = cache.0.read().unwrap();
    assert!(map.by_id.len() <= 4096 && map.bytes <= 8 * 1024 * 1024);
    assert_eq!(map.oldest.len(), map.by_id.len());
    assert_eq!(map.bytes, map.by_id.values().map(Vec::len).sum::<usize>());
}

#[test]
fn count_boundary_and_shuffled_reads() -> Result<()> {
    for n in [4095usize, 4096, 4097] {
        let cache = Cache::default();
        let mut fixture = Fixture::new(n, 512, 512);
        fixture.inspect(&cache, n)?;
        fixture.inspect(&cache, n.saturating_sub(4096))?;
        fixture.names.rotate_left(712);
        fixture.names.reverse();
        fixture.inspect(&cache, n.saturating_sub(4096))?;
        bounds(&cache);
    }
    Ok(())
}

#[test]
fn byte_boundary_does_not_trigger_a_second_full_download() -> Result<()> {
    for last in [4095usize, 4096, 4097] {
        let cache = Cache::default();
        let fixture = Fixture::new(2048, 4096, last);
        fixture.inspect(&cache, 2048)?;
        fixture.inspect(&cache, usize::from(last > 4096))?;
        bounds(&cache);
    }
    Ok(())
}

#[test]
fn warm_history_still_needs_a_complete_valid_listing() -> Result<()> {
    let cache = Cache::default();
    let mut fixture = Fixture::new(3, 512, 512);
    fixture.inspect(&cache, 3)?;
    let parent = fixture.names.last().cloned();
    fixture.append(parent.clone(), 512);
    fixture.names.rotate_right(1);
    fixture.inspect(&cache, 1)?;
    fixture.append(parent, 512);
    let conflict = fixture.run(&cache, Operation::Inspect)?;
    assert_eq!(conflict.status, Status::Conflict);
    assert_eq!(conflict.heads.len(), 2);
    assert_eq!(fixture.calls.get().versions, 1);
    assert_eq!(fixture.calls.get().trees, 2);
    let valid = fixture.names.clone();
    for bad in [valid[1].clone(), "invalid".into()] {
        fixture.names.insert(0, bad);
        let err = fixture.run(&cache, Operation::Inspect).unwrap_err();
        assert_eq!(wdeck_saves::issue(&err), SaveIssue::InvalidSnapshot);
        fixture.names.clone_from(&valid);
    }
    fixture.names.remove(1);
    let err = fixture.run(&cache, Operation::Inspect).unwrap_err();
    assert_eq!(wdeck_saves::issue(&err), SaveIssue::InvalidSnapshot);
    fixture.names.resize(32769, valid[0].clone());
    let err = fixture.run(&cache, Operation::Inspect).unwrap_err();
    assert_eq!(wdeck_saves::issue(&err), SaveIssue::Limit);
    assert_eq!(fixture.calls.get().versions, 0);
    fixture.names = valid;
    assert_eq!(
        fixture.run(&cache, Operation::Inspect)?.status,
        Status::Conflict
    );
    Ok(())
}

#[test]
fn cancellation_bad_digest_and_retry_do_not_mask_payload_reads() -> Result<()> {
    let cache = Cache::default();
    let mut fixture = Fixture::new(5, 512, 512);
    fixture.cancel_at = Some(2);
    let err = fixture.run(&cache, Operation::Inspect).unwrap_err();
    assert_eq!(
        err.downcast_ref::<NetworkError>(),
        Some(&NetworkError::Cancelled)
    );
    assert_eq!(fixture.calls.get().versions, 2);
    fixture.cancel_at = None;
    let id = fixture.names[1].clone();
    let original = fixture.records.insert(id.clone(), b"bad".to_vec()).unwrap();
    let err = fixture.run(&cache, Operation::Inspect).unwrap_err();
    assert_eq!(wdeck_saves::issue(&err), SaveIssue::InvalidSnapshot);
    assert!(!cache.0.read().unwrap().by_id.contains_key(&id));
    fixture.records.insert(id, original);
    fixture.inspect(&cache, 4)?;
    assert_eq!(
        fixture.run(&cache, Operation::Sync)?.status,
        Status::Downloaded
    );
    assert_eq!(
        fixture.calls.get(),
        Counts {
            version_lists: 2,
            chunk_lists: 1,
            versions: 0,
            trees: 2,
            chunks: 1
        }
    );
    Ok(())
}

#[test]
fn games_share_limits_but_not_history() -> Result<()> {
    let cache = Cache::default();
    let first = Fixture::new(2049, 512, 512);
    let second = Fixture::new(2048, 512, 512);
    first.inspect(&cache, 2049)?;
    second.inspect(&cache, 2048)?;
    first.inspect(&cache, 1)?;
    second.inspect(&cache, 0)?;
    bounds(&cache);
    std::thread::scope(|s| {
        for fixture in [first, second] {
            let cache = cache.clone();
            s.spawn(move || {
                let outcome = fixture.run(&cache, Operation::Inspect).unwrap();
                assert_eq!(outcome.status, Status::Behind);
                assert_eq!(outcome.heads[0].id, *fixture.names.last().unwrap());
                bounds(&cache);
            });
        }
    });
    Ok(())
}

#[test]
fn only_version_listings_are_partitioned_and_busy_cache_never_blocks() -> Result<()> {
    let cache = Cache::default();
    let fixture = Fixture::new(2, 512, 512);
    let id = &fixture.names[1];
    cache.remember(id, &fixture.records[id]);
    let game = fixture.game.simple().to_string();
    let stop = Cancellation::default();
    for path in [
        ["sync-v1".into(), game.clone(), "trees".into()],
        ["catalog".into(), game.clone(), "versions".into()],
        ["sync-v1".into(), "bogus".into(), "versions".into()],
    ] {
        let mut names = fixture.names.clone();
        cache.hits_first(&path, &mut names, &stop)?;
        assert_eq!(names, fixture.names);
    }
    let path = ["sync-v1".into(), game, "versions".into()];
    let mut names = fixture.names.clone();
    cache.hits_first(&path, &mut names, &stop)?;
    assert_eq!(names[0], *id);
    stop.cancel();
    assert!(cache.hits_first(&path, &mut names, &stop).is_err());
    let guard = cache.0.write().unwrap();
    fixture.inspect(&cache, 2)?;
    drop(guard);
    fixture.inspect(&cache, 1)?;
    let oversized = vec![0; 64 * 1024 + 1];
    cache.remember(&digest(&oversized), &oversized);
    assert_eq!(cache.0.read().unwrap().by_id.len(), 2);
    Ok(())
}
