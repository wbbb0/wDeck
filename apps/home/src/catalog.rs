use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{mpsc, Arc, Mutex, OnceLock},
};
use wdeck_protocol::{Game, GameState, SearchIndex};

type Index = Arc<OnceLock<SearchIndex>>;
pub type SharedCatalog = Rc<RefCell<Catalog>>;

#[derive(Default)]
pub struct Catalog {
    pub rows: Vec<Game>,
    pub by_id: Rc<HashMap<String, usize>>,
    pub search: Vec<Index>,
}

fn same_names(a: &Game, b: &Game) -> bool {
    a.runner.platform() == b.runner.platform()
        && a.name == b.name
        && a.developer == b.developer
        && a.aliases == b.aliases
        && a.makers
            .iter()
            .flat_map(|m| m.names())
            .eq(b.makers.iter().flat_map(|m| m.names()))
}

impl Catalog {
    pub fn replace(&self, rows: Vec<Game>) -> SharedCatalog {
        let same_order =
            rows.len() == self.rows.len() && rows.iter().zip(&self.rows).all(|(a, b)| a.id == b.id);
        let by_id = if same_order {
            self.by_id.clone()
        } else {
            Rc::new(
                rows.iter()
                    .enumerate()
                    .map(|(i, g)| (g.id.clone(), i))
                    .collect(),
            )
        };
        let search = rows
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let old = if same_order {
                    Some(i)
                } else {
                    self.by_id.get(&g.id).copied()
                };
                old.filter(|&i| same_names(&self.rows[i], g))
                    .map(|i| self.search[i].clone())
                    .unwrap_or_default()
            })
            .collect();
        Rc::new(RefCell::new(Self {
            rows,
            by_id,
            search,
        }))
    }

    pub fn set_state(&mut self, id: &str, state: GameState) -> bool {
        let Some(&i) = self.by_id.get(id) else {
            return false;
        };
        let old = std::mem::replace(&mut self.rows[i].state, state);
        old != state
    }

    pub fn visit(&mut self, id: &str, at: i64) -> Option<usize> {
        let &i = self.by_id.get(id)?;
        let game = &mut self.rows[i];
        let previous = game.access_key();
        game.last_played = game.last_played.max(at);
        (game.access_key() != previous).then_some(i)
    }

    pub fn cold(&self) -> bool {
        const INLINE_ROWS: usize = 160;
        self.search
            .iter()
            .filter(|s| s.get().is_none())
            .nth(INLINE_ROWS)
            .is_some()
    }
}

// The worker only fills immutable per-name indexes. It never publishes a list
// or selection. The UI projects the current conditions when all cells are ready.
type Batch = Vec<(Index, Vec<String>)>;
struct Job {
    batch: Batch,
    live: std::sync::Weak<()>,
}

pub struct Indexer {
    next: Arc<Mutex<Option<Job>>>,
    wake: mpsc::SyncSender<()>,
    active: Option<Arc<()>>,
}

impl Indexer {
    pub fn new() -> Self {
        let (wake, rx) = mpsc::sync_channel(1);
        let next = Arc::new(Mutex::new(None::<Job>));
        let slot = next.clone();
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                let job = slot.lock().unwrap().take();
                let Some(job) = job else { continue };
                for (index, names) in job.batch {
                    if job.live.strong_count() == 0 {
                        break;
                    }
                    index.get_or_init(|| SearchIndex::new(names.iter().map(String::as_str)));
                }
                if job.live.strong_count() != 0 {
                    let _ = wdeck_ui::slint::invoke_from_event_loop(wdeck_ui::request_render);
                }
            }
        });
        Self {
            next,
            wake,
            active: None,
        }
    }

    pub fn cancel(&mut self) {
        if self.active.take().is_some() {
            self.next.lock().unwrap().take();
        }
    }

    pub fn request(&mut self, catalog: &Catalog) {
        if self.active.is_some() {
            return;
        }
        let live = Arc::new(());
        let batch = catalog
            .search
            .iter()
            .zip(&catalog.rows)
            .filter(|(index, _)| index.get().is_none())
            .map(|(index, g)| (index.clone(), g.search_names().map(String::from).collect()))
            .collect();
        *self.next.lock().unwrap() = Some(Job {
            batch,
            live: Arc::downgrade(&live),
        });
        self.active = Some(live);
        let _ = self.wake.try_send(());
    }
}
