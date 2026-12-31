//! Finder's columns: one list per folder from the starting place down to the tab's folder,
//! then the folder under the cursor, or the preview of the file under it. The tab's folder is
//! the tab's own listing; the folders above it are listed once and kept while the tab moves
//! among them, the one under the cursor is listed as the cursor reaches it. A move between
//! columns changes the tab's folder without adding to its history. The columns scroll sideways
//! from the start folder on, the keyboard's column and what follows it kept in view.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use nd::core::{NodeId, WindowId};
use nd::prelude::*;
use nd::theme::Ground;
use trove_fs::{Change, Entry, EntryId, EntryKind, IdMap, ListEvent, ListOptions, Listing, SortOrder};

use crate::actions::COLUMNS;
use crate::icons;
use crate::location::Location;
use crate::preview::{Item, Preview};
use crate::pump::pump;
use crate::tab::{Load, Tab};
use crate::zoom::{RowSize, Zoom};

const COLUMN_W: f32 = 220.;
const PREVIEW_MIN: f32 = 280.;
/// What the preview column still shows something in, beside the active column.
const PREVIEW_LEAST: f32 = crate::preview::PANE_MIN;
/// The preview column's content, centred in whatever room is left: a wide window does not
/// stretch its information rows apart.
const PREVIEW_MAX: f32 = 420.;
/// The least the search results keep beside the preview.
const RESULTS_MIN: f32 = 360.;
/// The tab's own column.
pub const CURRENT: &str = "files-columns";
/// The folder under the cursor.
const NEXT: &str = "column-next";
const PREVIEW_ID: &str = "column-preview";

pub struct Columns {
    /// The tab's own folder, the column the keyboard is in.
    pub current: ListState<EntryId>,
    levels: Vec<Level>,
    child: Option<Level>,
    /// The window's preview button is on: the preview takes the row's last column.
    show_preview: bool,
    /// The width the window has for the row.
    room: f32,
    preview: Option<Entity<Preview>>,
    /// The tab's folder, the folder under the cursor and the file previewed, as last drawn. A
    /// change scrolls the end of the row into view, except a preview that only went away.
    shown: Option<(PathBuf, Option<PathBuf>, Option<PathBuf>)>,
    /// The row as last laid out: its node, another one each time the view mounts, and its width.
    row: Option<(NodeId, f32)>,
}

pub(crate) struct Level {
    pub dir: Arc<Path>,
    pub entries: Vec<Entry>,
    pub index: IdMap<usize>,
    pub list: ListState<EntryId>,
    pub listing: Listing,
    pub load: Load,
    /// The entry on the way down to the tab's folder, or under the cursor.
    pub on_path: Option<EntryId>,
}

impl Columns {
    pub fn new<T: 'static>(cx: &mut Context<T>) -> Self {
        Self {
            current: ListState::new(cx).estimated_row_height(px(Zoom::default().file_row().height)),
            levels: Vec::new(),
            child: None,
            show_preview: false,
            room: 0.,
            preview: None,
            shown: None,
            row: None,
        }
    }

    /// The folders shown before the tab's own, outermost first, for tests.
    pub fn ancestors(&self) -> Vec<PathBuf> {
        self.levels.iter().map(|l| l.dir.to_path_buf()).collect()
    }

    /// The folder listed after the tab's own, for tests.
    pub fn child(&self) -> Option<PathBuf> {
        self.child.as_ref().map(|l| l.dir.to_path_buf())
    }

    /// Whether the row ends in the preview of the file under the cursor, and the width it has
    /// for its columns. True when either changed.
    pub fn set_show_preview(&mut self, on: bool, room: f32) -> bool {
        let was = (self.show_preview, self.room);
        (self.show_preview, self.room) = (on, room);
        was != (on, room)
    }

    /// The preview in the last column, once a file has shown there.
    pub(crate) fn preview(&self) -> Option<&Entity<Preview>> {
        self.preview.as_ref()
    }

    /// The names a column shows, for tests: the column of `dir`.
    pub fn names_in(&self, dir: &Path) -> Vec<String> {
        self.level(dir).map(|l| l.entries.iter().map(|e| e.name.to_string()).collect()).unwrap_or_default()
    }

    /// Whether `dir` has a column beside the active one.
    pub(crate) fn has(&self, dir: &Path) -> bool {
        self.level(dir).is_some()
    }

    /// The folders whose names have all been listed.
    pub(crate) fn listed(&self) -> Vec<PathBuf> {
        let levels = self.levels.iter().chain(self.child.as_ref());
        levels.filter(|l| l.load.is_listed()).map(|l| l.dir.to_path_buf()).collect()
    }

    fn level(&self, dir: &Path) -> Option<&Level> {
        self.levels.iter().chain(self.child.as_ref()).find(|l| &*l.dir == dir)
    }

    /// The path of `id` in the column of `dir`, and whether it is a folder.
    fn path_in(&self, dir: &Path, id: EntryId) -> Option<(PathBuf, bool)> {
        let level = self.level(dir)?;
        let e = level.entries.get(*level.index.get(&id)?)?;
        let is_dir = e.is_dir() || matches!(e.kind, EntryKind::Symlink { .. }) && e.meta.is_none();
        Some((e.path_in(dir), is_dir))
    }

    /// The row was laid out as `node`, `width` wide, with the last column's end at `end` of it.
    /// True to scroll that end back into view: a new width leaves it there if it was there, and
    /// leaves a row scrolled back to an earlier column where it is.
    fn resized(&mut self, node: Option<NodeId>, width: f32, end: Option<f32>) -> bool {
        let was = std::mem::replace(&mut self.row, node.map(|n| (n, width)));
        !was.is_some_and(|(n, was)| Some(n) == node && end.is_some_and(|end| end > was + 1.))
    }

    fn level_mut(&mut self, dir: &Path) -> Option<&mut Level> {
        self.levels.iter_mut().chain(self.child.as_mut()).find(|l| &*l.dir == dir)
    }

    /// Redraws every row of every column: the rows changed size.
    pub fn invalidate_all(&mut self, cx: &mut App) {
        self.current.invalidate_all(cx);
        for level in self.levels.iter_mut().chain(self.child.as_mut()) {
            level.list.invalidate_all(cx);
        }
    }

    /// Move the entire list with its directory. The old active column can become an
    /// ancestor or the child. `sync` prunes it if the new path goes elsewhere.
    pub(crate) fn exchange(&mut self, to: &Path, old: Level) -> Option<Level> {
        let next = if self.child.as_ref().is_some_and(|c| &*c.dir == to) {
            self.child.take()
        } else {
            self.levels.iter().position(|l| &*l.dir == to).map(|p| self.levels.remove(p))
        };
        self.levels.push(old);
        next
    }

    /// The folder of the column that `rx` lists.
    pub(crate) fn dir_of(&self, rx: &flume::Receiver<ListEvent>) -> Option<Arc<Path>> {
        let mut levels = self.levels.iter().chain(&self.child);
        levels.find(|l| l.listing.events.same_channel(rx)).map(|l| l.dir.clone())
    }

    pub(crate) fn receive(
        &mut self,
        rx: &flume::Receiver<ListEvent>,
        batch: Vec<ListEvent>,
        show_hidden: bool,
        sort: SortOrder,
        cx: &mut App,
    ) -> bool {
        let Some(level) = self.levels.iter_mut().chain(self.child.as_mut()).find(|l| l.listing.events.same_channel(rx))
        else {
            return false;
        };
        level.apply(batch, show_hidden, sort, cx);
        true
    }

    /// Redraws the rows of the columns above and below the tab's own whose thumbnail arrived;
    /// the tab's own column is the tab's listing, which redraws its own.
    pub fn redraw_paths(&mut self, paths: &[PathBuf], cx: &mut App) {
        for path in paths {
            let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { continue };
            let id = id_of(name);
            if let Some(level) = self.level_mut(dir).filter(|l| l.index.contains_key(&id)) {
                level.list.invalidate(&id, cx);
            }
        }
    }

    /// Waits up to `timeout` for every column's listing: the host's pump, for tests.
    pub fn drain(&mut self, show_hidden: bool, sort: SortOrder, timeout: Duration, cx: &mut App) {
        for level in self.levels.iter_mut().chain(self.child.as_mut()) {
            // nd-allow(clock-in-ui): a test drain's deadline, run with no executor
            let deadline = std::time::Instant::now() + timeout;
            let rx = level.listing.events.clone();
            while !matches!(level.load, Load::Complete | Load::Failed(_)) {
                // nd-allow(clock-in-ui): as above
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let Ok(first) = rx.recv_timeout(left) else { break };
                let mut batch = vec![first];
                batch.extend(rx.try_iter());
                level.apply(batch, show_hidden, sort, cx);
            }
            // Live changes after the listing finished, as `Tab::drain` takes them.
            let changes: Vec<ListEvent> = rx.try_iter().collect();
            if !changes.is_empty() {
                level.apply(changes, show_hidden, sort, cx);
            }
        }
        if let Some(preview) = self.preview.clone() {
            preview.update(cx, |p, cx| p.drain(timeout, cx));
        }
    }

    /// Orders every column as the tab's own: a folder keeps its place from one column to the
    /// next as the tab moves through it.
    pub fn set_sort(&mut self, show_hidden: bool, sort: SortOrder, cx: &mut App) {
        for level in self.levels.iter_mut().chain(self.child.as_mut()) {
            level.order(show_hidden, sort, cx);
        }
    }
}

impl Level {
    fn new(dir: &Path, show_hidden: bool, me: WeakEntity<Tab>, cx: &mut Context<Tab>) -> Self {
        let dir: Arc<Path> = Arc::from(dir);
        let listing = watch(dir.to_path_buf(), show_hidden, me);
        Self {
            dir,
            entries: Vec::new(),
            index: IdMap::default(),
            list: ListState::new(cx).estimated_row_height(px(Zoom::default().file_row().height)),
            listing,
            on_path: None,
            load: Load::Loading,
        }
    }

    pub(crate) fn apply(&mut self, batch: Vec<ListEvent>, show_hidden: bool, sort: SortOrder, cx: &mut App) {
        for event in batch {
            match event {
                ListEvent::Entries(chunk) => {
                    for e in chunk {
                        if !self.index.contains_key(&e.id) {
                            self.index.insert(e.id, self.entries.len());
                            self.entries.push(e);
                        }
                    }
                    if self.load == Load::Slow {
                        self.load = Load::Loading;
                    }
                }
                ListEvent::Meta(metas) => {
                    for (id, meta) in metas {
                        if let Some(&i) = self.index.get(&id) {
                            self.entries[i].set_meta(meta);
                        }
                    }
                }
                ListEvent::Changed(changes) => {
                    crate::sysicons::changed(&self.dir, &changes, cx);
                    for change in changes {
                        match change {
                            Change::Added(e) => {
                                if !self.index.contains_key(&e.id) {
                                    self.index.insert(e.id, self.entries.len());
                                    self.entries.push(e);
                                }
                            }
                            Change::Removed(id) => self.entries.retain(|e| e.id != id),
                            Change::Updated(id, meta) => {
                                if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
                                    e.set_meta(meta);
                                }
                            }
                            Change::Renamed { from, to } => {
                                self.entries.retain(|e| e.id != from);
                                self.entries.push(to);
                            }
                        }
                    }
                }
                ListEvent::Complete => self.load = Load::Complete,
                ListEvent::Listed { .. } => self.load = Load::Listed,
                ListEvent::Error(e) => self.load = Load::Failed(e),
                ListEvent::Slow if self.entries.is_empty() => self.load = Load::Slow,
                ListEvent::Slow => {}
            }
        }
        self.order(show_hidden, sort, cx);
    }

    fn order(&mut self, show_hidden: bool, sort: SortOrder, cx: &mut App) {
        trove_fs::sort_entries(&mut self.entries, sort);
        self.index = self.entries.iter().enumerate().map(|(i, e)| (e.id, i)).collect();
        let keys: Vec<EntryId> = self.entries.iter().filter(|e| show_hidden || !e.hidden).map(|e| e.id).collect();
        self.list.set_items(keys, cx);
        self.reveal_path(cx);
    }

    /// Shows the entries a search or the picker's file type hid while this was the tab's own
    /// folder, keeping the one on the path in view.
    pub(crate) fn unfilter(&mut self, show_hidden: bool, sort: SortOrder, cx: &mut App) {
        self.order(show_hidden, sort, cx);
        if let Some(id) = self.on_path {
            self.list.scroll_to(id, Align::Nearest, px(0.), cx);
        }
    }

    fn reveal_path(&mut self, cx: &mut App) {
        if let Some(id) = self.on_path
            && self.list.selected().first() != Some(&id)
        {
            self.list.scroll_to(id, Align::Nearest, px(0.), cx);
        }
    }

    fn set_on_path(&mut self, id: Option<EntryId>, cx: &mut App) {
        if self.on_path != id {
            self.on_path = id;
            self.reveal_path(cx);
        }
    }
}

/// One pump per directory, even when a click changes which column owns the keyboard.
/// Match the channel rather than the path, since a reload replaces the watcher in place.
pub(crate) fn watch(dir: PathBuf, show_hidden: bool, me: WeakEntity<Tab>) -> Listing {
    let listing = trove_fs::list_with(dir, ListOptions { show_hidden }, trove_ops::browse::list);
    let rx = listing.events.clone();
    pump(rx.clone(), me, move |tab, batch, cx| tab.receive_listing(&rx, batch, cx));
    listing
}

fn id_of(name: &std::ffi::OsStr) -> EntryId {
    EntryId::of(name)
}

/// The first column is the place that owns the path, as in the path bar.
fn origin(dir: &Path) -> PathBuf {
    let env = crate::env::get();
    let home = &env.home;
    if let Some(files) = trove_fs::trash_root(dir, &env.trash) {
        files
    } else if let Some(v) = crate::location::volume_above(dir, home, &crate::env::volumes()) {
        v.mount_point.clone()
    } else if dir.starts_with(home) {
        home.to_path_buf()
    } else {
        PathBuf::from("/")
    }
}

/// Lines the columns up with the tab's folder and cursor: reuses the columns above it, lists
/// the ones it has not listed, and the folder under the cursor.
fn sync(tab: &mut Tab, cx: &mut Context<Tab>) {
    let Location::Dir(dir) = tab.location().clone() else {
        tab.extras.columns.levels.clear();
        tab.extras.columns.child = None;
        return;
    };
    let start = origin(&dir);
    let mut chain: Vec<PathBuf> =
        dir.ancestors().skip(1).take_while(|a| a.starts_with(&start)).map(Path::to_path_buf).collect();
    chain.reverse();
    let show_hidden = tab.show_hidden();
    let me = cx.weak_entity();
    let mut old = std::mem::take(&mut tab.extras.columns.levels);
    let mut levels = Vec::with_capacity(chain.len());
    for (i, at) in chain.iter().enumerate() {
        let next = chain.get(i + 1).map_or(dir.as_path(), PathBuf::as_path);
        let mut level = match old.iter().position(|l| &*l.dir == at.as_path()) {
            Some(p) => old.swap_remove(p),
            None => match tab.extras.columns.child.take() {
                Some(c) if &*c.dir == at.as_path() => c,
                other => {
                    tab.extras.columns.child = other;
                    Level::new(at, show_hidden, me.clone(), cx)
                }
            },
        };
        level.set_on_path(next.file_name().map(id_of), cx);
        levels.push(level);
    }
    tab.extras.columns.levels = levels;

    let under = tab.cursor().filter(|_| tab.selected().len() == 1).filter(|id| tab.is_folder(id));
    let child_dir = under.and_then(|id| tab.path_of(&id));
    match child_dir {
        Some(path) => {
            if tab.extras.columns.child.as_ref().is_none_or(|c| *c.dir != *path) {
                let reuse = old.iter().position(|l| *l.dir == *path).map(|p| old.swap_remove(p));
                let mut level = reuse.unwrap_or_else(|| Level::new(&path, show_hidden, me.clone(), cx));
                level.set_on_path(None, cx);
                tab.extras.columns.child = Some(level);
            }
        }
        None => tab.extras.columns.child = None,
    }
    tab.follow_git(cx);
}

/// Left and Right: out to the folder above, with this one selected, or into the folder under
/// the cursor.
pub fn step(tab: &mut Tab, by: isize, cx: &mut Context<Tab>) {
    if tab.extras.results.shown() {
        return;
    }
    let Location::Dir(dir) = tab.location().clone() else { return };
    if by < 0 {
        let Some(parent) = dir.parent().filter(|p| p.starts_with(origin(&dir))) else { return };
        let select = dir.file_name().map(id_of);
        tab.retarget(Location::Dir(parent.to_path_buf()), select, cx);
    } else if let Some(id) = tab.cursor().filter(|id| tab.is_folder(id))
        && let Some(path) = tab.path_of(&id)
    {
        tab.retarget(Location::Dir(path), None, cx);
    }
}

/// A row of any column: picture, name, and a chevron for folders.
fn row(
    e: &Entry,
    thumb: Option<crate::sysicons::Picture>,
    emblems: crate::emblems::Emblems,
    size: RowSize,
    theme: &Theme,
) -> Div {
    let symlinked = matches!(e.kind, EntryKind::Symlink { .. }) && e.is_dir();
    let glyph = if symlinked { icons::symlinked_folder() } else { icons::for_kind(e.file_kind) };
    crate::theme::inset_row(theme)
        .h(px(size.height))
        .gap(theme.spacing.sm)
        .min_w_0()
        .child(crate::thumbs::row_art(thumb, glyph, icons::tint(e.file_kind, theme), size))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(text(e.name.to_string()).truncate().when(e.hidden, |t| t.text_color(theme.text.secondary))),
        )
        .children(emblems.line(&e.name, theme))
        .when(e.is_dir(), |r| r.child(icon(Icon::ChevronRight, 12.).text_color(theme.text.tertiary)))
}

impl Tab {
    fn column_row(
        &mut self,
        (dir, id): (Arc<Path>, EntryId),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let size = self.row_size();
        let columns = &self.extras.columns;
        let Some(e) = columns.level(&dir).and_then(|l| l.index.get(&id).and_then(|i| l.entries.get(*i))).cloned()
        else {
            return div().into_any_element();
        };
        let path = e.path_in(&dir);
        let thumb = crate::thumbs::for_entry(Some(path.clone()), &e, size.art, window, cx);
        let emblems = crate::emblems::of(self, Some(path.clone()), &e, cx);
        let r = row(&e, thumb, emblems, size, &crate::theme::on_view(cx));
        if e.is_dir() {
            return r.into_any_element();
        }
        let me = cx.weak_entity();
        r.on_tap(move |tap: &TapEvent, window, cx| {
            let opens = me.update(cx, |t, cx| t.single_click(tap, window, cx)).unwrap_or(false);
            if opens {
                crate::keys::open_file(&path, window.id(), cx);
            }
        })
        .into_any_element()
    }

    fn current_row(&mut self, id: EntryId, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(r) = self.renaming().filter(|r| r.id == id).cloned() {
            return self.rename_field(&r, false, window, cx);
        }
        let size = self.row_size();
        let path = self.path_of(&id);
        let emblems = self.emblems(&id, cx);
        let Some(e) = self.entry(&id) else { return div().into_any_element() };
        let thumb = crate::thumbs::for_entry(path, e, size.art, window, cx);
        let r = row(e, thumb, emblems, size, &crate::theme::on_view(cx))
            .id(crate::tab::row_id(&e.name))
            .when(self.is_cut(&id), |d| d.opacity(0.5));
        self.file_events(r, id, cx).into_any_element()
    }
}

/// The preview showing `item`, or `None` with nothing to show and what it held let go.
fn preview_of(tab: &mut Tab, item: Option<Item>, cx: &mut Context<Tab>) -> Option<Entity<Preview>> {
    let columns = &mut tab.extras.columns;
    if item.is_some() && columns.preview.is_none() {
        columns.preview = Some(cx.new(|cx| Preview::new(Ground::View, cx)));
    }
    let preview = columns.preview.clone()?;
    let some = item.is_some();
    preview.update(cx, |p, cx| p.show(item, cx));
    some.then_some(preview)
}

/// Whether a row `room` wide has any for the preview beside the active column, which stays in
/// view whole, or beside the search results in the columns' place.
pub fn preview_fits(room: f32, results: bool) -> bool {
    room >= if results { RESULTS_MIN + PREVIEW_MIN } else { COLUMN_W + PREVIEW_LEAST }
}

fn preview_column(preview: &Entity<Preview>) -> Div {
    let resized = preview.downgrade();
    div().id(PREVIEW_ID).flex_shrink_0().h_full().flex().justify_center().child(
        div()
            .id("column-preview-body")
            .w_full()
            .max_w(px(PREVIEW_MAX))
            .h_full()
            .on_resize(move |r, _, cx| {
                let _ = resized.update(cx, |p, cx| p.set_width(r.width, cx));
            })
            .child(preview.clone()),
    )
}

/// The search results in place of the columns, which keep the preview as the last column where
/// it leaves the results room.
pub fn render_results(tab: &mut Tab, width: f32, cx: &mut Context<Tab>) -> AnyElement {
    let room = tab.extras.columns.show_preview && preview_fits(tab.extras.columns.room, true);
    let item = if room { crate::preview::selection(tab) } else { Vec::new() };
    let preview = preview_of(tab, <[Item; 1]>::try_from(item).ok().map(|[item]| item), cx);
    let width = if preview.is_some() { width - PREVIEW_MIN } else { width };
    let results = crate::results::render(tab, width, cx);
    let Some(preview) = preview else { return results };
    let line = crate::theme::on_view(cx).separator;
    h_flex()
        .size_full()
        .child(div().flex_1().min_w_0().h_full().border_r_1().border_color(line).child(results))
        .child(preview_column(&preview).w(px(PREVIEW_MIN)))
        .into_any_element()
}

fn show_end(window: Option<WindowId>, ends: &[String], cx: &mut App) {
    for id in ends {
        if let Some(window) = window {
            cx.scroll_into_view(window, id);
        }
    }
}

/// The columns view: every column from the start folder on in a row that scrolls sideways,
/// then, with the preview on, that of the file under the cursor.
pub fn render(tab: &mut Tab, cx: &mut Context<Tab>) -> AnyElement {
    sync(tab, cx);
    let me = cx.weak_entity();

    let file_path = tab
        .cursor()
        .filter(|_| tab.extras.columns.show_preview && preview_fits(tab.extras.columns.room, false))
        .filter(|_| tab.selected().len() == 1)
        .filter(|id| !tab.is_folder(id))
        .and_then(|id| tab.path_of(&id));
    let preview = preview_of(tab, file_path.clone().map(|p| Item::of(p, false, None)), cx);

    let shown = (
        tab.location().dir().map(Path::to_path_buf).unwrap_or_default(),
        tab.extras.columns.child.as_ref().map(|c| c.dir.to_path_buf()),
        file_path,
    );
    let was = tab.extras.columns.shown.replace(shown.clone());
    let preview_left = shown.2.is_none() && was.as_ref().is_some_and(|w| (&w.0, &w.1) == (&shown.0, &shown.1));
    let depth = tab.extras.columns.levels.len();
    let row_id = tab.pane_id("columns");
    let prefix = tab.pane_id("column-box");
    let current_id = tab.pane_id(CURRENT);
    let end = if preview.is_some() {
        PREVIEW_ID.to_owned()
    } else {
        format!("{prefix}-{}", depth + usize::from(tab.extras.columns.child.is_some()))
    };
    let narrow = tab.extras.columns.child.is_some() && tab.extras.columns.room < 2. * COLUMN_W;
    let active = format!("{prefix}-{depth}");
    // A row too narrow for the active column and the one after it goes back to the start of the
    // active one.
    let ends: Vec<String> = [end.clone()].into_iter().chain(narrow.then_some(active)).collect();
    if was.as_ref() != Some(&shown) && !preview_left {
        show_end(tab.window_id(), &ends, cx);
    }
    let resized_row = me.clone();
    let separator = crate::theme::on_view(cx).separator;
    let column = |index: usize, dir: Option<&Path>, content: AnyElement| {
        let column = div()
            .id(format!("{prefix}-{index}"))
            .flex_shrink_0()
            .w(px(COLUMN_W))
            .h_full()
            .border_r_1()
            .border_color(separator)
            .child(content);
        match dir {
            Some(dir) => crate::tab::takes_files(column, dir.to_path_buf()),
            None => column,
        }
    };
    let beside = |index: usize, level: &Level, content: AnyElement| {
        let menu = crate::tab::folder_menu(me.clone(), Some(level.dir.clone()));
        column(index, Some(&level.dir), content).context_menu(menu).into_any_element()
    };
    let level_list = |level: &Level, id: &str, me: WeakEntity<Tab>, cx: &Context<Tab>| {
        let dir = level.dir.clone();
        let render = cx.processor(Tab::column_row);
        let (sel, act, spring) = (me.clone(), me.clone(), me);
        let (at, sprung) = (dir.clone(), dir.clone());
        let dir_of_act = dir.clone();
        let rows = level.list.rendered().into_iter().chain(level.on_path);
        let paths: HashMap<EntryId, (PathBuf, bool)> =
            rows.filter_map(|id| Some((id, tab.extras.columns.path_in(&dir, id)?))).collect();
        let ids = paths.iter().filter_map(|(id, (path, _))| Some((*id, path.to_str()?.to_owned().into()))).collect();
        let folders = paths.iter().filter(|(_, (_, is_dir))| *is_dir).map(|(id, (path, _))| (*id, path.clone()));
        let dests = crate::tab::Destinations { here: Some(dir.to_path_buf()), folders: folders.collect() };
        let list = list(id.to_owned(), &level.list, move |key, w, cx| render((dir.clone(), key), w, cx))
            .inset()
            .estimated_row_height(px(tab.row_size().height))
            .selected_opt(level.on_path)
            .on_select(move |e: &SelectEvent<EntryId>, window, cx| {
                Tab::engage(&sel, window, cx);
                let to = at.to_path_buf();
                let key = e.key;
                let _ = sel.update(cx, |t, cx| t.retarget(Location::Dir(to), Some(key), cx));
                window.focus(current_id);
            })
            .on_activate(move |e: &ActivateEvent<EntryId>, window, cx| {
                Tab::engage(&act, window, cx);
                let key = e.key;
                let _ = act.update(cx, |t, cx| {
                    if t.second_press(window) {
                        return;
                    }
                    let Some((path, is_dir)) = t.extras.columns.path_in(&dir_of_act, key) else { return };
                    if is_dir {
                        t.navigate(Location::Dir(path), window, cx);
                    } else {
                        crate::keys::open_file(&path, window.id(), cx);
                    }
                });
            });
        crate::tab::drags_files(list, Rc::new(ids), dests, move |id, _, cx| {
            let _ = spring.update(cx, |t, cx| t.retarget(Location::Dir(sprung.to_path_buf()), Some(*id), cx));
        })
        .into_any_element()
    };

    let mut row_items: Vec<AnyElement> = Vec::new();
    for (i, level) in tab.extras.columns.levels.iter().enumerate() {
        let id = format!("column-{i}");
        row_items.push(beside(i, level, level_list(level, &id, me.clone(), cx)));
    }
    let current = list(current_id, &tab.extras.columns.current, cx.processor(Tab::current_row))
        .inset()
        .estimated_row_height(px(tab.row_size().height));
    let current = tab.file_list(current, &tab.extras.columns.current, cx).into_any_element();
    row_items.push(column(depth, tab.location().dir(), current).into_any_element());
    if let Some(child) = &tab.extras.columns.child {
        row_items.push(beside(depth + 1, child, level_list(child, NEXT, me.clone(), cx)));
    }
    // A gesture begun on a longer path can keep moving a scroll view after its content
    // shrinks. Only give the row a horizontal scroller while a column needs it.
    let room = tab.extras.columns.room;
    let mut needed = row_items.len() as f32 * COLUMN_W;
    if let Some(preview) = preview {
        let least = PREVIEW_MIN.min(room - COLUMN_W);
        needed += least;
        row_items.push(preview_column(&preview).flex_1().min_w(px(least)).into_any_element());
    }
    h_flex()
        .id(row_id)
        .on_resize(move |r, window, cx| {
            let node = |id: &str| cx.node_with_id(window.id(), id).map(|(node, _)| node);
            let bounds = |node: Option<NodeId>| cx.backend().probe(node?).bounds;
            let row = node(row_id);
            let end =
                bounds(node(&end)).zip(bounds(row)).map(|(end, row)| end.origin.x + end.size.width - row.origin.x);
            if resized_row.update(cx, |t, _| t.extras.columns.resized(row, r.width, end)) == Some(true) {
                show_end(Some(window.id()), &ends, cx);
            }
        })
        .when(tab.renaming().is_none(), |d| d.key_context(COLUMNS))
        .size_full()
        .min_w_0()
        .overflow_hidden()
        // nd-allow(scroll-list): one column per folder from the start folder down, a handful
        .when(needed > room, |row| row.overflow_x_scroll())
        .children(row_items)
        .into_any_element()
}

impl Tab {
    /// Waits for every column's listing, for tests.
    pub fn drain_columns(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        let show_hidden = self.show_hidden();
        let sort = self.sort();
        self.extras.columns.drain(show_hidden, sort, timeout, cx);
        self.follow_git(cx);
        cx.notify();
    }

    pub fn column_view(&self) -> &Columns {
        &self.extras.columns
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use nd::test::{Size, TestApp, by_test_id};

    #[test]
    fn a_stalled_folder_still_says_it_waits_once_entered() {
        let dir = tempfile::tempdir().unwrap();
        let home = crate::demo_root_in(dir.path());
        std::fs::create_dir_all(home.join("Mounts/Stalled")).unwrap();
        let start = home.join("Mounts");
        let mut cx = TestApp::new();
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            crate::init(cx);
            cx.new(|cx| crate::Root::new(crate::Start::Path(start), window, cx))
        });
        let tab = window.root().read(&cx).active_tab().clone();
        window.root().update(&mut cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        tab.update(&mut cx, |t, cx| {
            t.set_view(crate::View::Columns, cx);
            t.select_names(&["Stalled"], cx);
        });
        cx.run_until_idle();
        tab.update(&mut cx, |t, cx| {
            let rx = t.extras.columns.child.as_ref().expect("a column for it").listing.events.clone();
            assert!(t.receive_listing(&rx, vec![ListEvent::Slow], cx));
            step(t, 1, cx);
        });
        cx.run_until_idle();
        let waiting = by_test_id(&mut cx, window.id(), "waiting").expect("the waiting line");
        assert!(waiting.name.starts_with("Waiting for ") && waiting.name.len() > "Waiting for \u{2026}".len());
    }
}
