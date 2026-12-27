use std::{collections::BTreeMap, sync::Arc};

use super::{input, store, Content, Game, Preview};
use anyhow::{ensure, Result};

#[derive(Default)]
pub(super) struct Changes {
    pub(super) added: Vec<u32>,
    pub(super) updated: Vec<u32>,
    pub(super) removed: Vec<u32>,
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    Added,
    Updated,
    Removed,
}

impl Change {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Added => "新增",
            Self::Updated => "还原或更新",
            Self::Removed => "移除",
        }
    }
}

impl Changes {
    pub(super) fn new(previous: Option<&Content>, next: &BTreeMap<u32, Game>) -> Self {
        let before = previous.map(|data| &data.games);
        let mut change = Self::default();
        for (id, game) in next {
            match before.and_then(|games| games.get(id)) {
                None => change.added.push(*id),
                Some(old) if old != game => change.updated.push(*id),
                _ => {}
            }
        }
        if let Some(before) = before {
            change
                .removed
                .extend(before.keys().filter(|id| !next.contains_key(id)));
        }
        change
    }

    pub(super) fn len(&self) -> usize {
        self.added.len() + self.updated.len() + self.removed.len()
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = (Change, u32)> + '_ {
        self.added
            .iter()
            .map(|id| (Change::Added, *id))
            .chain(self.updated.iter().map(|id| (Change::Updated, *id)))
            .chain(self.removed.iter().map(|id| (Change::Removed, *id)))
    }

    pub(super) fn summary(&self) -> String {
        format!(
            "新增 {} · 更新 {} · 移除 {}",
            self.added.len(),
            self.updated.len(),
            self.removed.len()
        )
    }
}

pub(super) struct ImportReview {
    pub(super) preview: Preview,
    pub(super) changes: Changes,
}

impl ImportReview {
    pub(super) fn new(preview: Preview, current: Option<&Content>) -> Self {
        let changes = Changes::new(current, &preview.games);
        Self { preview, changes }
    }

    pub(super) fn result(&self, previous: Option<&Content>, replace: bool) -> Result<Content> {
        ensure!(!self.preview.games.is_empty() && (!replace || self.preview.can_replace()));
        let mut data = if replace {
            Content::empty()
        } else {
            previous.cloned().unwrap_or_else(Content::empty)
        };
        for (id, game) in &self.preview.games {
            data.games.entry(*id).or_insert_with(|| game.clone());
        }
        ensure!(data.games.len() <= input::MAX_GAMES);
        data.last_import = Some((self.preview.origin, store::now()));
        Ok(data)
    }
}

pub(super) enum WriteBody {
    Content(Arc<Content>),
    Put(Arc<Content>, Game),
    Remove(Arc<Content>, u32),
    Import(Arc<ImportReview>, Option<Arc<Content>>, bool),
}
impl WriteBody {
    pub(super) fn build(self) -> Result<Arc<Content>> {
        match self {
            Self::Content(content) => Ok(content),
            Self::Put(content, game) => {
                let mut data = (*content).clone();
                data.games.insert(game.appid, game);
                Ok(Arc::new(data))
            }
            Self::Remove(content, id) => {
                let mut data = (*content).clone();
                data.games.remove(&id);
                Ok(Arc::new(data))
            }
            Self::Import(review, previous, replace) => {
                review.result(previous.as_deref(), replace).map(Arc::new)
            }
        }
    }
}
