//! The rows a folder shows: its entries sorted, filtered, grouped and laid out. A pure function of
//! [`Request`], so a large folder's rows are worked out off the main thread.

use std::sync::Arc;

use trove_fs::{Entry, EntryId, IdMap, IdSet, SortKey, SortOrder};
use trove_preview::Facts;

use crate::arrange::{Col, Group, Head, partition, sort_by_column};
use crate::format::Today;
use crate::picker::Shown;
use crate::tab::{Filter, View, listed_folder};

/// Folders of up to this many entries are arranged within the update that asks: that takes under
/// a millisecond, and a row never shows a frame late.
pub(crate) const SAME_FRAME: usize = 5_000;

pub(crate) struct Sort {
    pub order: SortOrder,
    pub column: Option<(Col, bool)>,
    pub facts: Arc<IdMap<Facts>>,
}

pub(crate) struct Request {
    pub entries: Arc<Vec<Entry>>,
    pub versions: Arc<IdMap<u64>>,
    /// Places in `entries`, as last sorted.
    pub order: Arc<Vec<u32>>,
    /// `None` when `order` still stands.
    pub sort: Option<Sort>,
    pub show_hidden: bool,
    pub filters: [Filter; 2],
    pub pick: Option<Arc<Shown>>,
    pub group: Group,
    pub today: Today,
    pub view: View,
    /// The tiles to a row, 1 outside the grid. `None` while no list shows the rows.
    pub lanes: Option<usize>,
}

pub(crate) struct Rows {
    pub order: Arc<Vec<u32>>,
    /// The entries a costly column has no value for yet, when the rows were sorted.
    pub unread: Vec<EntryId>,
    /// What shows with no filter.
    pub total: usize,
    pub visible: Vec<EntryId>,
    pub heads: Vec<Head>,
    pub view: View,
    pub laid: Option<Laid>,
}

/// The list's rows with their versions, a header before each group. In a grid of `lanes`, a group
/// starts a line of its own, the header its first tile.
pub(crate) struct Laid {
    pub rows: Vec<(EntryId, u64)>,
    pub heads: IdMap<Head>,
    /// The headers, and the grid's fillers before them.
    pub synthetic: IdSet,
    pub lanes: usize,
}

impl Request {
    pub fn run(self) -> Rows {
        let entries = &self.entries[..];
        let mut unread = Vec::new();
        let order = match self.sort {
            Some(sort) => {
                let order = sorted(entries, &self.order, &sort);
                if sort.column.is_some_and(|(c, _)| c.costly()) {
                    let ids = order.iter().map(|i| entries[*i as usize].id);
                    unread = ids.filter(|id| !sort.facts.contains_key(id)).collect();
                }
                Arc::new(order)
            }
            None => self.order,
        };
        let mut total = 0;
        let mut shown: Vec<u32> = Vec::new();
        for &i in order.iter() {
            let e = &entries[i as usize];
            if e.hidden && !self.show_hidden {
                continue;
            }
            total += 1;
            if self.filters.iter().all(|f| f.matches(&e.name))
                && self.pick.as_ref().is_none_or(|p| p.shows(e, listed_folder(e)))
            {
                shown.push(i);
            }
        }
        let heads = partition(self.group, &mut shown, entries, &self.today);
        let visible: Vec<EntryId> = shown.iter().map(|i| entries[*i as usize].id).collect();
        let laid = self.lanes.map(|lanes| lay_out(&visible, &heads, lanes, &self.versions));
        Rows { order, unread, total, visible, heads, view: self.view, laid }
    }
}

/// Starts from `order`: entries only leave the end of the list or join it there between two
/// sorts, and a sort of what is nearly in order is short.
fn sorted(entries: &[Entry], order: &[u32], sort: &Sort) -> Vec<u32> {
    let len = entries.len() as u32;
    let mut order: Vec<u32> = order.iter().copied().filter(|i| *i < len).chain(order.len() as u32..len).collect();
    let by = match sort.column {
        Some(_) => SortOrder { key: SortKey::Name, ascending: true, ..sort.order },
        None => sort.order,
    };
    order.sort_by(|a, b| trove_fs::compare_entries(&entries[*a as usize], &entries[*b as usize], by));
    if let Some((col, ascending)) = sort.column {
        sort_by_column(&mut order, entries, col, ascending, by.folders_first, &sort.facts);
    }
    order
}

pub(crate) fn lay_out(visible: &[EntryId], heads: &[Head], lanes: usize, versions: &IdMap<u64>) -> Laid {
    let version = |id: &EntryId| (*id, versions.get(id).copied().unwrap_or(0));
    let lanes = lanes.max(1);
    let mut laid = Laid { rows: Vec::new(), heads: IdMap::default(), synthetic: IdSet::default(), lanes };
    if heads.is_empty() {
        laid.rows = visible.iter().map(version).collect();
        return laid;
    }
    laid.rows.reserve(visible.len() + heads.len() * lanes);
    let mut fillers = 0;
    for head in heads {
        while !laid.rows.len().is_multiple_of(lanes) {
            // A name cannot hold a NUL, so these never meet an entry's id.
            let blank = EntryId::of(format!("\0blank\0{fillers}"));
            fillers += 1;
            laid.synthetic.insert(blank);
            laid.rows.push((blank, 0));
        }
        let id = EntryId::of(format!("\0group\0{}", head.label));
        laid.synthetic.insert(id);
        laid.heads.insert(id, *head);
        laid.rows.push((id, head.len as u64));
        laid.rows.extend(visible[head.start..head.start + head.len].iter().map(version));
    }
    laid
}

#[cfg(test)]
mod tests {
    use super::*;
    use trove_fs::EntryKind;

    #[test]
    fn a_sort_starts_from_an_order_older_than_the_entries() {
        let named = |names: &[&str]| -> Vec<Entry> { names.iter().map(|n| Entry::new(n, EntryKind::File)).collect() };
        let sort = Sort { order: SortOrder::default(), column: None, facts: Arc::default() };
        let entries = named(&["d", "b", "c"]);
        for old in [&[][..], &[1, 2, 0], &[3, 1, 4, 0, 2]] {
            assert_eq!(sorted(&entries, old, &sort), [1, 2, 0], "from {old:?}");
        }
    }
}
