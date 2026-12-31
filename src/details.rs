//! The costly column values of the folder shown: read off the main thread in batches, for the
//! rows on screen, or for the whole folder while it is sorted by one. Kept until the folder
//! changes.

use std::path::PathBuf;
use std::sync::Arc;

use nd::prelude::*;
use trove_fs::{EntryId, IdMap, IdSet};
use trove_preview::{Facts, Want, facts};

use crate::ops;
use crate::tab::Tab;

/// Rows waiting beyond this scrolled past; they are asked for again when drawn again.
const WAITING: usize = 256;
const ON_SCREEN_BATCH: usize = 64;
const WHOLE_BATCH: usize = 256;

#[derive(Default)]
pub struct Details {
    cache: Arc<IdMap<Facts>>,
    /// Values read while a sort holds the cache on its thread.
    late: IdMap<Facts>,
    /// Rows drawn without their values, oldest first.
    waiting: Vec<EntryId>,
    queued: IdSet,
    /// The rest of the folder, while it is sorted by a costly column.
    whole: Vec<EntryId>,
    reading: bool,
    scheduled: bool,
    generation: u64,
    want: Want,
}

impl Details {
    pub fn get(&self, id: &EntryId) -> Option<&Facts> {
        self.cache.get(id).or_else(|| self.late.get(id))
    }

    /// Whether the folder is still being read for a sort.
    pub fn sorting(&self) -> bool {
        !self.whole.is_empty()
    }

    /// Drops everything read: the folder changed.
    pub fn clear(&mut self) {
        let (generation, want) = (self.generation + 1, self.want);
        *self = Self { generation, want, ..Self::default() };
    }

    /// The values the columns shown need. Values read without one of them are dropped.
    pub fn set_want(&mut self, want: Want) {
        if want != self.want {
            self.want = want;
            self.clear();
        }
    }

    pub fn forget(&mut self, id: &EntryId) {
        Arc::make_mut(&mut self.cache).remove(id);
        self.late.remove(id);
        self.queued.remove(id);
    }

    fn put(&mut self, read: Vec<(EntryId, Facts)>) {
        for (id, _) in &read {
            self.queued.remove(id);
        }
        self.late.extend(read);
        if let Some(cache) = Arc::get_mut(&mut self.cache) {
            cache.extend(self.late.drain());
        }
    }

    /// The values read so far, for a sort by one of them.
    pub fn facts(&mut self) -> Arc<IdMap<Facts>> {
        self.put(Vec::new());
        self.cache.clone()
    }

    /// Reads `ids` behind the listing, instead of what was left of the last such read.
    pub fn read_whole(&mut self, ids: Vec<EntryId>) {
        self.whole = ids;
    }
}

impl Tab {
    /// A row on screen has no values yet.
    pub(crate) fn want_details(&mut self, id: EntryId, cx: &mut Context<Self>) {
        let d = &mut self.extras.arrange.details;
        if d.get(&id).is_some() || !d.queued.insert(id) {
            return;
        }
        d.waiting.push(id);
        if d.waiting.len() > WAITING {
            let dropped = d.waiting.remove(0);
            d.queued.remove(&dropped);
        }
        self.schedule_details(cx);
    }

    /// Reads once the frame or update asking is over, so its rows go in one batch.
    pub(crate) fn schedule_details(&mut self, cx: &mut Context<Self>) {
        let d = &mut self.extras.arrange.details;
        if d.scheduled || d.reading {
            return;
        }
        d.scheduled = true;
        let me = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = me.update(cx, |t, cx| t.read_details(cx));
        });
    }

    fn read_details(&mut self, cx: &mut Context<Self>) {
        let d = &mut self.extras.arrange.details;
        d.scheduled = false;
        if d.reading {
            return;
        }
        let mut batch = d.waiting.split_off(d.waiting.len().saturating_sub(ON_SCREEN_BATCH));
        if batch.is_empty() {
            batch = d.whole.split_off(d.whole.len().saturating_sub(WHOLE_BATCH));
        }
        if batch.is_empty() {
            return;
        }
        d.reading = true;
        let (generation, want) = (d.generation, d.want);
        let mut jobs: Vec<(EntryId, PathBuf, Option<u32>)> = batch
            .into_iter()
            .filter_map(|id| Some((id, self.path_of(&id)?, self.entry(&id)?.meta.as_ref().map(|m| m.uid))))
            .collect();
        // An archive's entries belong to nobody here.
        if jobs.first().is_some_and(|(_, path, _)| trove_ops::browse::is_inside(path)) {
            jobs.iter_mut().for_each(|(_, _, uid)| *uid = None);
        }
        ops::background(
            cx.weak_entity(),
            move || jobs.into_iter().map(|(id, path, uid)| (id, facts(&path, uid, want))).collect::<Vec<_>>(),
            move |t: &mut Tab, read, cx| {
                if t.extras.arrange.details.generation != generation {
                    return;
                }
                let sorting = t.extras.arrange.sorts_by_costly();
                let ids: Vec<EntryId> = read.iter().map(|(id, _)| *id).collect();
                let d = &mut t.extras.arrange.details;
                d.reading = false;
                d.put(read);
                let last = sorting && d.whole.is_empty();
                if last {
                    t.reorder(cx);
                }
                t.bump_ids(&ids, cx);
                t.read_details(cx);
            },
        );
    }
}
