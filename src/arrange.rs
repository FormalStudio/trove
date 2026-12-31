//! Finding and arranging what a tab lists: the filter bar, the grouping and the chosen columns.

use std::cmp::Ordering;
use std::rc::Rc;
use std::time::SystemTime;
use trove_i18n::{tr, tr_mark};

use nd::prelude::*;
use serde::{Deserialize, Serialize};
use trove_fs::{Entry, EntryId, IdMap, IdSet, SortKey, SortOrder};
use trove_preview::{Facts, Want};

use crate::actions::{FILES, WINDOW};
use crate::details::Details;
use crate::folder_views::{self, FolderView};
use crate::format::{self, Today};
use crate::location::Location;
use crate::root::Root;
use crate::session::TabState;
use crate::settings::TroveSettings;
use crate::tab::{Tab, View};

pub const FILTER_FIELD: &str = "filter";
pub(crate) const FILTER_BAR: &str = "filter-bar";
pub(crate) const FILTER_CLOSE: &str = "filter-close";
/// The filter bar's keys.
pub const FILTER: &str = "Filter";

actions!(trove, [OpenFilter, CloseFilter, UseAsDefault]);

/// Groups the listing under headers.
#[derive(Clone, Copy, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct GroupBy(pub Group);

/// Shows or hides a column of the list view.
#[derive(Clone, Copy, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct ToggleColumn(pub Col);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "nd::schemars")]
#[serde(rename_all = "kebab-case")]
pub enum Group {
    #[default]
    None,
    Kind,
    Date,
    Size,
}

/// A column the list view can show beside the names, in the order they stand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Col {
    Size,
    Kind,
    Modified,
    Created,
    Permissions,
    Owner,
    Dimensions,
    Duration,
    Artist,
    Album,
}

impl Col {
    pub const ALL: [Col; 10] = [
        Col::Size,
        Col::Kind,
        Col::Modified,
        Col::Created,
        Col::Permissions,
        Col::Owner,
        Col::Dimensions,
        Col::Duration,
        Col::Artist,
        Col::Album,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Col::Size => "size",
            Col::Kind => "kind",
            Col::Modified => "modified",
            Col::Created => "created",
            Col::Permissions => "permissions",
            Col::Owner => "owner",
            Col::Dimensions => "dimensions",
            Col::Duration => "duration",
            Col::Artist => "artist",
            Col::Album => "album",
        }
    }

    pub fn from_id(id: &str) -> Option<Col> {
        Col::ALL.into_iter().find(|c| c.id() == id)
    }

    pub fn title(self) -> &'static str {
        match self {
            Col::Size => tr!("Size"),
            Col::Kind => tr!("Kind"),
            Col::Modified => tr!("Modified"),
            Col::Created => tr!("Created"),
            Col::Permissions => tr!("Permissions"),
            Col::Owner => tr!("Owner"),
            Col::Dimensions => tr!("Dimensions"),
            Col::Duration => tr!("Duration"),
            Col::Artist => tr!("Artist"),
            Col::Album => tr!("Album"),
        }
    }

    pub(crate) fn width(self) -> f32 {
        match self {
            Col::Size => 96.,
            Col::Kind => 132.,
            Col::Modified | Col::Created => 168.,
            Col::Permissions => 112.,
            Col::Owner | Col::Dimensions => 120.,
            Col::Duration => 88.,
            Col::Artist | Col::Album => 160.,
        }
    }

    /// The listing's own sort behind this column's header, where it has one.
    pub(crate) fn sort_key(self) -> Option<SortKey> {
        match self {
            Col::Size => Some(SortKey::Size),
            Col::Kind => Some(SortKey::Kind),
            Col::Modified => Some(SortKey::Modified),
            Col::Created => Some(SortKey::Created),
            _ => None,
        }
    }

    /// Whether the value is read from the file, off the main thread.
    pub(crate) fn costly(self) -> bool {
        matches!(self, Col::Owner | Col::Dimensions | Col::Duration | Col::Artist | Col::Album)
    }

    fn bit(self) -> u16 {
        1 << self as u16
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct ColumnSet(u16);

impl Default for ColumnSet {
    fn default() -> Self {
        Self(Col::Size.bit() | Col::Kind.bit() | Col::Modified.bit())
    }
}

impl ColumnSet {
    pub fn has(self, col: Col) -> bool {
        self.0 & col.bit() != 0
    }

    pub fn toggled(self, col: Col) -> Self {
        Self(self.0 ^ col.bit())
    }

    pub fn iter(self) -> impl Iterator<Item = Col> {
        Col::ALL.into_iter().filter(move |c| self.has(*c))
    }

    fn want(self) -> Want {
        Want {
            owner: self.has(Col::Owner),
            dimensions: self.has(Col::Dimensions),
            media: self.has(Col::Duration) || self.has(Col::Artist) || self.has(Col::Album),
        }
    }
}

impl From<String> for ColumnSet {
    fn from(s: String) -> Self {
        Self(s.split(',').filter_map(|id| Col::from_id(id.trim())).fold(0, |set, c| set | c.bit()))
    }
}

impl From<ColumnSet> for String {
    fn from(set: ColumnSet) -> Self {
        set.iter().map(Col::id).collect::<Vec<_>>().join(",")
    }
}

pub struct FilterBar {
    field: Entity<TextFieldState>,
    text: SharedString,
    _sub: Subscription,
}

/// A header over the entries of one group, from `start` of the listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub label: &'static str,
    pub start: usize,
    pub len: usize,
}

#[derive(Default)]
pub struct Arrange {
    pub(crate) filter: Option<FilterBar>,
    pub(crate) group: Group,
    pub(crate) columns: ColumnSet,
    /// A sort by a column that is no sort key of the listing's own.
    pub(crate) column_sort: Option<(Col, bool)>,
    pub(crate) details: Details,
    pub(crate) heads: Vec<Head>,
    /// The rows that are headers, and the grid's fillers around them.
    pub(crate) rows_heads: IdMap<Head>,
    pub(crate) synthetic: Rc<IdSet>,
    /// The tiles to a row the grid's fillers were laid out for.
    pub(crate) lanes: usize,
}

impl Arrange {
    pub(crate) fn filter_text(&self) -> &str {
        self.filter.as_ref().map_or("", |f| f.text.as_ref())
    }

    pub(crate) fn head(&self, id: &EntryId) -> Option<Head> {
        self.rows_heads.get(id).copied()
    }

    pub(crate) fn sorts_by_costly(&self) -> bool {
        self.column_sort.is_some_and(|(c, _)| c.costly())
    }
}

/// Where the groups by date start, against the day the listing was read.
struct Ages {
    starts: [SystemTime; 4],
}

const AGES: [&str; 5] = [
    tr_mark!("Today"),
    tr_mark!("Yesterday"),
    tr_mark!("Previous 7 days"),
    tr_mark!("Earlier this year"),
    tr_mark!("Older"),
];
const SIZES: [&str; 7] = [
    tr_mark!("Folders"),
    tr_mark!("Over 1 GB"),
    tr_mark!("100 MB to 1 GB"),
    tr_mark!("1 MB to 100 MB"),
    tr_mark!("100 KB to 1 MB"),
    tr_mark!("Under 100 KB"),
    tr_mark!("Unknown size"),
];
const KINDS: [&str; 14] = [
    "Folder",
    "Application",
    "Archive",
    "Audio",
    "Disk image",
    "Document",
    "Font",
    "Image",
    "PDF document",
    "Presentation",
    "Source code",
    "Spreadsheet",
    "Text",
    "Video",
];

fn bucket(group: Group, e: &Entry, ages: &Ages) -> usize {
    match group {
        Group::None => 0,
        Group::Kind => {
            let label = if e.is_dir() { "Folder" } else { e.file_kind.name() };
            KINDS.iter().position(|k| *k == label).unwrap_or(5)
        }
        Group::Date => {
            let modified = e.meta.as_ref().and_then(|m| m.modified);
            modified.and_then(|t| ages.starts.iter().position(|s| t >= *s)).unwrap_or(4)
        }
        Group::Size if e.is_dir() => 0,
        Group::Size => match e.meta.as_ref().map(|m| m.size) {
            None => 6,
            Some(s) if s >= 1_000_000_000 => 1,
            Some(s) if s >= 100_000_000 => 2,
            Some(s) if s >= 1_000_000 => 3,
            Some(s) if s >= 100_000 => 4,
            Some(_) => 5,
        },
    }
}

/// Reorders `visible`, places in `entries`, so each group's entries stand together, in the sort they already have, and
/// says where each group starts.
pub(crate) fn partition(group: Group, visible: &mut Vec<u32>, entries: &[Entry], today: &Today) -> Vec<Head> {
    let labels: &[&str] = match group {
        Group::None => return Vec::new(),
        Group::Kind => &KINDS,
        Group::Date => &AGES,
        Group::Size => &SIZES,
    };
    let ages = Ages { starts: today.age_starts() };
    let mut buckets: Vec<Vec<u32>> = labels.iter().map(|_| Vec::new()).collect();
    for &i in visible.iter() {
        buckets[bucket(group, &entries[i as usize], &ages)].push(i);
    }
    visible.clear();
    let mut heads = Vec::new();
    let labels: &'static [&'static str] = match group {
        Group::Date => &AGES,
        Group::Size => &SIZES,
        _ => &KINDS,
    };
    for (label, places) in labels.iter().zip(buckets) {
        if !places.is_empty() {
            heads.push(Head { label, start: visible.len(), len: places.len() });
            visible.extend(places);
        }
    }
    heads
}

/// Orders `order`, places in `entries` already sorted by name, by a column the listing cannot sort
/// by itself. Entries with no value stay last either way.
pub(crate) fn sort_by_column(
    order: &mut [u32],
    entries: &[Entry],
    col: Col,
    ascending: bool,
    folders_first: bool,
    facts: &IdMap<Facts>,
) {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Value {
        Number(u128),
        Text(String),
    }
    let value = |e: &Entry| -> Option<Value> {
        let facts = facts.get(&e.id);
        match col {
            Col::Permissions => e.meta.as_ref().map(|m| Value::Number(u128::from(m.mode & 0o7777))),
            Col::Owner => facts?.owner.clone().map(Value::Text),
            Col::Dimensions => facts?.dimensions.map(|(w, h)| Value::Number(u128::from(w) * u128::from(h))),
            Col::Duration => facts?.duration.map(|d| Value::Number(d.as_nanos())),
            Col::Artist => facts?.artist.as_ref().map(|s| Value::Text(s.to_lowercase())),
            Col::Album => facts?.album.as_ref().map(|s| Value::Text(s.to_lowercase())),
            _ => None,
        }
    };
    let key = |i: u32| {
        let e = &entries[i as usize];
        (folders_first && !e.is_dir(), value(e), i)
    };
    let mut keyed: Vec<(bool, Option<Value>, u32)> = order.iter().map(|i| key(*i)).collect();
    keyed.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| match (&a.1, &b.1) {
            (Some(a), Some(b)) if ascending => a.cmp(b),
            (Some(a), Some(b)) => b.cmp(a),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
    });
    for (slot, (_, _, i)) in order.iter_mut().zip(keyed) {
        *slot = i;
    }
}

/// The text of a column the listing's other columns do not draw.
pub(crate) fn column_text(col: Col, e: &Entry, details: &Details, today: &Today) -> String {
    let meta = e.meta.as_ref();
    let facts = details.get(&e.id);
    match col {
        Col::Created => meta.and_then(|m| m.created).map(|t| today.modified(t)),
        Col::Permissions => meta.map(|m| format::permissions(m.mode)),
        Col::Owner => facts.and_then(|f| f.owner.clone()),
        Col::Dimensions => facts.and_then(|f| f.dimensions).map(|(w, h)| format!("{w} \u{d7} {h}")),
        Col::Duration => facts.and_then(|f| f.duration).map(format::duration),
        Col::Artist => facts.and_then(|f| f.artist.clone()),
        Col::Album => facts.and_then(|f| f.album.clone()),
        _ => None,
    }
    .unwrap_or_default()
}

/// The columns' checks, as the header's menu and the folder's "Columns" list them.
pub(crate) fn column_items(shown: ColumnSet) -> impl Iterator<Item = MenuItem> {
    Col::ALL.into_iter().map(move |c| MenuItem::action(c.title(), ToggleColumn(c)).checked(shown.has(c)))
}

/// What a folder with no view of its own shows.
fn defaults(prefs: &TroveSettings) -> (Group, ColumnSet, Option<(Col, bool)>) {
    let columns = ColumnSet::from(prefs.default_columns.clone());
    let sort = Col::from_id(&prefs.default_column_sort).filter(|c| c.sort_key().is_none() && columns.has(*c));
    (prefs.default_group, columns, sort.map(|c| (c, prefs.sort().ascending)))
}

impl Tab {
    /// Takes the view of the folder `location` as the tab comes to it: the one saved for it, else
    /// the default. A new tab keeps the view it was made with, and the columns view stays while
    /// moving through folders with none saved.
    pub(crate) fn arrive(&mut self, location: &Location, new_tab: bool, cx: &mut Context<Self>) {
        let Location::Dir(dir) = location else { return };
        let prefs = crate::settings::get(cx);
        let saved = folder_views::get(dir, cx);
        let mut sort = prefs.sort();
        let (mut group, mut columns, mut column_sort) = defaults(&prefs);
        if let Some(v) = &saved {
            sort = SortOrder { key: v.sort.key(), ascending: v.ascending, ..sort };
            (group, columns) = (v.group, v.columns);
            column_sort = v.column_sort.as_deref().and_then(Col::from_id).map(|c| (c, v.ascending));
        }
        let view = match &saved {
            Some(v) => v.view.view(),
            None if new_tab || self.view == View::Columns => self.view,
            None => View::from(prefs.default_view),
        };
        self.view = view;
        self.sort = sort;
        let a = &mut self.extras.arrange;
        (a.group, a.columns, a.column_sort) = (group, columns, column_sort);
        a.details.set_want(columns.want());
        self.table.invalidate_all(cx);
        self.extras.columns.set_sort(self.show_hidden, sort, cx);
    }

    fn folder_view(&self) -> FolderView {
        let saved = TabState::new(&self.location, self.view, self.sort);
        let a = &self.extras.arrange;
        FolderView {
            view: saved.view,
            sort: saved.sort,
            ascending: a.column_sort.map_or(saved.ascending, |(_, up)| up),
            group: a.group,
            columns: a.columns,
            column_sort: a.column_sort.map(|(c, _)| c.id().to_owned()),
        }
    }

    /// Saves the folder's view after the user changed it.
    pub(crate) fn remember(&mut self, cx: &mut Context<Self>) {
        if let Location::Dir(dir) = &self.location {
            folder_views::put(dir, self.folder_view(), cx);
        }
    }

    /// Makes this folder's view the default, and lets the folder follow it from here on.
    pub fn use_as_default(&mut self, cx: &mut Context<Self>) {
        let Location::Dir(dir) = self.location.clone() else { return };
        let view = self.folder_view();
        let direction = if view.ascending { "ascending" } else { "descending" };
        crate::settings::set(cx, "default_view", &view.view);
        crate::settings::set(cx, "default_sort", &view.sort);
        crate::settings::set(cx, "default_sort_order", &direction);
        crate::settings::set(cx, "default_column_sort", &view.column_sort.unwrap_or_default());
        crate::settings::set(cx, "default_group", &view.group);
        crate::settings::set(cx, "default_columns", &String::from(view.columns));
        folder_views::forget(&dir, cx);
    }

    pub fn group(&self) -> Group {
        self.extras.arrange.group
    }

    pub fn set_group(&mut self, group: Group, cx: &mut Context<Self>) {
        if self.extras.arrange.group == group {
            return;
        }
        self.extras.arrange.group = group;
        self.reorder(cx);
    }

    /// The group headers shown, each with the number of entries under it.
    pub fn groups(&self) -> Vec<(&'static str, usize)> {
        self.extras.arrange.heads.iter().map(|h| (h.label, h.len)).collect()
    }

    pub fn column_set(&self) -> ColumnSet {
        self.extras.arrange.columns
    }

    pub fn toggle_column(&mut self, col: Col, cx: &mut Context<Self>) {
        let a = &mut self.extras.arrange;
        a.columns = a.columns.toggled(col);
        a.details.set_want(a.columns.want());
        let lost = a.column_sort.is_some_and(|(c, _)| !a.columns.has(c));
        if lost {
            a.column_sort = None;
        }
        self.table.invalidate_all(cx);
        if lost || self.extras.arrange.sorts_by_costly() {
            self.reorder(cx);
        }
        cx.notify();
    }

    /// Sorts by a column that has no sort key; a costly one reads the folder behind the listing.
    pub(crate) fn sort_column(&mut self, col: Col, ascending: bool, cx: &mut Context<Self>) {
        self.extras.arrange.column_sort = Some((col, ascending));
        self.reorder(cx);
    }

    /// The value a row shows under `col`, for tests.
    pub fn column_value(&self, name: &str, col: Col) -> Option<String> {
        let e = self.entry(&EntryId::of(name))?;
        Some(column_text(col, e, &self.extras.arrange.details, &self.today))
    }

    pub fn filter_text(&self) -> Option<&str> {
        self.extras.arrange.filter.as_ref().map(|f| f.text.as_ref())
    }

    pub fn open_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.extras.arrange.filter.is_none() {
            let field = cx.new(|_| TextFieldState::default().placeholder(tr!("Filter this folder")));
            let sub = cx.observe(&field, |t: &mut Tab, field, cx| {
                if field.read(cx).last_event() == Some(TextEvent::Edited) {
                    let text = field.read(cx).text().clone();
                    t.set_filter(text, cx);
                }
            });
            self.extras.arrange.filter = Some(FilterBar { field, text: SharedString::default(), _sub: sub });
        }
        window.focus(self.pane_id(FILTER_FIELD));
        cx.notify();
    }

    pub fn set_filter(&mut self, text: SharedString, cx: &mut Context<Self>) {
        let Some(bar) = self.extras.arrange.filter.as_mut() else { return };
        bar.text = text;
        crate::trace::timed("filter", || self.refresh(cx));
    }

    /// The column with no sort key the tab's folder is sorted by, and whether upwards.
    pub(crate) fn column_sort(&self) -> Option<(Col, bool)> {
        self.extras.arrange.column_sort.filter(|_| self.location != Location::Recent)
    }

    /// The sort a session or another pane had, a column's own included while it shows.
    pub(crate) fn restore_sort(&mut self, state: &TabState, cx: &mut Context<Self>) {
        let shown = self.extras.arrange.columns;
        self.sort_by(state.sort(), state.column_sort().filter(|(c, _)| shown.has(*c)), cx);
    }

    /// Takes the filter bar away. True when there was one.
    pub fn close_filter(&mut self, cx: &mut Context<Self>) -> bool {
        if self.extras.arrange.filter.take().is_none() {
            return false;
        }
        self.refresh(cx);
        true
    }

    pub(crate) fn filter_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bar = self.extras.arrange.filter.as_ref().filter(|_| !self.showing_results())?;
        let theme = &crate::theme::on_view(cx);
        let me = cx.weak_entity();
        let count =
            tr!("{shown} of {total}", shown = format::group(self.visible.len()), total = format::group(self.total()));
        Some(
            h_flex()
                .id(self.pane_id(FILTER_BAR))
                .key_context(FILTER)
                .w_full()
                .flex_shrink_0()
                .px(theme.spacing.md)
                .py(theme.spacing.xs)
                .gap(theme.spacing.md)
                .items_center()
                .child(search_field(self.pane_id(FILTER_FIELD), &bar.field).label(tr!("Filter")).flex_1().min_w_0())
                .child(text(count).text_size(theme.type_scale.footnote).text_color(theme.text.secondary).tabular_nums())
                .child(icon_button(self.pane_id(FILTER_CLOSE), Icon::X).tooltip(tr!("Close the filter")).on_click(
                    move |_: &ClickEvent, window, cx| {
                        Tab::engage(&me, window, cx);
                        cx.dispatch_action(window.id(), &CloseFilter);
                    },
                ))
                .into_any_element(),
        )
    }
}

pub(crate) fn bind(cx: &mut App) {
    let filter = Some(FILTER);
    cx.bind_keys([
        KeyBinding::new("secondary-shift-f", OpenFilter, Some(WINDOW)),
        // Bound on the listing alone: a text field takes "/" as a character.
        KeyBinding::new("/", crate::actions::FocusSearch, Some(FILES)),
        KeyBinding::new("escape", CloseFilter, filter),
        KeyBinding::new("enter", crate::actions::FocusFiles, filter),
        KeyBinding::new("down", crate::actions::FocusFiles, filter),
    ]);
}

pub(crate) fn on_root(root: Scaffold, cx: &mut Context<Root>) -> Scaffold {
    root.on_action(cx.listener(|this, _: &OpenFilter, window, cx| {
        this.active_tab().clone().update(cx, |t, cx| t.open_filter(window, cx));
    }))
    .on_action(cx.listener(|this, _: &CloseFilter, window, cx| {
        this.active_tab().clone().update(cx, |t, cx| t.close_filter(cx));
        this.focus_files(window, cx);
    }))
    .on_action(cx.listener(|this, GroupBy(group): &GroupBy, _, cx| {
        this.active_tab().clone().update(cx, |t, cx| {
            t.set_group(*group, cx);
            t.remember(cx);
        });
    }))
    .on_action(cx.listener(|this, ToggleColumn(col): &ToggleColumn, _, cx| {
        this.active_tab().clone().update(cx, |t, cx| {
            t.toggle_column(*col, cx);
            t.remember(cx);
        });
    }))
    .on_action(cx.listener(|this, _: &UseAsDefault, _, cx| {
        this.active_tab().clone().update(cx, |t, cx| t.use_as_default(cx));
    }))
}
