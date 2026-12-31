//! One tab: its location and history, the streaming listing, sort, filter, selection, scroll
//! and view mode, and the content it draws. A notify here re-renders this tab's content and
//! whatever observes it (the status bar, the preview), never the sidebar or the other tabs.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use trove_i18n::tr;

use nd::components::services::show_context_menu;
use nd::components::{ContextMenuRequested, MenuTie, ScopedContainer};
use nd::core::WindowId;
use nd::prelude::*;
use nd::virtual_list::{List, SelectionChanged};
use trove_fs::{
    Change, Entry, EntryId, EntryKind, IdMap, IdSet, ListError, ListEvent, Listing, Meta, SortKey, SortOrder, Usage,
};
use trove_ops::browse;

use crate::actions::{DRAG_FILES, DropOnto, FILES, Item, Items, OpenPlaceInNewTab, RENAMING, refuses};
use crate::arrange::{Col, ColumnSet, Group};
use crate::format::{self, Today};
use crate::icons;
use crate::location::Location;
use crate::menus;
use crate::ops::{self, Clip, Origin};
use crate::pump::pump;
use crate::rows::{self, Laid, Rows};
use crate::trash::{self, TrashInfo};
use crate::zoom::{RowSize, TileSize, Zoom};

const TYPE_SELECT_WINDOW: f64 = 0.8;
const SIZE_W: f32 = 96.;
const KIND_W: f32 = 132.;
const DATE_W: f32 = 168.;
const NAME_MIN: f32 = 200.;
const NAME_MAX: f32 = 560.;
/// The share of a wide window the names grow to before the other columns take the rest.
const NAME_SHARE: f32 = 0.5;
/// What a still-unmeasured content area is taken to be on the first frame.
const DEFAULT_WIDTH: f32 = 760.;
const ORIGIN_W: f32 = 220.;
/// How long a job's results wait for the listing to show them before selection gives up.
const PENDING_FOR: f64 = 4.;
pub const RENAME_FIELD: &str = "rename";
/// The listing's box, whatever it shows: it takes the keys itself only when no list shows.
pub const VIEW_ID: &str = "files";
pub const TABLE_ID: &str = "files-table";
pub const GRID_ID: &str = "files-grid";

/// A name being edited in place.
#[derive(Clone, Debug, PartialEq)]
pub struct Rename {
    pub id: EntryId,
    pub original: String,
    pub text: SharedString,
    pub error: Option<String>,
    /// The rename job running for it; the field stays until it ends.
    pub job: Option<trove_ops::JobId>,
}

/// What a finished job made, selected as soon as the listing has it.
struct Pending {
    ids: Vec<EntryId>,
    rename: bool,
    until: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    List,
    Grid,
    Columns,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Load {
    Loading,
    /// No first chunk after a second: a slow or dead mount.
    Slow,
    Listed,
    Complete,
    Failed(ListError),
}

impl Load {
    /// Whether every name is in, with or without its size and dates.
    pub fn is_listed(&self) -> bool {
        matches!(self, Self::Listed | Self::Complete)
    }
}

pub struct Tab {
    pub(crate) location: Location,
    back: Vec<Location>,
    forward: Vec<Location>,
    /// As they arrived. Shared with the thread that arranges them, and not changed until it ends.
    pub(crate) entries: Arc<Vec<Entry>>,
    index: IdMap<usize>,
    /// Places in `entries` as last sorted, and whether they need sorting again.
    order: Arc<Vec<u32>>,
    unsorted: bool,
    /// What the folder shows with no filter, as last arranged.
    total: usize,
    /// The run of [`Tab::refresh`] on another thread, and whether what it started from changed.
    arranging: Option<u64>,
    arrangements: u64,
    superseded: bool,
    /// The listing's events that came during that run.
    held: Vec<ListEvent>,
    /// Entries that left, for the rows that still show them until the next rows land.
    gone: IdMap<Entry>,
    /// The selection and cursor to put back with the next rows.
    restore: Option<(Vec<EntryId>, Option<EntryId>)>,
    versions: Arc<IdMap<u64>>,
    /// Full paths of Recent's entries, which share no folder.
    paths: HashMap<EntryId, PathBuf>,
    pub(crate) visible: Vec<EntryId>,
    pub(crate) table: ListState<EntryId>,
    grid: ListState<EntryId>,
    pub(crate) view: View,
    pub(crate) sort: SortOrder,
    recent_sort: SortOrder,
    pub(crate) show_hidden: bool,
    search: Entity<TextFieldState>,
    query: SharedString,
    load: Load,
    reloading: bool,
    listing: Option<Listing>,
    events: Option<flume::Receiver<ListEvent>>,
    recent: Option<flume::Receiver<Vec<(PathBuf, Entry)>>>,
    usage: Option<flume::Receiver<Option<Usage>>>,
    generation: u64,
    free: Option<Usage>,
    waiting_for: SharedString,
    pub(crate) today: Today,
    typed: String,
    typed_at: f64,
    /// The row the last click or key landed on, which Enter opens.
    cursor: Option<EntryId>,
    /// Selected and scrolled to as soon as the listing has it: the folder just left on the way
    /// up, or the file named on the command line.
    reveal: Option<EntryId>,
    /// Items "Show in folder" named: selected once the folder has listed its names.
    show_items: Vec<EntryId>,
    table_width: f32,
    /// The tiles last drawn selected. The grid redraws a tile only when its version moves, and
    /// a tile draws its own selection, so a change of selection bumps the tiles it touches.
    lit: IdSet,
    /// The location came off the command line and may name a file: on `NotADirectory` the
    /// tab opens its folder with it selected instead of failing.
    maybe_file: bool,
    home: PathBuf,
    trash: PathBuf,
    window: Option<WindowId>,
    /// The tab its window shows.
    front: bool,
    renaming: Option<Rename>,
    cut: HashSet<EntryId>,
    pending: Option<Pending>,
    /// The listing is a trash's `files` folder.
    in_trash: bool,
    trash_info: HashMap<EntryId, TrashInfo>,
    trash_asked: HashSet<EntryId>,
    /// An element to focus on the next frame, for state changes that arrive without a window.
    focus_next: Option<&'static str>,
    /// The element [`Tab::focus_target`] named on the last frame, none before the first.
    focus_shown: (&'static str, u64),
    /// The generation whose first names `TROVE_TRACE` reported.
    names_traced: u64,
    /// The rows the view's list was last given.
    synced: (View, Vec<(EntryId, u64)>),
    /// Picking for another app: which files list, and activating a file accepts the pick.
    pick: Option<Arc<crate::picker::Shown>>,
    zoom: Zoom,
    /// Ctrl+scroll not yet a whole zoom step: a trackpad sends fractions of a notch.
    zoom_scroll: f32,
    pinch: Option<(usize, f32)>,
    /// When a single click last opened something, on the frame clock.
    tapped_at: f64,
    _clip: Subscription,
    pub(crate) extras: crate::extras::TabExtras,
}

impl Tab {
    pub fn new(location: Location, show_hidden: bool, view: View, cx: &mut Context<Self>) -> Self {
        let zoom = Zoom::of(&crate::settings::get(cx));
        let table = ListState::new(cx).estimated_row_height(px(zoom.file_row().height));
        let grid = ListState::new(cx).estimated_row_height(px(zoom.tile().tile.1));
        let search = cx.new(|_| TextFieldState::default().placeholder(tr!("Search")));
        cx.observe(&search, |this: &mut Tab, search, cx| {
            if search.read(cx).last_event() == Some(TextEvent::Edited) {
                this.query = search.read(cx).text().clone();
                crate::trace::timed("filter", || {
                    crate::results::before_refresh(this, cx);
                    this.refresh(cx);
                    crate::results::after_refresh(this, cx);
                });
            }
        })
        .detach();
        let clip = ops::clip(cx);
        let watch_clip = cx.observe(&clip, |this: &mut Tab, clip, cx| this.sync_cut(&clip, cx));
        let weak = cx.weak_entity();
        ops::jobs(cx).update(cx, |j, _| j.register(weak));
        let mut tab = Self {
            location: location.clone(),
            back: Vec::new(),
            forward: Vec::new(),
            entries: Arc::default(),
            index: IdMap::default(),
            order: Arc::default(),
            unsorted: false,
            total: 0,
            arranging: None,
            arrangements: 0,
            superseded: false,
            held: Vec::new(),
            gone: IdMap::default(),
            restore: None,
            versions: Arc::default(),
            lit: IdSet::default(),
            paths: HashMap::new(),
            visible: Vec::new(),
            table,
            grid,
            view,
            sort: SortOrder::default(),
            recent_sort: SortOrder { key: SortKey::Modified, ascending: false, folders_first: false },
            show_hidden,
            search,
            query: SharedString::default(),
            load: Load::Loading,
            reloading: false,
            listing: None,
            events: None,
            recent: None,
            usage: None,
            generation: 0,
            free: None,
            waiting_for: SharedString::default(),
            today: Today::now(),
            typed: String::new(),
            typed_at: f64::NEG_INFINITY,
            cursor: None,
            reveal: None,
            show_items: Vec::new(),
            table_width: DEFAULT_WIDTH,
            maybe_file: false,
            home: crate::env::get().home.clone(),
            trash: crate::env::get().trash.clone(),
            window: None,
            front: false,
            renaming: None,
            cut: HashSet::new(),
            pending: None,
            in_trash: false,
            trash_info: HashMap::new(),
            trash_asked: HashSet::new(),
            focus_next: None,
            focus_shown: ("", 0),
            names_traced: 0,
            synced: (view, Vec::new()),
            pick: None,
            zoom,
            tapped_at: f64::NEG_INFINITY,
            zoom_scroll: 0.,
            pinch: None,
            _clip: watch_clip,
            extras: crate::extras::TabExtras::new(cx),
        };
        tab.arrive(&location, true, cx);
        tab.clear_listing(cx);
        tab.start_listing(location, None, cx);
        tab
    }

    /// See `maybe_file`.
    pub fn open_parent_if_file(&mut self) {
        self.maybe_file = true;
    }

    // Reading.

    pub fn location(&self) -> &Location {
        &self.location
    }

    pub fn title(&self) -> String {
        self.location.title(&self.home, &self.trash)
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn sort(&self) -> SortOrder {
        if self.location == Location::Recent { self.recent_sort } else { self.sort }
    }

    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    pub fn load_state(&self) -> &Load {
        &self.load
    }

    pub fn search(&self) -> &Entity<TextFieldState> {
        &self.search
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn free(&self) -> Option<Usage> {
        self.free
    }

    /// What the folder shows with no search: hidden entries only while they are shown.
    pub fn total(&self) -> usize {
        self.total
    }

    /// What the view shows, in order.
    pub fn visible(&self) -> &[EntryId] {
        &self.visible
    }

    /// The rows on screen, the search results' while they show.
    pub fn rows(&self) -> &[EntryId] {
        if self.extras.results.shown() { self.extras.results.rows() } else { &self.visible }
    }

    pub fn entry(&self, id: &EntryId) -> Option<&Entry> {
        self.index.get(id).and_then(|i| self.entries.get(*i)).or_else(|| self.gone.get(id))
    }

    pub fn visible_names(&self) -> Vec<String> {
        self.visible.iter().filter_map(|id| self.entry(id)).map(|e| e.name.to_string()).collect()
    }

    pub fn list_state(&self) -> &ListState<EntryId> {
        match self.view {
            View::List => &self.table,
            View::Grid => &self.grid,
            View::Columns => &self.extras.columns.current,
        }
    }

    fn list_state_mut(&mut self) -> &mut ListState<EntryId> {
        match self.view {
            View::List => &mut self.table,
            View::Grid => &mut self.grid,
            View::Columns => &mut self.extras.columns.current,
        }
    }

    pub fn selected(&self) -> Vec<EntryId> {
        if self.extras.results.shown() {
            return self.extras.results.selected();
        }
        self.list_state().selected()
    }

    pub fn selected_names(&self) -> Vec<String> {
        self.selected().iter().filter_map(|id| self.entry(id)).map(|e| e.name.to_string()).collect()
    }

    pub fn path_of(&self, id: &EntryId) -> Option<PathBuf> {
        if let Some(p) = self.extras.results.path_of(id) {
            return Some(p);
        }
        if let Some(p) = self.paths.get(id) {
            return Some(p.clone());
        }
        Some(self.entry(id)?.path_in(self.location.dir()?))
    }

    pub fn today(&self) -> &Today {
        &self.today
    }

    // Navigation. Nothing here waits on the old listing: dropping it cancels its threads.

    pub fn navigate(&mut self, to: Location, window: &mut Window, cx: &mut Context<Self>) {
        if to == self.location {
            return;
        }
        let from = std::mem::replace(&mut self.location, to.clone());
        self.back.push(from.clone());
        self.forward.clear();
        self.clear_search(window, cx);
        self.reveal = child_of(&from, &to);
        self.load(to, cx);
    }

    /// Opens `dir` with `file` selected in it: a file path given on the command line.
    pub fn reveal_in(&mut self, file: &Path, cx: &mut Context<Self>) {
        self.reveal = file.file_name().map(EntryId::of);
        self.apply_reveal(cx);
    }

    /// Selects `items` of this tab's folder once it has listed, the first scrolled to: "Show in
    /// folder" with several files.
    pub fn reveal_items(&mut self, items: &[PathBuf], cx: &mut Context<Self>) {
        self.show_items = items.iter().filter_map(|p| p.file_name()).map(EntryId::of).collect();
        self.apply_reveal(cx);
    }

    pub fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(to) = self.back.pop() else { return };
        let from = std::mem::replace(&mut self.location, to.clone());
        self.forward.push(from.clone());
        self.clear_search(window, cx);
        self.reveal = child_of(&from, &to);
        self.load(to, cx);
    }

    pub fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(to) = self.forward.pop() else { return };
        let from = std::mem::replace(&mut self.location, to.clone());
        self.back.push(from.clone());
        self.clear_search(window, cx);
        self.reveal = child_of(&from, &to);
        self.load(to, cx);
    }

    pub fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(parent) = self.location.parent() {
            self.navigate(parent, window, cx);
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        crate::sysicons::reload(cx);
        let keep = self.selected();
        self.reloading = true;
        self.start_listing(self.location.clone(), None, cx);
        self.reveal = keep.first().copied();
    }

    fn load(&mut self, location: Location, cx: &mut Context<Self>) {
        self.extras.arrange.filter = None;
        self.arrive(&location, false, cx);
        self.clear_listing(cx);
        self.start_listing(location, None, cx);
    }

    fn clear_listing(&mut self, cx: &mut Context<Self>) {
        self.reloading = false;
        self.entries = Arc::default();
        self.index.clear();
        self.order = Arc::default();
        self.unsorted = false;
        self.total = 0;
        self.arranging = None;
        self.gone.clear();
        self.versions = Arc::default();
        self.paths.clear();
        self.visible.clear();
        self.synced.1.clear();
        self.extras.arrange.heads.clear();
        self.extras.arrange.details.clear();
        for state in [&mut self.table, &mut self.grid] {
            state.set_items(Vec::new(), cx);
            state.scroll_to_top(cx);
        }
    }

    fn start_listing(&mut self, location: Location, existing: Option<crate::columns::Level>, cx: &mut Context<Self>) {
        self.listing = None;
        self.events = None;
        self.recent = None;
        self.usage = None;
        self.generation += 1;
        self.cursor = None;
        self.typed.clear();
        self.renaming = None;
        self.pending = None;
        self.held.clear();
        self.restore = None;
        self.show_items.clear();
        self.trash_info.clear();
        self.trash_asked.clear();
        self.in_trash = location.dir().is_some_and(|d| trash::is_trash_files(d, &self.trash));
        self.load = Load::Loading;
        self.free = None;
        self.today = Today::now();
        crate::thumbs::cancel(cx);
        let columns = &self.extras.columns;
        crate::dropbox::forget(|dir| columns.has(dir), cx);
        let shown = location.dir();
        self.extras.git.retain(|dir| shown == Some(dir) || columns.has(dir));
        shown.inspect(|dir| self.extras.git.changed(dir));
        self.extras.marks.clear();
        let generation = self.generation;
        crate::trace::mark("load");
        let me = cx.weak_entity();
        match &location {
            Location::Dir(dir) => {
                let listing = if let Some(level) = existing {
                    self.order = Arc::new((0..level.entries.len() as u32).collect());
                    self.entries = Arc::new(level.entries);
                    self.index = level.index;
                    self.visible = level.list.items();
                    self.total = self.visible.len();
                    self.load = level.load;
                    self.extras.columns.current = level.list;
                    self.extras.columns.current.set_selected(Vec::new(), cx);
                    self.extras.columns.current.invalidate_all(cx);
                    self.reorder(cx);
                    if self.load == Load::Slow {
                        self.waiting_for = self.volume_name().into();
                    }
                    if self.in_trash {
                        self.ask_trash_info(cx);
                    }
                    level.listing
                } else {
                    crate::columns::watch(dir.clone(), self.show_hidden, me.clone())
                };
                self.events = Some(listing.events.clone());
                self.listing = Some(listing);
                let usage = crate::env::usage(dir.clone(), Duration::from_secs(2));
                self.usage = Some(usage.clone());
                pump(usage, me, move |tab: &mut Tab, answers, cx| {
                    if tab.generation == generation {
                        tab.free = answers.into_iter().flatten().last();
                        cx.notify();
                    }
                    false
                });
            }
            Location::Recent => {
                let rx = recent_entries();
                self.recent = Some(rx.clone());
                pump(rx, me, move |tab: &mut Tab, batches, cx| {
                    if tab.generation == generation {
                        tab.apply_recent(batches.into_iter().flatten().collect(), cx);
                    }
                    false
                });
            }
        }
        cx.notify();
    }

    /// Waits up to `timeout` for the listing to finish and applies everything it sent: what a
    /// host's pump does, for tier 1 tests and the appearance audit, which run no host.
    pub fn drain(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        // nd-allow(clock-in-ui): a test drain's deadline, run with no executor
        let deadline = std::time::Instant::now() + timeout;
        if let Some(rx) = self.recent.take()
            && let Ok(batch) = rx.recv_timeout(timeout)
        {
            self.apply_recent(batch, cx);
        }
        while let Some(rx) = self.events.clone() {
            // Rows on their way land after this update, and take the events held with them.
            if matches!(self.load, Load::Complete | Load::Failed(_)) || self.arranging.is_some() {
                break;
            }
            // nd-allow(clock-in-ui): as above
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(first) = rx.recv_timeout(left) else { break };
            let mut batch = vec![first];
            batch.extend(rx.try_iter());
            self.apply(batch, cx);
        }
        // Live changes after the listing finished: what a job made lands this way.
        if let Some(rx) = self.events.clone() {
            loop {
                let mut batch: Vec<ListEvent> = rx.try_iter().collect();
                if batch.is_empty() {
                    if self.pending.is_none() || self.arranging.is_some() {
                        break;
                    }
                    match rx.recv_timeout(Duration::from_millis(1500)) {
                        Ok(e) => batch.push(e),
                        Err(_) => break,
                    }
                }
                self.apply(batch, cx);
            }
        }
        if let Some(rx) = self.usage.take() {
            self.free = rx.recv_timeout(Duration::from_millis(500)).ok().flatten();
        }
        cx.notify();
    }

    // The listing's events.

    pub(crate) fn receive_listing(
        &mut self,
        rx: &flume::Receiver<ListEvent>,
        batch: Vec<ListEvent>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.events.as_ref().is_some_and(|current| current.same_channel(rx)) {
            return crate::trace::timed("apply", || self.apply(batch, cx));
        }
        if batch.iter().any(|e| matches!(e, ListEvent::Changed(_)))
            && let Some(dir) = self.extras.columns.dir_of(rx)
        {
            self.extras.git.changed(&dir);
        }
        let sort = self.sort();
        let found = self.extras.columns.receive(rx, batch, self.show_hidden, sort, cx);
        if found {
            self.follow_git(cx);
            cx.notify();
        }
        found
    }

    fn apply(&mut self, batch: Vec<ListEvent>, cx: &mut Context<Self>) -> bool {
        // The entries are on another thread, and a change to them here would copy them all.
        if self.arranging.is_some() {
            self.held.extend(batch);
            return true;
        }
        if self.reloading {
            self.clear_listing(cx);
        }
        let mut resort = false;
        for event in batch {
            match event {
                ListEvent::Entries(chunk) => {
                    self.maybe_file = false;
                    for e in chunk {
                        resort |= self.insert(e);
                    }
                    if self.load == Load::Slow {
                        self.load = Load::Loading;
                    }
                }
                ListEvent::Meta(metas) => {
                    for (id, meta) in metas {
                        resort |= self.set_meta(id, meta);
                    }
                }
                ListEvent::Listed { .. } => {
                    if !matches!(self.load, Load::Failed(_) | Load::Complete) {
                        self.load = Load::Listed;
                    }
                }
                ListEvent::Complete => {
                    crate::trace::mark("complete");
                    if !matches!(self.load, Load::Failed(_)) {
                        self.load = Load::Complete;
                    }
                }
                ListEvent::Slow => {
                    if self.entries.is_empty() {
                        self.load = Load::Slow;
                        self.waiting_for = self.volume_name().into();
                    }
                }
                ListEvent::Error(ListError::NotADirectory) if self.maybe_file => {
                    self.maybe_file = false;
                    if let Location::Dir(file) = self.location.clone()
                        && let Some(dir) = file.parent()
                    {
                        self.location = Location::Dir(dir.to_path_buf());
                        self.load(self.location.clone(), cx);
                        self.reveal_in(&file, cx);
                        return false;
                    }
                }
                ListEvent::Error(e) => self.load = Load::Failed(e),
                ListEvent::Changed(changes) => {
                    if let Some(dir) = self.location.dir() {
                        crate::sysicons::changed(dir, &changes, cx);
                        self.extras.git.changed(dir);
                    }
                    for change in changes {
                        resort |= self.change(change);
                    }
                }
            }
        }
        if resort {
            self.resort();
        }
        self.refresh(cx);
        if self.in_trash {
            self.ask_trash_info(cx);
        }
        self.follow_git(cx);
        true
    }

    fn apply_recent(&mut self, batch: Vec<(PathBuf, Entry)>, cx: &mut Context<Self>) {
        if self.reloading {
            self.clear_listing(cx);
        }
        for (path, entry) in batch {
            self.paths.insert(entry.id, path);
            self.insert(entry);
        }
        self.load = Load::Complete;
        self.resort();
        self.refresh(cx);
    }

    /// Adds an entry the view has not seen; true when the order needs work.
    fn insert(&mut self, e: Entry) -> bool {
        if self.index.contains_key(&e.id) {
            return false;
        }
        self.index.insert(e.id, self.entries.len());
        Arc::make_mut(&mut self.entries).push(e);
        true
    }

    fn set_meta(&mut self, id: EntryId, meta: Meta) -> bool {
        let sort = self.sort();
        let Some(&i) = self.index.get(&id) else { return false };
        let entry = &mut Arc::make_mut(&mut self.entries)[i];
        let was_dir = entry.is_dir();
        entry.set_meta(meta);
        let moved = was_dir != entry.is_dir();
        self.extras.arrange.details.forget(&id);
        self.bump(id);
        moved || self.extras.arrange.column_sort.is_some() || !matches!(sort.key, SortKey::Name | SortKey::Kind)
    }

    fn change(&mut self, change: Change) -> bool {
        match change {
            Change::Added(e) => {
                let id = e.id;
                if self.index.contains_key(&id) {
                    if let Some(meta) = e.meta {
                        self.set_meta(id, meta);
                    }
                    false
                } else {
                    self.insert(e)
                }
            }
            Change::Removed(id) => self.remove(id),
            Change::Updated(id, meta) => self.set_meta(id, meta),
            Change::Renamed { from, to } => {
                let was_selected = self.selected().contains(&from);
                let id = to.id;
                self.remove(from);
                self.insert(to);
                if was_selected {
                    self.reveal = Some(id);
                }
                true
            }
        }
    }

    fn remove(&mut self, id: EntryId) -> bool {
        let Some(i) = self.index.remove(&id) else { return false };
        // The caller sorts once every change is in.
        self.gone.insert(id, Arc::make_mut(&mut self.entries).swap_remove(i));
        if let Some(moved) = self.entries.get(i) {
            self.index.insert(moved.id, i);
        }
        Arc::make_mut(&mut self.versions).remove(&id);
        true
    }

    fn resort(&mut self) {
        self.unsorted = true;
        if !self.extras.arrange.sorts_by_costly() {
            self.extras.arrange.details.read_whole(Vec::new());
        }
    }

    /// Sorts and lists again after what orders the listing changed.
    pub(crate) fn reorder(&mut self, cx: &mut Context<Self>) {
        self.resort();
        self.refresh(cx);
    }

    /// Works out what shows from the entries, the sort, the hidden toggle and the filters, and
    /// hands the keys to the view in use: at once in a small folder, else once a thread has, the
    /// rows shown staying until then. Only rows whose version moved render again.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.arranging.is_some() {
            self.superseded = true;
            return;
        }
        let request = self.request();
        if self.entries.len() <= rows::SAME_FRAME {
            return self.arranged(request.run(), cx);
        }
        self.arrangements += 1;
        let run = self.arrangements;
        self.arranging = Some(run);
        self.superseded = false;
        ops::background(
            cx.weak_entity(),
            move || crate::trace::timed("rows", || request.run()),
            move |tab: &mut Tab, rows, cx| {
                if tab.arranging == Some(run) {
                    crate::trace::timed("arrange", || tab.arrangement_ended(rows, cx));
                }
            },
        );
        cx.notify();
    }

    fn request(&mut self) -> rows::Request {
        let column = self.column_sort();
        let arrange = &mut self.extras.arrange;
        let sort = self.unsorted.then(|| rows::Sort {
            order: if self.location == Location::Recent { self.recent_sort } else { self.sort },
            column,
            facts: if column.is_some() { arrange.details.facts() } else { Arc::default() },
        });
        rows::Request {
            entries: self.entries.clone(),
            versions: self.versions.clone(),
            order: self.order.clone(),
            sort,
            show_hidden: self.show_hidden,
            filters: [Filter::new(self.query.trim()), Filter::new(arrange.filter_text().trim())],
            pick: self.pick.clone(),
            group: if self.view == View::Columns { Group::None } else { arrange.group },
            today: self.today.clone(),
            view: self.view,
            // Search results cover the listing; its list catches up when they go, which spares a
            // keystroke handing a 100k-row list over that nobody sees.
            lanes: (!self.extras.results.shown()).then(|| self.list_lanes()),
        }
    }

    /// Takes the rows unless something they depend on changed meanwhile, then what waited.
    fn arrangement_ended(&mut self, rows: Rows, cx: &mut Context<Self>) {
        self.arranging = None;
        let again = std::mem::take(&mut self.superseded);
        if !again {
            self.arranged(rows, cx);
        }
        let held = std::mem::take(&mut self.held);
        if !held.is_empty() {
            self.apply(held, cx);
        } else if again {
            self.refresh(cx);
        }
    }

    fn arranged(&mut self, rows: Rows, cx: &mut Context<Self>) {
        self.gone.clear();
        self.order = rows.order;
        self.total = rows.total;
        self.visible = rows.visible;
        self.extras.arrange.heads = rows.heads;
        if std::mem::take(&mut self.unsorted) && self.extras.arrange.sorts_by_costly() {
            self.extras.arrange.details.read_whole(rows.unread);
        }
        if !self.extras.results.shown() {
            match rows.laid {
                Some(laid) if rows.view == self.view && laid.lanes == self.list_lanes() => self.hand_over(laid, cx),
                _ => self.sync_view(cx),
            }
        }
        if let Some((keys, cursor)) = self.restore.take() {
            self.restore_selection(keys, cursor, cx);
        }
        self.apply_reveal(cx);
        self.apply_pending(cx);
        if self.extras.arrange.details.sorting() {
            self.schedule_details(cx);
        }
        cx.notify();
    }

    /// The tiles to a row the list in use lays out, search results over it or not.
    fn list_lanes(&self) -> usize {
        match self.view {
            View::Grid => self.grid.handle().0.borrow().lanes().max(1),
            _ => 1,
        }
    }

    fn sync_view(&mut self, cx: &mut Context<Self>) {
        let heads: &[_] = if self.view == View::Columns { &[] } else { &self.extras.arrange.heads };
        let laid = rows::lay_out(&self.visible, heads, self.list_lanes(), &self.versions);
        self.hand_over(laid, cx);
    }

    fn hand_over(&mut self, laid: Laid, cx: &mut Context<Self>) {
        let Laid { rows, heads, synthetic, lanes } = laid;
        let arrange = &mut self.extras.arrange;
        (arrange.rows_heads, arrange.synthetic, arrange.lanes) = (heads, Rc::new(synthetic), lanes);
        // The list hashes every row it is handed, which on 100k rows is longer than a frame,
        // so the same rows at the same versions are not handed over again.
        if self.view != View::Columns && self.synced.0 == self.view && self.synced.1 == rows {
            return;
        }
        self.list_state_mut().set_items_versioned(rows.iter().copied(), cx);
        self.synced = (self.view, rows);
    }

    fn apply_reveal(&mut self, cx: &mut Context<Self>) {
        if !self.show_items.is_empty() && matches!(self.load, Load::Listed | Load::Complete) {
            let shown: HashSet<EntryId> = self.visible.iter().copied().collect();
            let ids: Vec<EntryId> =
                std::mem::take(&mut self.show_items).into_iter().filter(|id| shown.contains(id)).collect();
            if let Some(&first) = ids.first() {
                self.cursor = Some(first);
                let state = self.list_state_mut();
                state.set_selected(ids, cx);
                state.scroll_to(first, Align::Nearest, px(0.), cx);
                cx.notify();
            }
        }
        let Some(id) = self.reveal else { return };
        if !self.visible.contains(&id) {
            return;
        }
        self.reveal = None;
        self.select_only(id, cx);
    }

    fn volume_name(&self) -> String {
        let Some(dir) = self.location.dir() else { return tr!("the folder").to_owned() };
        let vols = crate::env::volumes();
        vols.iter()
            .filter(|v| dir.starts_with(&v.mount_point))
            .max_by_key(|v| v.mount_point.components().count())
            .map(|v| {
                if !v.label.is_empty() {
                    v.label.clone()
                } else {
                    v.mount_point
                        .file_name()
                        .map_or_else(|| tr!("the disk").to_owned(), |n| n.to_string_lossy().into_owned())
                }
            })
            .unwrap_or_else(|| tr!("the folder").to_owned())
    }

    // View settings.

    pub fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        if self.view == view {
            return;
        }
        let selected = self.selected();
        // The last column goes with the view, and what it plays would be heard on.
        self.pause_preview(cx);
        let regroups = self.extras.arrange.group != Group::None && [self.view, view].contains(&View::Columns);
        self.view = view;
        self.sync_view(cx);
        if regroups {
            self.refresh(cx);
        }
        self.list_state_mut().set_selected(selected.clone(), cx);
        if let Some(first) = self.cursor.or_else(|| selected.first().copied()) {
            self.list_state_mut().jump_to(first, Align::Center, px(0.), cx);
        }
        cx.notify();
    }

    /// The columns view's last column, once a file has shown there, for tests.
    pub fn column_preview(&self) -> Option<Entity<crate::preview::Preview>> {
        self.extras.columns.preview().cloned()
    }

    /// Pauses what the columns view's last column plays.
    pub fn pause_preview(&self, cx: &mut Context<Self>) {
        if let Some(preview) = self.column_preview() {
            preview.update(cx, |p, cx| p.pause(cx));
        }
    }

    /// Lists for a pick: the files `shown` passes, one row selectable unless it allows many.
    pub fn set_pick(&mut self, shown: Arc<crate::picker::Shown>, cx: &mut Context<Self>) {
        self.pick = Some(shown);
        self.refresh(cx);
    }

    pub fn picking(&self) -> bool {
        self.pick.is_some()
    }

    pub fn zoom(&self) -> Zoom {
        self.zoom
    }

    pub(crate) fn row_size(&self) -> RowSize {
        self.zoom.file_row()
    }

    pub(crate) fn tile_size(&self) -> TileSize {
        self.zoom.tile()
    }

    /// Redraws every row and tile at the sizes `zoom` gives.
    pub fn set_zoom(&mut self, zoom: Zoom, cx: &mut Context<Self>) {
        if self.zoom == zoom {
            return;
        }
        self.zoom = zoom;
        self.redraw_rows(cx);
    }

    /// Redraws every row and tile of every view.
    pub(crate) fn redraw_rows(&mut self, cx: &mut Context<Self>) {
        self.table.invalidate_all(cx);
        self.grid.invalidate_all(cx);
        self.extras.results.list.invalidate_all(cx);
        self.extras.columns.invalidate_all(cx);
        cx.notify();
    }

    pub fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_hidden != show {
            self.show_hidden = show;
            self.refresh(cx);
        }
    }

    pub fn set_sort(&mut self, sort: SortOrder, cx: &mut Context<Self>) {
        self.sort_by(sort, None, cx);
    }

    /// Sorts by `sort`, or by `column` where that has no sort key of its own.
    pub(crate) fn sort_by(&mut self, sort: SortOrder, column: Option<(Col, bool)>, cx: &mut Context<Self>) {
        if self.location == Location::Recent {
            self.recent_sort = sort;
        } else {
            self.sort = sort;
        }
        self.extras.arrange.column_sort = column;
        crate::trace::timed("sort", || self.reorder(cx));
        let (show_hidden, sort) = (self.show_hidden(), self.sort());
        self.extras.columns.set_sort(show_hidden, sort, cx);
    }

    /// Folders before files in a folder's sort, or mixed in. Recent keeps its date order.
    pub fn set_folders_first(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.sort.folders_first != on {
            self.set_folder_sort(SortOrder { folders_first: on, ..self.sort }, cx);
        }
    }

    /// The sort the tab's folders show in. Recent keeps its date order.
    pub fn set_folder_sort(&mut self, sort: SortOrder, cx: &mut Context<Self>) {
        if self.location == Location::Recent {
            self.sort = sort;
        } else {
            self.set_sort(sort, cx);
        }
    }

    fn on_sort(&mut self, e: &SortChanged, cx: &mut Context<Self>) {
        let col = Col::from_id(e.column.as_ref());
        if let Some(col) = col.filter(|c| c.sort_key().is_none()) {
            self.sort_column(col, e.direction == SortDirection::Ascending, cx);
            return self.remember(cx);
        }
        let key = col.and_then(Col::sort_key).unwrap_or(SortKey::Name);
        let ascending = e.direction == SortDirection::Ascending;
        let folders_first = self.location != Location::Recent && self.sort.folders_first;
        self.set_sort(SortOrder { key, ascending, folders_first }, cx);
        self.remember(cx);
    }

    pub fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.query.is_empty() && self.search.read(cx).text().is_empty() {
            return false;
        }
        self.search.update(cx, |s, cx| s.set_text("", window, cx));
        self.query = SharedString::default();
        crate::results::before_refresh(self, cx);
        self.refresh(cx);
        crate::results::after_refresh(self, cx);
        true
    }

    // Selection. The lists select as the platform does (clicks, Shift and Ctrl, the arrow
    // keys, Ctrl+A, the marquee) and report each change here.

    fn select_only(&mut self, id: EntryId, cx: &mut Context<Self>) {
        self.restore = None;
        self.cursor = Some(id);
        let state = self.list_state_mut();
        state.set_selected(vec![id], cx);
        state.scroll_to(id, Align::Nearest, px(0.), cx);
        cx.notify();
    }

    pub(crate) fn on_selection_change(&mut self, e: &SelectionChanged<EntryId>, cx: &mut Context<Self>) {
        self.pending = None;
        self.restore = None;
        self.cursor = e.cursor.or_else(|| e.keys.last().copied());
        cx.notify();
    }

    /// Selects the row `by` rows from the cursor, wrapping round: Quick Look's arrows.
    pub fn select_step(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.extras.results.shown() {
            self.extras.results.select_step(by, cx);
            return cx.notify();
        }
        if let Some(id) = step_in(&self.visible, self.cursor, by) {
            self.select_only(id, cx);
        }
    }

    /// Escape: clears the search first, then the selection.
    pub fn deselect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.clear_search(window, cx) || self.close_filter(cx) {
            return;
        }
        self.restore = None;
        self.list_state_mut().set_selected(Vec::new(), cx);
        self.cursor = None;
        cx.notify();
    }

    /// Type-select: characters typed within a short pause build a prefix, and the first name
    /// in natural order starting with it is selected.
    pub fn type_select(&mut self, c: char, now: f64, cx: &mut Context<Self>) {
        if self.extras.results.shown() {
            self.extras.results.type_select(c, now, cx);
            return cx.notify();
        }
        if now - self.typed_at > TYPE_SELECT_WINDOW {
            self.typed.clear();
        }
        self.typed_at = now;
        self.typed.push(c);
        let prefix = self.typed.to_lowercase();
        let found = self
            .visible
            .iter()
            .filter_map(|id| self.entry(id))
            .filter(|e| e.name.to_lowercase().starts_with(&prefix))
            .min_by(|a, b| trove_fs::natural_cmp(&a.name, &b.name))
            .map(|e| e.id);
        if let Some(id) = found {
            self.select_only(id, cx);
        }
    }

    /// The entry to open with Enter or a double click: the cursor's row, else the only one
    /// selected.
    pub fn target(&self) -> Option<EntryId> {
        if self.extras.results.shown() {
            return self.extras.results.target();
        }
        let selected = self.selected();
        self.cursor.filter(|c| selected.contains(c)).or_else(|| selected.first().copied())
    }

    /// Whether `id` names a folder this tab can go into.
    pub fn is_folder(&self, id: &EntryId) -> bool {
        if self.extras.results.shown() {
            return self.extras.results.is_dir(id);
        }
        self.listed_folder(id)
    }

    /// Whether `id` names a folder of the listing, results or not.
    fn listed_folder(&self, id: &EntryId) -> bool {
        self.entry(id).is_some_and(listed_folder)
    }

    /// Tiles to a row: what Up and Down step by.
    pub fn lanes(&self) -> usize {
        match self.view {
            View::Grid if !self.extras.results.shown() => self.grid.handle().0.borrow().lanes().max(1),
            _ => 1,
        }
    }

    pub fn set_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let width = (width - 2. * f32::from(cx.theme().spacing.list_gutter)).max(0.);
        if (self.table_width - width).abs() < 0.5 {
            return;
        }
        self.table_width = width;
        self.table.invalidate_all(cx);
        cx.notify();
    }

    // Drawing.

    /// The table's columns by id, in order: a trash shows where each item came from and when
    /// it was deleted instead of the chosen ones.
    /// A narrow pane drops Kind, then Size, from the default set before the names get too short
    /// to read; columns chosen by hand stay and narrow instead.
    fn column_ids(&self) -> Vec<&'static str> {
        if crate::theme::adwaita() && self.table_width < NAME_MIN + DATE_W {
            return vec!["name"];
        }
        if self.in_trash {
            if crate::theme::adwaita() && self.table_width < NAME_MIN + ORIGIN_W + DATE_W + SIZE_W {
                return if self.table_width < NAME_MIN + ORIGIN_W + DATE_W {
                    vec!["name", "deleted"]
                } else {
                    vec!["name", "origin", "deleted"]
                };
            }
            return vec!["name", "origin", "deleted", "size"];
        }
        let chosen = self.extras.arrange.columns;
        if chosen != ColumnSet::default() {
            return std::iter::once("name").chain(chosen.iter().map(Col::id)).collect();
        }
        if self.table_width - SIZE_W - KIND_W - DATE_W >= NAME_MIN {
            vec!["name", "size", "kind", "modified"]
        } else if self.table_width - SIZE_W - DATE_W >= NAME_MIN {
            vec!["name", "size", "modified"]
        } else {
            vec!["name", "modified"]
        }
    }

    pub fn columns(&self) -> Vec<Column> {
        let sort = self.sort();
        let column_sort = self.extras.arrange.column_sort;
        let direction = |up: bool| if up { SortDirection::Ascending } else { SortDirection::Descending };
        let col = |id: &'static str, title: &'static str, width: f32, sorted: Option<bool>| {
            let c = column(id, title).width(width).min_width(60.);
            match sorted {
                Some(up) => c.sorted(direction(up)),
                None => c.sortable(),
            }
        };
        let by = |key: SortKey| (column_sort.is_none() && sort.key == key).then_some(sort.ascending);
        let ids = self.column_ids();
        if ids.len() == 1 {
            return vec![col("name", tr!("Name"), self.table_width, by(SortKey::Name))];
        }
        let width_of = |id: &str| match id {
            "deleted" => DATE_W,
            "origin" => ORIGIN_W,
            id => Col::from_id(id).map_or(0., Col::width),
        };
        let rest: f32 = ids.iter().map(|id| width_of(id)).sum();
        // The names grow with the window to half of it; past that the details share the rest,
        // so a wide window keeps them beside the names with no empty band at the end.
        let name = if self.in_trash {
            (self.table_width - rest).max(NAME_MIN)
        } else {
            (self.table_width - rest).clamp(NAME_MIN, NAME_MAX.max(self.table_width * NAME_SHARE))
        };
        let more = (self.table_width - rest - name).max(0.) / (ids.len() - 1).max(1) as f32;
        let squeeze = ((self.table_width - NAME_MIN) / rest).clamp(0., 1.);
        ids.iter()
            .map(|&id| match id {
                "name" => col("name", tr!("Name"), name, by(SortKey::Name)),
                "origin" => column("origin", tr!("Original location")).width(ORIGIN_W).min_width(60.),
                "deleted" => column("deleted", tr!("Date deleted")).width(DATE_W).min_width(60.),
                id => {
                    let c = Col::from_id(id).unwrap_or(Col::Size);
                    let sorted = match c.sort_key() {
                        Some(key) => by(key),
                        None => column_sort.filter(|(s, _)| *s == c).map(|(_, up)| up),
                    };
                    col(c.id(), c.title(), (c.width() * squeeze).max(60.) + more, sorted)
                }
            })
            .collect()
    }

    fn cell(&mut self, id: EntryId, col: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.extras.arrange.synthetic.contains(&id) {
            return self.head_cell(id, col, cx);
        }
        let col_id = self.column_ids().get(col).copied().unwrap_or("name");
        let extra = Col::from_id(col_id).filter(|c| !matches!(c, Col::Size | Col::Kind | Col::Modified));
        if extra.is_some_and(Col::costly) {
            self.want_details(id, cx);
        }
        let Some(e) = self.entry(&id) else { return div().into_any_element() };
        if col_id == "name"
            && let Some(r) = self.renaming.as_ref().filter(|r| r.id == id)
        {
            return self.rename_field(r, false, window, cx);
        }
        let size = self.row_size();
        let thumb =
            if col_id == "name" { crate::thumbs::for_entry(self.path_of(&id), e, size.art, window, cx) } else { None };
        let emblems = if col_id == "name" { self.emblems(&id, cx) } else { Default::default() };
        let marks = if col_id == "name" { crate::marks::lookup(self, &id, cx) } else { None };
        let Some(e) = self.entry(&id) else { return div().into_any_element() };
        let theme = &crate::theme::on_view(cx);
        let info = self.trash_info.get(&id);
        let quiet = |s: String| text(s).text_color(theme.text.secondary).tabular_nums().truncate().into_any_element();
        let content = match col_id {
            "name" => {
                let symlinked = matches!(e.kind, EntryKind::Symlink { .. }) && e.is_dir();
                let glyph = if symlinked { icons::symlinked_folder() } else { icons::for_kind(e.file_kind) };
                h_flex()
                    .gap(theme.spacing.sm)
                    .min_w_0()
                    .child(crate::thumbs::row_art(thumb, glyph, icons::tint(e.file_kind, theme), size))
                    .child(div().flex_1().min_w_0().child(
                        text(e.name.to_string()).truncate().when(e.hidden, |t| t.text_color(theme.text.secondary)),
                    ))
                    .children(emblems.line(&e.name, theme))
                    .children(
                        marks.map(|m| crate::marks::line(&m, theme).flex_none().id(crate::marks::test_id(&e.name))),
                    )
                    .into_any_element()
            }
            "size" if e.is_dir() && e.meta.as_ref().and_then(|m| m.child_count).is_none() => quiet("--".to_owned()),
            "size" => quiet(size_text(e)),
            "kind" => quiet(e.file_kind.label().to_owned()),
            "origin" => quiet(info.and_then(|i| i.origin.as_ref()).map(|p| self.place_label(p)).unwrap_or_default()),
            "deleted" => quiet(
                info.and_then(|i| i.deleted.as_deref())
                    .map(|d| trash::deleted_label(d, &self.today))
                    .unwrap_or_default(),
            ),
            _ => match extra {
                Some(c) => quiet(crate::arrange::column_text(c, e, &self.extras.arrange.details, &self.today)),
                None => {
                    quiet(e.meta.as_ref().and_then(|m| m.modified).map(|t| self.today.modified(t)).unwrap_or_default())
                }
            },
        };
        let row = crate::theme::inset_row(theme)
            .when(col_id == "name", |d| d.id(row_id(&e.name)))
            .h(px(size.height))
            .when(self.cut.contains(&id), |d| d.opacity(0.5))
            .child(content);
        self.file_events(row, id, cx).into_any_element()
    }

    /// A group header's row: its name and count under the names.
    fn head_cell(&self, id: EntryId, col: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = &crate::theme::on_view(cx);
        let row = crate::theme::inset_row(theme).h(px(self.row_size().height));
        match self.extras.arrange.head(&id).filter(|_| col == 0) {
            Some(head) => row
                .id(group_id(head.label))
                .gap(theme.spacing.sm)
                .child(text(trove_i18n::text(head.label)).font_weight(FontWeight::SEMIBOLD).truncate())
                .child(text(format::group(head.len)).text_color(theme.text.secondary).tabular_nums())
                .into_any_element(),
            None => row.into_any_element(),
        }
    }

    /// A group header's tile, or the blank that keeps a group on lines of its own.
    fn head_tile(&self, id: EntryId, cx: &mut Context<Self>) -> AnyElement {
        let theme = &crate::theme::on_view(cx);
        let tile = v_flex().w_full().h(px(self.tile_size().tile.1)).items_center().justify_center();
        match self.extras.arrange.head(&id) {
            Some(head) => tile
                .id(group_id(head.label))
                .child(text(trove_i18n::text(head.label)).font_weight(FontWeight::SEMIBOLD).text_center().line_clamp(2))
                .child(text(format::group(head.len)).text_color(theme.text.secondary).tabular_nums())
                .into_any_element(),
            None => tile.into_any_element(),
        }
    }

    /// A row's or tile's menu, a click opening it under the single click setting, and a middle
    /// click on a folder opening it in a new tab.
    pub(crate) fn file_events(&self, d: Div, id: EntryId, cx: &mut Context<Self>) -> Div {
        let Some(path) = self.path_of(&id) else { return d };
        let (me, tap) = (cx.weak_entity(), cx.weak_entity());
        let d = d
            .update_scope(|s| s.context_menu = true)
            .on(move |e: &ContextMenuRequested, window, cx| {
                Tab::engage(&me, window, cx);
                let turn = crate::presses::take_turn(cx);
                let Some((target, items)) = me.update(cx, |t, cx| (t.menu_target(id, cx), t.items(cx))) else {
                    return;
                };
                let (at, window) = (*e, window.id());
                let left_top = move |cx: &App| cx.backend().probe(at.node).bounds.map(|b| b.origin).unwrap_or_default();
                let (clicked, active) = (left_top(cx), cx.active_window());
                let show = move |target: &menus::Target, cx: &mut App| {
                    let menu = menus::on_items(menus::files(ContextMenu::default(), target), &items);
                    // The row may have moved under the pointer since.
                    let now = left_top(cx);
                    let (x, y) = (at.x + clicked.x - now.x, at.y + clicked.y - now.y);
                    show_context_menu(cx, window, at.node, x, y, menu);
                };
                if target.in_trash || target.inside {
                    return show(&target, cx);
                }
                // An open menu cannot change, so it waits for the apps and actions it lists.
                let me = me.clone();
                let (paths, apps) = (target.paths.clone(), target.opens_with());
                let mut target = target;
                ops::look_up_menu(paths, apps, move |extra, cx| {
                    let focus = cx.active_window();
                    let current = crate::presses::turn(cx) == turn
                        && (focus.is_none_or(|w| w == window) || focus == active)
                        && cx.window_of(at.node) == Some(window)
                        && me.upgrade().is_some_and(|t| {
                            let t = t.read(cx);
                            t.front && t.selected_paths() == target.paths
                        });
                    if current {
                        target.actions = extra.actions;
                        target.converts = extra.converts;
                        show(&target, cx);
                    }
                });
            })
            .on_tap(move |e: &TapEvent, window, cx| {
                Tab::engage(&tap, window, cx);
                let _ = tap.update(cx, |t, cx| t.tapped(id, e, window, cx));
            });
        if !self.is_folder(&id) {
            return d;
        }
        d.on_middle_click(move |_: &MiddleClickEvent, window, cx| {
            cx.dispatch_action(window.id(), &OpenPlaceInNewTab(Location::Dir(path.clone())));
        })
    }

    /// Where a drop on a row or on empty space goes: into the folder dropped on, else the folder
    /// shown. Nothing lands in an archive, a trash, in Recent or on the results' empty space.
    fn drop_dest(&self, on: Option<EntryId>) -> Option<PathBuf> {
        match on {
            Some(id) if self.is_folder(&id) => self.path_of(&id),
            _ if self.extras.results.shown() => None,
            _ => self.location.dir().map(Path::to_path_buf),
        }
        .filter(|dir| browse::archive_of(dir).is_none())
    }

    /// What a dragged row carries: its path. A drag has no way to say one that is not text.
    fn drag_id(&self, id: &EntryId) -> Option<SharedString> {
        Some(self.path_of(id)?.to_str()?.to_owned().into())
    }

    /// The name field of a rename in progress, in a row or (`tile`) under a tile's picture.
    pub(crate) fn rename_field(&self, r: &Rename, tile: bool, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let size = self.row_size();
        let picture = self
            .entry(&r.id)
            .filter(|_| !tile)
            .and_then(|e| crate::thumbs::for_entry(self.path_of(&r.id), e, size.art, window, cx));
        let theme = &crate::theme::on_view(cx);
        let (change, end, cancel) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        let folder = self.listed_folder(&r.id);
        let field = text_field(self.pane_id(RENAME_FIELD))
            .text(r.text.clone())
            .label(tr!("Name"))
            .disabled(r.job.is_some())
            .select_on_focus(0..stem_chars(&r.original, folder))
            .flex_1()
            .min_w_0()
            .on_change(move |e: &TextChanged, _, cx| {
                let _ = change.update(cx, |t, cx| t.set_rename_text(e.text.clone(), cx));
            })
            .on_end_editing(move |e: &TextEditingEnded, _, cx| {
                let _ = end.update(cx, |t, cx| {
                    t.set_rename_text(e.text.clone(), cx);
                    t.commit_rename(cx);
                });
            })
            .on_cancel(move |_: &TextCancelled, _, cx| {
                let _ = cancel.update(cx, |t, cx| t.cancel_rename(cx));
            });
        let error = r.error.clone().map(|why| {
            text(why).id("rename-error").text_size(theme.type_scale.footnote).text_color(theme.text.danger).truncate()
        });
        if tile {
            return v_flex().w_full().gap(theme.spacing.xs).child(field).children(error).into_any_element();
        }
        let glyph = self.entry(&r.id).map(|e| {
            crate::thumbs::row_art(picture, icons::for_kind(e.file_kind), icons::tint(e.file_kind, theme), size)
        });
        crate::theme::inset_row(theme)
            .h(px(size.height))
            .gap(theme.spacing.sm)
            .children(glyph)
            .child(field)
            .children(error.map(|e| div().max_w(px(260.)).child(e)))
            .into_any_element()
    }

    /// "Documents" for a folder inside the home, else the full path.
    fn place_label(&self, p: &Path) -> String {
        if p == self.home {
            return tr!("Home").to_owned();
        }
        match p.strip_prefix(&self.home) {
            Ok(rel) => rel.display().to_string(),
            Err(_) => p.display().to_string(),
        }
    }

    fn light_tiles(&mut self, cx: &mut Context<Self>) {
        let now: IdSet = self.grid.selected().into_iter().collect();
        if now == self.lit {
            return;
        }
        let moved: Vec<EntryId> = now.symmetric_difference(&self.lit).copied().collect();
        for id in moved {
            self.bump(id);
        }
        self.lit = now;
        self.sync_view(cx);
    }

    fn tile(&mut self, id: EntryId, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.extras.arrange.synthetic.contains(&id) {
            return self.head_tile(id, cx);
        }
        let field = self.renaming.as_ref().filter(|r| r.id == id).map(|r| self.rename_field(r, true, window, cx));
        let path = self.path_of(&id);
        let emblems = self.emblems(&id, cx);
        let marks = crate::marks::lookup(self, &id, cx);
        let Some(e) = self.entry(&id) else { return div().into_any_element() };
        let lit = !crate::theme::adwaita() && self.lit.contains(&id);
        let size = self.tile_size();
        let art = crate::thumbs::tile_art(path, e, lit, size, window, cx);
        let theme = &crate::theme::on_view(cx);
        let label = match field {
            Some(field) => field,
            None => div()
                .w_full()
                .flex()
                .justify_center()
                .child(
                    div()
                        .max_w_full()
                        .px(theme.spacing.xs)
                        .rounded(theme.radius.sm)
                        .when(lit, |d| d.bg(theme.accent_fill))
                        .child(
                            text(e.name.to_string())
                                .text_size(if crate::theme::adwaita() {
                                    theme.type_scale.body
                                } else {
                                    theme.type_scale.footnote
                                })
                                .text_center()
                                .line_clamp(if marks.is_some() { 1 } else { 2 })
                                .when(lit, |t| t.text_color(theme.text.on_accent))
                                .when(e.hidden && !lit, |t| t.text_color(theme.text.secondary)),
                        ),
                )
                .into_any_element(),
        };
        // The grid fills a selected cell whole; a lit tile covers that with the listing's own
        // background and draws Finder's selection instead: a plate behind the picture and the
        // name on an accent pill.
        let tile = div().id(row_id(&e.name)).w_full().h(px(size.tile.1)).when(lit, |d| d.bg(theme.surface.view)).child(
            v_flex()
                .size_full()
                .items_center()
                .gap(theme.spacing.xs)
                .p(theme.spacing.sm)
                .when(self.cut.contains(&id), |d| d.opacity(0.5))
                .child(match emblems.line(&e.name, theme) {
                    Some(line) => div()
                        .relative()
                        .child(art)
                        .child(div().absolute().right_0().bottom_0().child(line))
                        .into_any_element(),
                    None => art.into_any_element(),
                })
                .child(label)
                .children(marks.map(|m| {
                    crate::marks::line(&m, theme).justify_center().w_full().id(crate::marks::test_id(&e.name))
                })),
        );
        self.file_events(tile, id, cx).into_any_element()
    }

    fn empty_state(&self) -> AnyElement {
        let filter = self.extras.arrange.filter_text();
        if self.query.is_empty() && !filter.is_empty() && !self.entries.is_empty() {
            return status_page(tr!("No matches"))
                .icon(icons::no_results())
                .description(tr!("Nothing in this folder is named like \u{201c}{filter}\u{201d}.", filter = filter))
                .compact()
                .into_any_element();
        }
        if !self.query.is_empty() {
            return status_page(tr!("No matches"))
                .icon(icons::no_results())
                .description(tr!("Nothing here is named like \u{201c}{query}\u{201d}.", query = self.query))
                .compact()
                .into_any_element();
        }
        match self.load {
            _ if self.arranging.is_some() => div().into_any_element(),
            Load::Listed | Load::Complete if self.location == Location::Recent => {
                status_page(tr!("Nothing recent")).icon(icons::recent()).compact().into_any_element()
            }
            Load::Listed | Load::Complete if self.in_trash && self.entries.is_empty() => {
                status_page(tr!("Trash is empty")).id("trash-empty").icon(Icon::Trash).compact().into_any_element()
            }
            Load::Listed | Load::Complete if !self.entries.is_empty() => status_page(tr!("Only hidden files"))
                .icon(Icon::EyeOff)
                .description(tr!("Press Ctrl+H to show them."))
                .compact()
                .into_any_element(),
            Load::Listed | Load::Complete => {
                status_page(tr!("Folder is empty")).icon(Icon::Folder).compact().into_any_element()
            }
            _ => div().into_any_element(),
        }
    }

    fn failure(&self, e: &ListError) -> AnyElement {
        let name = self.title();
        let (title, icon, description) = match e {
            ListError::NotFound => (
                tr!("Folder not found"),
                Icon::TriangleAlert,
                tr!("\u{201c}{name}\u{201d} was moved or deleted.", name = name),
            ),
            ListError::PermissionDenied => (
                tr!("Permission denied"),
                Icon::Lock,
                tr!("You don\u{2019}t have permission to open \u{201c}{name}\u{201d}.", name = name),
            ),
            ListError::NotADirectory => {
                (tr!("Not a folder"), Icon::TriangleAlert, tr!("\u{201c}{name}\u{201d} is a file.", name = name))
            }
            ListError::Archive(why) => (tr!("Could not open the archive"), Icon::Archive, format!("{why}.")),
            ListError::Io(why) => (tr!("Could not read the folder"), Icon::TriangleAlert, why.to_string()),
        };
        status_page(title)
            .id("listing-error")
            .icon(icon)
            .description(description)
            .when(crate::theme::adwaita(), |page| {
                page.child(button("retry", tr!("Try Again")).dispatch(crate::actions::Reload))
            })
            .into_any_element()
    }
}

/// The test id of the header over the group `label`.
pub fn group_id(label: &str) -> String {
    format!("group-{label}")
}

/// The test id of the row or tile showing the entry `name`.
pub fn row_id(name: &str) -> String {
    format!("file-{name}")
}

/// The key `by` rows from `cursor` in `rows`, wrapping round; the first or last with none.
pub(crate) fn step_in(rows: &[EntryId], cursor: Option<EntryId>, by: isize) -> Option<EntryId> {
    let n = rows.len() as isize;
    if n == 0 {
        return None;
    }
    let at = cursor.and_then(|c| rows.iter().position(|id| *id == c));
    let next = match at {
        Some(i) => (i as isize + by).rem_euclid(n),
        None if by < 0 => n - 1,
        None => 0,
    };
    rows.get(next as usize).copied()
}

/// How much of `name` a rename preselects: all of a folder's, a file's up to its extension
/// (".tar.gz" and the like counting as one), and all of a name that only starts with a dot.
pub fn stem_chars(name: &str, folder: bool) -> usize {
    let all = name.chars().count();
    if folder {
        return all;
    }
    let lower = name.to_lowercase();
    let double = [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"].iter().find(|ext| lower.ends_with(*ext));
    let cut = match double {
        Some(ext) if name.len() > ext.len() && name.is_char_boundary(name.len() - ext.len()) => {
            Some(name.len() - ext.len())
        }
        _ => name.rfind('.').filter(|at| *at > 0),
    };
    cut.map_or(all, |at| name[..at].chars().count())
}

/// The size column: bytes for files, the count for a folder once something counted it.
/// A folder, or a link not yet stat'd that may turn out to be one.
pub(crate) fn listed_folder(e: &Entry) -> bool {
    e.is_dir() || matches!(e.kind, EntryKind::Symlink { .. }) && e.meta.is_none()
}

/// The search field's filter over names: case-insensitive unless the text has a capital.
pub(crate) struct Filter {
    needle: String,
    exact: bool,
}

impl Filter {
    pub(crate) fn new(query: &str) -> Self {
        let exact = query.chars().any(char::is_uppercase);
        Self { needle: if exact { query.to_owned() } else { query.to_lowercase() }, exact }
    }

    pub(crate) fn matches(&self, name: &str) -> bool {
        let n = self.needle.as_bytes();
        if n.is_empty() {
            return true;
        }
        if self.exact {
            return name.contains(&self.needle);
        }
        // ASCII names compare in place; lowercasing each one allocates, which a keystroke over
        // 100k names feels.
        if name.is_ascii() {
            return n.len() <= name.len() && name.as_bytes().windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
        }
        name.to_lowercase().contains(&self.needle)
    }
}

fn size_text(e: &Entry) -> String {
    match &e.meta {
        Some(m) if m.kind.is_dir() => m.child_count.map_or_else(|| "--".to_owned(), |n| format::items(n as usize)),
        Some(m) => format::size(m.size),
        None if e.is_dir() => "--".to_owned(),
        None => String::new(),
    }
}

/// The entry of `child` when it sits directly inside `parent`: selected after going up.
fn child_of(child: &Location, parent: &Location) -> Option<EntryId> {
    let (c, p) = (child.dir()?, parent.dir()?);
    (c.parent()? == p).then(|| c.file_name().map(EntryId::of)).flatten()
}

/// Recent's entries, stat'd on a thread of their own: the list never touches the disk on the
/// main thread, and files that have gone since are left out.
fn recent_entries() -> flume::Receiver<Vec<(PathBuf, Entry)>> {
    let (tx, rx) = flume::bounded(1);
    let env = crate::env::get();
    let _ = std::thread::Builder::new().name("trove-recent".into()).spawn(move || {
        let found = env
            .recent(200)
            .into_iter()
            .filter_map(|path| {
                let md = std::fs::metadata(&path).ok()?;
                let kind = if md.is_dir() { EntryKind::Dir } else { EntryKind::File };
                let mut entry = Entry::new(path.file_name()?, kind);
                entry.id = EntryId::of(&path);
                let (mode, uid, gid) = trove_fs::os::mode_uid_gid(&md);
                entry.set_meta(Meta {
                    size: md.len(),
                    modified: md.modified().ok(),
                    created: md.created().ok(),
                    accessed: md.accessed().ok(),
                    mode,
                    uid,
                    gid,
                    kind,
                    child_count: None,
                });
                Some((path, entry))
            })
            .collect();
        let _ = tx.send(found);
    });
    rx
}

impl Render for Tab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.extras.appearance.changed(window) {
            self.redraw_rows(cx);
        }
        let target = self.focus_target();
        let (was, listed) = std::mem::replace(&mut self.focus_shown, (target, self.generation));
        let results = self.pane_id(crate::results::TABLE);
        if let Some(id) = self.focus_next.take() {
            if self.front {
                window.focus(id);
            }
        } else if (was, listed) != (target, self.generation) && self.front && was != results && target != results {
            // Another view, another folder (the columns mount its list in another column), or
            // one that failed, emptied or answered, put another list in place of the one with
            // the keys; a field holding them (the picker's name) keeps them. The results come and go as the search field is typed in, which keeps them;
            // the window moves them there and back itself.
            window.focus_if_lost(target);
        }
        if self.names_traced != self.generation && !self.visible.is_empty() {
            self.names_traced = self.generation;
            crate::trace::mark("names");
        }
        if self.view == View::Grid && !crate::theme::adwaita() {
            self.light_tiles(cx);
        }
        if self.view == View::Grid
            && !self.extras.arrange.heads.is_empty()
            && self.extras.arrange.lanes != self.list_lanes()
        {
            self.sync_view(cx);
        }
        let width = self.table_width;
        let theme = &crate::theme::on_view(cx);
        let me = cx.weak_entity();
        let body: AnyElement = match &self.load {
            _ if self.extras.results.shown() && self.view == View::Columns => {
                crate::columns::render_results(self, width, cx)
            }
            _ if self.extras.results.shown() => crate::results::render(self, width, cx),
            Load::Failed(e) => self.failure(e),
            Load::Slow => h_flex()
                .w_full()
                .justify_center()
                .pt(theme.spacing.xl)
                .child(
                    text(tr!("Waiting for {name}\u{2026}", name = self.waiting_for))
                        .id("waiting")
                        .text_color(theme.text.secondary),
                )
                .into_any_element(),
            _ => match self.view {
                View::List => {
                    let sort = me.clone();
                    let cell = cx.processor(Self::table_cell);
                    let list = table(self.pane_id(TABLE_ID), &self.table, self.columns(), move |id, col, w, cx| {
                        cell((id, col), w, cx)
                    })
                    .inset()
                    .estimated_row_height(px(self.row_size().height))
                    .on_sort(move |e: &SortChanged, window, cx| {
                        Tab::engage(&sort, window, cx);
                        let _ = sort.update(cx, |t, cx| t.on_sort(e, cx));
                    })
                    .selectable(self.selectable())
                    .empty(self.empty_state());
                    self.file_list(list, &self.table, cx).into_any_element()
                }
                View::Grid => {
                    let (w, h) = self.tile_size().tile;
                    let list = grid(self.pane_id(GRID_ID), &self.grid, (px(w), px(h)), cx.processor(Self::tile))
                        .gap(theme.spacing.xs)
                        .selectable(self.selectable())
                        .empty(self.empty_state());
                    self.file_list(list, &self.grid, cx).into_any_element()
                }
                View::Columns => crate::columns::render(self, cx),
            },
        };
        let (resize, menu, zoom, pinch) = (me.clone(), me.clone(), me.clone(), me);
        let banner = (self.in_trash && !self.entries.is_empty()).then(|| {
            banner("trash-banner", tr!("Items stay in the Trash until you empty it."))
                .action(tr!("Empty Trash"))
                .on_action(|_: &BannerActionClicked, window, cx| {
                    cx.dispatch_action(window.id(), &crate::actions::EmptyTrash);
                })
        });
        let body = div().id(self.pane_id("files-body")).flex_1().min_h_0().child(body);
        // The columns take drops each for its own folder. A folder a drag just opened has no list
        // to drop on until it is read.
        let whole = (self.view != View::Columns).then(|| self.drop_dest(None)).flatten();
        let body = match whole {
            Some(dir) => takes_files(body, dir),
            None => body,
        };
        let filter_bar = self.filter_bar(cx);
        // An empty listing draws no header, so its top is empty space like the rest.
        let header = self.view == View::List && !self.visible.is_empty();
        let header_menu =
            (header && !self.in_trash && !self.extras.results.shown()).then(|| (cx.weak_entity(), header_height()));
        let folder = folder_menu(menu, None);
        let view = div()
            .id(self.pane_id(VIEW_ID))
            .key_context(if self.renaming.is_some() { RENAMING } else { FILES })
            // The keys wait here only while no list shows: once one does, dropping them lets
            // `focus_if_lost` hand them on to it.
            .when(target == self.pane_id(VIEW_ID), |d| d.focusable())
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .on_resize(move |r, _, cx| {
                let _ = resize.update(cx, |t, cx| t.set_width(r.width, cx));
            })
            .on_pinch(move |e: &PinchEvent, window, cx| {
                if let Some(Some(at)) = pinch.update(cx, |t, _| t.pinch_zoom(e)) {
                    cx.dispatch_action(window.id(), &crate::actions::ZoomTo(at));
                }
            })
            .on_scroll_zoom(move |e: &ScrollZoomEvent, window, cx| {
                let Some(steps) = zoom.update(cx, |t, _| t.scroll_zoom(e.steps)) else { return };
                for _ in 0..steps.unsigned_abs() {
                    if steps > 0 {
                        cx.dispatch_action(window.id(), &crate::keys::ZoomIn);
                    } else {
                        cx.dispatch_action(window.id(), &crate::keys::ZoomOut);
                    }
                }
            })
            .context_menu_at(header_menu, folder)
            .children(banner)
            .child(body);
        v_flex().size_full().children(filter_bar).child(view)
    }
}

/// The menu of the folder `tab` shows, or of its column of `column`.
pub(crate) fn folder_menu(
    tab: WeakEntity<Tab>,
    column: Option<std::sync::Arc<Path>>,
) -> impl Fn(ContextMenu, &mut Window, &mut App) -> ContextMenu {
    move |menu, window, cx| {
        Tab::engage(&tab, window, cx);
        match tab.update(cx, |t, cx| t.here(column.as_deref(), cx)) {
            Some(Some(here)) => menus::folder(menu, &here, crate::templates::cached().as_deref().map(Vec::as_slice)),
            _ => menu,
        }
    }
}

/// The height of the table's header, which its right click opens the columns' menu on.
fn header_height() -> f32 {
    if crate::theme::adwaita() { 30. } else { 24. }
}

trait ContextMenuAt: Sized {
    /// The folder's menu, or the columns' on a right click within `header` of the top.
    fn context_menu_at(
        self,
        header: Option<(WeakEntity<Tab>, f32)>,
        folder: impl Fn(ContextMenu, &mut Window, &mut App) -> ContextMenu + 'static,
    ) -> Self;
}

impl ContextMenuAt for Div {
    fn context_menu_at(
        self,
        header: Option<(WeakEntity<Tab>, f32)>,
        folder: impl Fn(ContextMenu, &mut Window, &mut App) -> ContextMenu + 'static,
    ) -> Self {
        self.update_scope(|s| s.context_menu = true).on(move |e: &ContextMenuRequested, window, cx| {
            crate::presses::take_turn(cx);
            let on_header = header.as_ref().filter(|(_, height)| (0. ..*height).contains(&e.y));
            if let Some((tab, _)) = on_header {
                Tab::engage(tab, window, cx);
            }
            let mut menu = match on_header.and_then(|(tab, _)| tab.update(cx, |t, _| t.column_set())) {
                Some(shown) => {
                    let mut menu = ContextMenu::default();
                    menu.items.extend(crate::arrange::column_items(shown));
                    menu
                }
                None => folder(ContextMenu::default(), window, cx),
            };
            menu.tied = Some(MenuTie::Element);
            show_context_menu(cx, window.id(), e.node, e.x, e.y, menu);
        })
    }
}

impl Tab {
    fn selectable(&self) -> impl Fn(&EntryId, &App) -> bool + 'static {
        let synthetic = self.extras.arrange.synthetic.clone();
        move |id, _| !synthetic.contains(id)
    }
}

impl Tab {
    pub(crate) fn selection_mode(&self, list: List<EntryId>, state: &ListState<EntryId>) -> List<EntryId> {
        if self.pick.as_ref().is_some_and(|p| !p.multiple) {
            list.selected_opt(state.selected().first().copied())
        } else {
            list.selection(Selection::multiple())
        }
    }

    /// A listing's list: multiple selection reported back, rows dragging their paths, and drops
    /// on folders and on empty space.
    pub(crate) fn file_list(
        &self,
        list: List<EntryId>,
        state: &ListState<EntryId>,
        cx: &mut Context<Self>,
    ) -> List<EntryId> {
        let me = cx.weak_entity();
        let (sel, act, spring) = (me.clone(), me.clone(), me);
        let list = self
            .selection_mode(list, state)
            .on_selection_change(move |e: &SelectionChanged<EntryId>, window, cx| {
                Tab::engage(&sel, window, cx);
                let _ = sel.update(cx, |t, cx| t.on_selection_change(e, cx));
            })
            .on_activate(move |e: &ActivateEvent<EntryId>, window, cx| {
                Tab::engage(&act, window, cx);
                let _ = act.update(cx, |t, cx| t.activate(e.key, window, cx));
            });
        drags_files(list, self.drag_ids(state), self.drop_dests(state), move |id, window, cx| {
            let _ = spring.update(cx, |t, cx| t.spring_open(*id, window, cx));
        })
    }

    /// Where the rows `state` shows and the space beside them take a drop.
    pub(crate) fn drop_dests(&self, state: &ListState<EntryId>) -> Destinations {
        let folders = state.rendered().into_iter().filter(|id| self.is_folder(id));
        Destinations {
            here: self.drop_dest(None),
            folders: folders.filter_map(|id| Some((id, self.drop_dest(Some(id))?))).collect(),
        }
    }

    /// Opens the folder a drag rests on: as the next column, or in place of this one.
    pub(crate) fn spring_open(&mut self, id: EntryId, window: &mut Window, cx: &mut Context<Self>) {
        if self.view == View::Columns && !self.extras.results.shown() {
            self.select_only(id, cx);
        } else if let Some(path) = self.path_of(&id) {
            self.navigate(Location::Dir(path), window, cx);
        }
    }

    fn pinch_zoom(&mut self, event: &PinchEvent) -> Option<usize> {
        let (current, max) = self.zoom.step_of(self.view);
        match event.phase {
            GesturePhase::Began => {
                self.pinch = Some((current, 1.));
                None
            }
            GesturePhase::Changed => {
                let (start, scale) = self.pinch.as_mut()?;
                if !event.scale.is_finite() || event.scale <= 0. {
                    return None;
                }
                *scale *= event.scale;
                let steps = scale.log(1.3).round() as isize;
                let next = start.saturating_add_signed(steps).min(max);
                (next != current).then_some(next)
            }
            GesturePhase::Ended => {
                self.pinch = None;
                None
            }
            GesturePhase::Cancelled => self.pinch.take().map(|(start, _)| start),
        }
    }

    /// The whole zoom steps `steps` more of Ctrl+scroll makes, keeping the remainder.
    fn scroll_zoom(&mut self, steps: f32) -> i32 {
        self.zoom_scroll += steps;
        let whole = self.zoom_scroll.trunc();
        self.zoom_scroll -= whole;
        whole as i32
    }

    /// The paths the rows a drag can start on carry: the ones drawn and the ones selected.
    pub(crate) fn drag_ids(&self, state: &ListState<EntryId>) -> Rc<HashMap<EntryId, SharedString>> {
        let rows = state.rendered().into_iter().chain(state.selected());
        Rc::new(rows.filter_map(|id| Some((id, self.drag_id(&id)?))).collect())
    }

    fn table_cell(&mut self, (id, col): (EntryId, usize), window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.cell(id, col, window, cx)
    }
}

// File operations: what the menus and keys act on, inline rename, and selecting what a job
// made.
impl Tab {
    pub fn set_window(&mut self, window: WindowId) {
        self.window = Some(window);
    }

    pub fn window_id(&self) -> Option<WindowId> {
        self.window
    }

    fn origin(&self, cx: &mut Context<Self>) -> Option<Origin> {
        Some(Origin { window: self.window?, tab: Some(cx.weak_entity()) })
    }

    pub fn is_trash(&self) -> bool {
        self.in_trash
    }

    pub fn renaming(&self) -> Option<&Rename> {
        self.renaming.as_ref()
    }

    pub fn trash_info(&self, name: &str) -> Option<&TrashInfo> {
        self.trash_info.get(&EntryId::of(name))
    }

    pub(crate) fn is_cut(&self, id: &EntryId) -> bool {
        self.cut.contains(id)
    }

    pub fn cut_names(&self) -> Vec<String> {
        self.entries.iter().filter(|e| self.cut.contains(&e.id)).map(|e| e.name.to_string()).collect()
    }

    /// The selected paths, in the order the view shows them.
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        if self.extras.results.shown() {
            return self.selected().iter().filter_map(|id| self.path_of(id)).collect();
        }
        let selected: HashSet<EntryId> = self.selected().into_iter().collect();
        self.visible.iter().filter(|id| selected.contains(id)).filter_map(|id| self.path_of(id)).collect()
    }

    /// The one selected folder, for Paste into folder.
    pub fn selected_folder(&self) -> Option<PathBuf> {
        let selected = self.selected();
        match selected.as_slice() {
            [one] if self.is_folder(one) => self.path_of(one),
            _ => None,
        }
    }

    /// A right click on `id`: an unselected row takes the selection, as in Finder and GNOME
    /// Files, and the menu acts on the selection.
    pub fn menu_target(&mut self, id: EntryId, cx: &mut Context<Self>) -> menus::Target {
        if !self.selected().contains(&id) {
            self.commit_rename(cx);
            self.select_only(id, cx);
        }
        let selected = self.selected();
        let folders = selected.iter().filter(|id| self.is_folder(id)).count();
        let archive = matches!(selected.as_slice(), [one] if self.entry(one).is_some_and(|e| e.file_kind == trove_fs::FileKind::Archive));
        let paths = self.selected_paths();
        let in_trash = self.trash_selection(&paths);
        let inside = paths.iter().any(|p| browse::is_inside(p));
        let dropbox = matches!(paths.as_slice(), [one] if crate::dropbox::linkable(cx, one));
        menus::Target {
            dropbox,
            paths,
            folders,
            archive: archive && !inside,
            inside,
            in_trash,
            actions: Vec::new(),
            converts: Vec::new(),
            searching: self.extras.results.shown(),
            split: self.extras.pane.is_some(),
            recent: self.location == Location::Recent,
        }
    }

    /// What a command on the selection acts on.
    pub fn items(&self, cx: &Context<Self>) -> Items {
        let paths = self.selected_paths();
        Items {
            tab: cx.entity_id(),
            in_trash: self.trash_selection(&paths),
            sendable: self.sendable(),
            paths,
            target: self.target().and_then(|id| self.item(id)),
            folder: self.selected_folder(),
        }
    }

    pub(crate) fn emblems(&self, id: &EntryId, cx: &mut Context<Self>) -> crate::emblems::Emblems {
        self.entry(id).map(|e| crate::emblems::of(self, self.path_of(id), e, cx)).unwrap_or_default()
    }

    /// Whether another device can take all of the selection: files, none of them in a trash
    /// or an archive.
    pub fn sendable(&self) -> bool {
        let selected = self.selected();
        let paths = self.selected_paths();
        !paths.is_empty()
            && !selected.iter().any(|id| self.is_folder(id))
            && !self.trash_selection(&paths)
            && !paths.iter().any(|p| browse::is_inside(p))
    }

    /// A Home search can reach ordinary files even when started from Trash.
    fn trash_selection(&self, paths: &[PathBuf]) -> bool {
        if self.extras.results.shown() {
            !paths.is_empty() && paths.iter().all(|path| trove_fs::is_trashed(path, &self.trash))
        } else {
            self.in_trash
        }
    }

    fn item(&self, id: EntryId) -> Option<Item> {
        Some(Item { id, path: self.path_of(&id)?, is_folder: self.is_folder(&id) })
    }

    /// Whether this is the tab its window shows.
    pub fn set_front(&mut self, front: bool, cx: &mut Context<Self>) {
        self.front = front;
        if !front {
            self.pause_preview(cx);
        }
    }

    /// What the folder's menu shows, or that of the column of `column`. The first clears the
    /// selection. `None` while a name is being edited: no menu then, and the name stays as typed.
    fn here(&mut self, column: Option<&Path>, cx: &mut Context<Self>) -> Option<menus::Here> {
        if self.renaming.is_some() {
            return None;
        }
        crate::presses::take_turn(cx);
        crate::templates::refresh(cx);
        if column.is_none() && !self.selected().is_empty() {
            self.list_state_mut().set_selected(Vec::new(), cx);
            self.cursor = None;
            cx.notify();
        }
        let in_trash = column.map_or(self.in_trash, |dir| trash::is_trash_files(dir, &self.trash));
        let dir = column.or_else(|| self.location.dir());
        Some(menus::Here {
            show_hidden: self.show_hidden,
            sort: self.sort(),
            view: self.view,
            group: self.extras.arrange.group,
            columns: self.extras.arrange.columns,
            in_trash,
            recent: self.location == Location::Recent,
            archive: dir.is_some_and(|dir| browse::archive_of(dir).is_some()),
            inside: dir.is_some_and(browse::is_inside),
            column: column.map(|dir| Items {
                tab: cx.entity_id(),
                paths: Vec::new(),
                target: None,
                folder: Some(dir.to_path_buf()),
                in_trash,
                sendable: false,
            }),
        })
    }

    /// Makes the column of `dir` the active one, as a click in it does.
    pub(crate) fn enter_column(&mut self, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.view == View::Columns && self.extras.columns.has(dir) {
            self.retarget(Location::Dir(dir.to_path_buf()), None, cx);
            window.focus(self.pane_id(crate::columns::CURRENT));
        }
    }

    fn bump(&mut self, id: EntryId) {
        *Arc::make_mut(&mut self.versions).entry(id).or_insert(0) += 1;
    }

    /// Re-reads which entries here are cut and redraws the ones that changed.
    fn sync_cut(&mut self, clip: &Entity<Clip>, cx: &mut Context<Self>) {
        let Some(dir) = self.location.dir().map(Path::to_path_buf) else { return };
        let now: HashSet<EntryId> = clip
            .read(cx)
            .cut()
            .iter()
            .filter(|p| p.parent() == Some(dir.as_path()))
            .filter_map(|p| p.file_name())
            .map(EntryId::of)
            .filter(|id| self.index.contains_key(id))
            .collect();
        if now == self.cut {
            return;
        }
        let changed: Vec<EntryId> = now.symmetric_difference(&self.cut).copied().collect();
        self.cut = now;
        for id in changed {
            self.bump(id);
        }
        self.sync_view(cx);
        cx.notify();
    }

    // Inline rename.

    /// Edits the name of `item` in place, while it is still listed here.
    pub fn start_rename(&mut self, item: &Item, window: &mut Window, cx: &mut Context<Self>) {
        if self.location == Location::Recent || self.in_trash || self.path_of(&item.id).as_ref() != Some(&item.path) {
            return;
        }
        self.begin_rename(item.id, cx);
        window.focus(self.pane_id(RENAME_FIELD));
    }

    fn begin_rename(&mut self, id: EntryId, cx: &mut Context<Self>) {
        let Some(e) = self.entry(&id) else { return };
        let name = e.name.to_string();
        if let Some(old) = self.renaming.take() {
            self.bump(old.id);
        }
        self.renaming = Some(Rename { id, original: name.clone(), text: name.into(), error: None, job: None });
        self.bump(id);
        self.select_only(id, cx);
        self.sync_view(cx);
        cx.notify();
    }

    pub fn set_rename_text(&mut self, text: SharedString, cx: &mut Context<Self>) {
        if let Some(r) = self.renaming.as_mut() {
            r.text = text;
            if r.error.take().is_some() {
                let id = r.id;
                self.bump(id);
                self.sync_view(cx);
            }
        }
    }

    /// Enter, a click elsewhere: an unchanged name ends the edit with nothing done; a bad one
    /// keeps the field with the reason beside it.
    pub fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(r) = self.renaming.clone() else { return };
        if r.job.is_some() {
            return;
        }
        let name = r.text.to_string();
        if name == r.original {
            self.end_rename(cx);
            return;
        }
        let why = if name.trim().is_empty() {
            Some(tr!("A name can\u{2019}t be empty"))
        } else if name.contains('/') {
            Some(tr!("A name can\u{2019}t contain \u{201c}/\u{201d}"))
        } else if name == "." || name == ".." {
            Some(tr!("That name is reserved"))
        } else {
            None
        };
        if let Some(why) = why {
            self.set_rename_error(why.to_owned(), cx);
            return;
        }
        let (Some(path), Some(origin)) = (self.path_of(&r.id), self.origin(cx)) else { return };
        let job = ops::submit(cx, origin, trove_ops::Op::Rename { path, new_name: name });
        if let Some(r) = self.renaming.as_mut() {
            r.job = Some(job);
        }
        self.bump(r.id);
        self.sync_view(cx);
        cx.notify();
    }

    pub fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming.as_ref().is_some_and(|r| r.job.is_none()) {
            self.end_rename(cx);
        }
    }

    fn end_rename(&mut self, cx: &mut Context<Self>) {
        if let Some(r) = self.renaming.take() {
            self.bump(r.id);
            self.sync_view(cx);
            self.focus_next = Some(self.focus_target());
            cx.notify();
        }
    }

    fn set_rename_error(&mut self, why: String, cx: &mut Context<Self>) {
        let Some(r) = self.renaming.as_mut() else { return };
        r.error = Some(why);
        r.job = None;
        let id = r.id;
        self.bump(id);
        self.sync_view(cx);
        self.focus_next = Some(self.pane_id(RENAME_FIELD));
        cx.notify();
    }

    /// The rename job ended; the listing's change selects the new name.
    pub fn rename_ended(&mut self, job: trove_ops::JobId, cx: &mut Context<Self>) {
        if self.renaming.as_ref().is_some_and(|r| r.job == Some(job)) {
            self.end_rename(cx);
        }
    }

    pub fn rename_failed(&mut self, job: trove_ops::JobId, error: String, cx: &mut Context<Self>) {
        if self.renaming.as_ref().is_some_and(|r| r.job == Some(job)) {
            // "name: reason" from the job; the field already names the item.
            let why = error.split_once(": ").map_or(error.clone(), |(_, w)| w.to_owned());
            self.set_rename_error(why, cx);
        }
    }

    // Selecting what a job made.

    /// Selects `paths` (all in this tab's folder) once the listing shows them, and starts a
    /// rename on a lone new item when `rename` is set.
    pub fn select_created(&mut self, paths: Vec<PathBuf>, rename: bool, cx: &mut Context<Self>) {
        let ids: Vec<EntryId> = paths.iter().filter_map(|p| p.file_name()).map(EntryId::of).collect();
        if ids.is_empty() {
            return;
        }
        self.pending = Some(Pending { ids, rename, until: cx.now() + PENDING_FOR });
        self.apply_pending(cx);
    }

    /// Selects the named entries that are shown, for tests and tooling.
    pub fn select_names(&mut self, names: &[&str], cx: &mut Context<Self>) {
        let shown: HashSet<EntryId> = self.visible.iter().copied().collect();
        let ids: Vec<EntryId> = names.iter().map(EntryId::of).filter(|id| shown.contains(id)).collect();
        let Some(&first) = ids.first() else { return };
        self.restore = None;
        self.cursor = Some(first);
        self.list_state_mut().set_selected(ids, cx);
        cx.notify();
    }

    fn apply_pending(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &self.pending else { return };
        if cx.now() > p.until {
            self.pending = None;
            return;
        }
        let narrow = Filter::new(self.extras.arrange.filter_text().trim());
        let hides =
            |id: &EntryId| self.index.contains_key(id) && self.entry(id).is_some_and(|e| !narrow.matches(&e.name));
        if p.rename && p.ids.iter().any(hides) {
            self.close_filter(cx);
            return;
        }
        let shown: HashSet<EntryId> = self.visible.iter().copied().collect();
        let landed: Vec<EntryId> = p.ids.iter().copied().filter(|id| shown.contains(id)).collect();
        if landed.is_empty() {
            return;
        }
        let all = landed.len() == p.ids.len();
        let rename = p.rename && all && landed.len() == 1;
        let first = landed[0];
        self.cursor = Some(first);
        let state = self.list_state_mut();
        state.set_selected(landed, cx);
        state.scroll_to(first, Align::Nearest, px(0.), cx);
        if all {
            self.pending = None;
        }
        if rename {
            self.begin_rename(first, cx);
            self.focus_next = Some(self.pane_id(RENAME_FIELD));
        }
        cx.notify();
    }

    /// Reads the `.trashinfo` of entries that have none yet.
    fn ask_trash_info(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.location.dir().map(Path::to_path_buf) else { return };
        let wanted: Vec<(EntryId, OsString)> = self
            .entries
            .iter()
            .filter(|e| !self.trash_asked.contains(&e.id))
            .map(|e| (e.id, e.raw_name().to_os_string()))
            .collect();
        if wanted.is_empty() {
            return;
        }
        self.trash_asked.extend(wanted.iter().map(|(id, _)| *id));
        let generation = self.generation;
        let names: Vec<OsString> = wanted.into_iter().map(|(_, n)| n).collect();
        ops::background(
            cx.weak_entity(),
            move || trash::read_infos(&dir, &names),
            move |t: &mut Tab, infos, cx| {
                if t.generation != generation {
                    return;
                }
                for (name, info) in infos {
                    let id = EntryId::of(&name);
                    t.trash_info.insert(id, info);
                    t.bump(id);
                }
                t.sync_view(cx);
                cx.notify();
            },
        );
    }
}

/// How long after a single click opened something its double click's second press is ignored,
/// so a double click from habit does not open what lands under the pointer next.
const SECOND_PRESS: f64 = 0.5;

impl Tab {
    /// A plain click on a row, tile or the columns' own column: opens it under the single
    /// click setting. While picking, a click only selects, as a file chooser's does.
    fn tapped(&mut self, id: EntryId, e: &TapEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The columns view lists a folder as soon as it is selected; only files open there.
        if self.view == View::Columns && !self.extras.results.shown() && self.is_folder(&id) {
            return;
        }
        if self.single_click(e, window, cx) {
            self.open(id, window, cx);
        }
    }

    /// Whether `e` opens what it landed on under the single click setting; notes when it did.
    pub(crate) fn single_click(&mut self, e: &TapEvent, window: &Window, cx: &App) -> bool {
        if e.count != 1 || e.modifiers.any() || self.pick.is_some() || !crate::settings::get(cx).single_click {
            return false;
        }
        self.tapped_at = window.now();
        true
    }

    /// Whether an activation is the second press of a double click whose first press already
    /// opened something under the single click setting.
    pub(crate) fn second_press(&self, window: &Window) -> bool {
        window.now() - self.tapped_at < SECOND_PRESS
    }

    /// A double click on a row.
    pub(crate) fn activate(&mut self, id: EntryId, window: &mut Window, cx: &mut Context<Self>) {
        if !self.second_press(window) {
            self.open(id, window, cx);
        }
    }

    pub fn open(&mut self, id: EntryId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self.item(id) {
            self.open_item(&item, window, cx);
        }
    }

    pub fn open_item(&mut self, item: &Item, window: &mut Window, cx: &mut Context<Self>) {
        let path = &item.path;
        if item.is_folder {
            self.navigate(Location::Dir(path.clone()), window, cx);
            return;
        }
        if self.pick.is_some() {
            cx.dispatch_action(window.id(), &crate::picker::PickAccept);
            return;
        }
        if crate::archives::opens(path) {
            browse::enter(path);
            self.navigate(Location::Dir(path.clone()), window, cx);
            return;
        }
        cx.dispatch_action(window.id(), &crate::keys::PausePreviews);
        if browse::is_inside(path) {
            crate::archives::open(path, window.id(), cx);
        } else if let Err(e) = nd::system::open_path(path) {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let alert = Alert::new(tr!("Could not open \u{201c}{name}\u{201d}", name = name)).message(e.to_string());
            window.alert(cx, alert, |_, _| {});
        }
    }
}

// Hooks for the search results, the columns view and the thumbnails.
impl Tab {
    pub fn cursor(&self) -> Option<EntryId> {
        if self.extras.results.shown() { self.extras.results.cursor() } else { self.cursor }
    }

    pub fn showing_results(&self) -> bool {
        self.extras.results.shown()
    }

    /// Where the keys go: the list shown, which moves its own selection, or the listing's box
    /// while a slow, failed or empty folder shows none. An empty list draws its empty state in
    /// its own place, so a focus left on it would go with it.
    pub fn focus_target(&self) -> &'static str {
        if self.extras.results.shown() {
            return self.pane_id(crate::results::TABLE);
        }
        match (&self.load, self.view) {
            (Load::Slow | Load::Failed(_), _) => self.pane_id(VIEW_ID),
            (_, View::List | View::Grid) if self.list_state().is_empty() => self.pane_id(VIEW_ID),
            (_, View::List) => self.pane_id(TABLE_ID),
            (_, View::Grid) => self.pane_id(GRID_ID),
            (_, View::Columns) => self.pane_id(crate::columns::CURRENT),
        }
    }

    /// Puts back a selection the search text hid, once the rows it hid are back.
    pub(crate) fn select_once_listed(&mut self, keys: Vec<EntryId>, cursor: Option<EntryId>, cx: &mut Context<Self>) {
        if self.arranging.is_some() {
            self.restore = Some((keys, cursor));
        } else {
            self.restore_selection(keys, cursor, cx);
        }
    }

    fn restore_selection(&mut self, keys: Vec<EntryId>, cursor: Option<EntryId>, cx: &mut Context<Self>) {
        let shown: HashSet<EntryId> = self.visible.iter().copied().collect();
        let keys: Vec<EntryId> = keys.into_iter().filter(|k| shown.contains(k)).collect();
        self.cursor = cursor.filter(|c| keys.contains(c)).or_else(|| keys.first().copied());
        let at = self.cursor;
        let state = self.list_state_mut();
        state.set_selected(keys, cx);
        if let Some(id) = at {
            state.scroll_to(id, Align::Nearest, px(0.), cx);
        }
        cx.notify();
    }

    /// Shows `to` without a history step, as the columns view moves between its columns,
    /// selecting `select` once it lists.
    pub(crate) fn retarget(&mut self, to: Location, select: Option<EntryId>, cx: &mut Context<Self>) {
        if to == self.location {
            return;
        }
        let existing = match (self.location.dir(), to.dir(), self.listing.take()) {
            (Some(from), Some(dest), Some(listing)) => {
                let fresh = ListState::new(cx).estimated_row_height(px(self.row_size().height));
                let mut list = std::mem::replace(&mut self.extras.columns.current, fresh);
                list.invalidate_all(cx);
                let stale = self.visible.len() < self.total() || self.arranging.is_some();
                let mut old = crate::columns::Level {
                    dir: from.into(),
                    entries: Arc::unwrap_or_clone(std::mem::take(&mut self.entries)),
                    index: std::mem::take(&mut self.index),
                    list,
                    listing,
                    load: self.load.clone(),
                    on_path: self.cursor,
                };
                if stale {
                    old.unfilter(self.show_hidden, self.sort(), cx);
                }
                let held = std::mem::take(&mut self.held);
                if !held.is_empty() {
                    old.apply(held, self.show_hidden, self.sort(), cx);
                }
                self.extras.columns.exchange(dest, old)
            }
            _ => None,
        };
        self.extras.arrange.filter = None;
        self.location = to.clone();
        if self.location.dir().is_some() {
            self.arrive(&to, false, cx);
        }
        self.reveal = select;
        self.clear_listing(cx);
        self.start_listing(to, existing, cx);
    }

    /// Whether `path` is in the listing, and if so whether it is a folder.
    pub(crate) fn listed(&self, path: &Path) -> Option<bool> {
        let id = self.id_of_path(path)?;
        Some(self.listed_folder(&id))
    }

    pub(crate) fn id_of_path(&self, path: &Path) -> Option<EntryId> {
        let dir = self.location.dir()?;
        if path.parent()? != dir {
            return self.paths.iter().find(|(_, p)| p.as_path() == path).map(|(id, _)| *id);
        }
        let id = EntryId::of(path.file_name()?);
        self.index.contains_key(&id).then_some(id)
    }

    /// Reads the tags on screen again, after a job changed some.
    pub(crate) fn reread_marks(&mut self, cx: &mut Context<Self>) {
        let ids = self.extras.marks.shown();
        self.extras.marks.clear();
        let ids: Vec<EntryId> = ids.iter().filter_map(|p| self.id_of_path(p)).collect();
        self.bump_ids(&ids, cx);
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Redraws these rows alone, without handing the whole listing over again.
    pub(crate) fn bump_ids(&mut self, ids: &[EntryId], cx: &mut Context<Self>) {
        for id in ids {
            // The other views draw the row anew by its version once they are shown.
            self.bump(*id);
            self.list_state_mut().invalidate(id, cx);
        }
        cx.notify();
    }
}

/// Where a list takes drops: the folder each of its rows is, and the one beside the rows, which is
/// the whole list's.
#[derive(Default)]
pub(crate) struct Destinations {
    pub here: Option<PathBuf>,
    pub folders: HashMap<EntryId, PathBuf>,
}

impl Destinations {
    fn of(&self, on: Option<&EntryId>) -> Option<&PathBuf> {
        on.map_or(self.here.as_ref(), |id| self.folders.get(id))
    }
}

/// Rows that drag their files, in the app and out of it, and take files dropped on a folder or
/// beside the rows. A drag that rests on a folder opens it.
pub(crate) fn drags_files(
    list: List<EntryId>,
    ids: Rc<HashMap<EntryId, SharedString>>,
    dests: Destinations,
    on_spring: impl Fn(&EntryId, &mut Window, &mut App) + 'static,
) -> List<EntryId> {
    let dests = Rc::new(dests);
    let (rows, refused) = (dests.clone(), dests.clone());
    carry_files_out(list, ids.clone())
        .drag_rows(DRAG_FILES, move |id| ids.get(id).cloned())
        .accepts_drops([DRAG_FILES, DragItem::FILES])
        .drop_on(move |id| rows.folders.contains_key(id))
        .drops_into_list()
        .refuses_drops(move |item, on| refused.of(on).is_none_or(|dest| refuses(item, dest)))
        .on_drop_files(move |e, files, window, cx| {
            if let Some(dest) = dests.of(e.key.as_ref()) {
                DropOnto::send(files, e.modifiers, dest.clone(), window, cx);
            }
        })
        .on_spring_load(on_spring)
}

/// An element that stands for `dir`: files dropped on it go there.
pub(crate) fn takes_files(element: Div, dir: PathBuf) -> Div {
    let dest = dir.clone();
    element
        .accepts_drops([DRAG_FILES, DragItem::FILES])
        .outline_drops()
        .refuses_drops(move |item| refuses(item, &dir))
        .on_drop_files(move |e, files, window, cx| DropOnto::send(files, e.modifiers, dest.clone(), window, cx))
}

/// Rows dragged out of the window carry their files to the app they land on, where the platform
/// can start that drag. Items in the Trash stay in the app: another one would move the file and
/// leave its `.trashinfo` behind. So do entries of an archive, which no other app can read.
fn carry_files_out(list: List<EntryId>, ids: Rc<HashMap<EntryId, SharedString>>) -> List<EntryId> {
    if !nd::platform::has(nd::platform::Feature::DragFilesOut) {
        return list;
    }
    list.drag_out_files(move |id| {
        let path = ids.get(id).filter(|p| !p.is_empty()).map(|p| PathBuf::from(p.to_string()))?;
        let here = trove_fs::is_trashed(&path, &crate::env::get().trash) || browse::is_inside(&path);
        (!here).then_some(path)
    })
}
