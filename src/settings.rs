//! The user's preferences, through `nd-settings`: `config.toml` in the app's config folder,
//! layered with Nix, fspec and `TROVE_*` variables. The demo keeps its own inside the fixture.

use std::sync::Arc;

use nd::prelude::*;
use nd::settings::{Event, Options, SettingsHandle, WatchGuard};
use serde::{Deserialize, Serialize};
use trove_fs::{SortKey, SortOrder};

use crate::arrange::{ColumnSet, Group};
use crate::tab::View;

#[derive(Settings, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "nd::schemars")]
#[serde(default, deny_unknown_fields)]
pub struct TroveSettings {
    /// Show hidden files (Ctrl+H).
    pub show_hidden: bool,
    /// Folders before files, whatever the sort.
    pub folders_first: bool,
    /// The view a new tab opens in.
    pub default_view: DefaultView,
    /// What a new tab sorts by. Created is when the file arrived at its path, such as a download.
    pub default_sort: DefaultSort,
    /// A list view column to sort by instead, by id, while it is among the default columns:
    /// permissions, owner, dimensions, duration, artist or album. Empty for none.
    pub default_column_sort: String,
    /// Which way a new tab sorts: descending puts the newest and largest first.
    pub default_sort_order: SortDirection,
    /// What the list and grid group by in folders with no view of their own.
    pub default_group: Group,
    /// The list view's columns there, by id: size, kind, modified, created, permissions, owner,
    /// dimensions, duration, artist, album.
    pub default_columns: String,
    /// Open folders and files with one click instead of two.
    pub single_click: bool,
    /// Ask before moving items to the Trash.
    pub confirm_trash: bool,
    /// Read files on network mounts to make their thumbnails.
    pub network_thumbnails: bool,
    /// Row size in the list and columns views, 0 to 2 (Ctrl+= and Ctrl+- there).
    pub list_zoom: u8,
    /// Tile size in the grid view, 0 to 4 (Ctrl+= and Ctrl+- there).
    pub grid_zoom: u8,
    /// Open Disk Usage on worktrees, build output, dependencies and caches.
    pub usage_developer: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "nd::schemars")]
#[serde(rename_all = "kebab-case")]
pub enum DefaultView {
    List,
    Grid,
    Columns,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "nd::schemars")]
#[serde(rename_all = "kebab-case")]
pub enum DefaultSort {
    Name,
    Size,
    Kind,
    Modified,
    Created,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "nd::schemars")]
#[serde(rename_all = "kebab-case")]
pub enum SortDirection {
    Ascending,
    Descending,
}

impl From<DefaultView> for View {
    fn from(view: DefaultView) -> Self {
        match view {
            DefaultView::List => View::List,
            DefaultView::Grid => View::Grid,
            DefaultView::Columns => View::Columns,
        }
    }
}

impl TroveSettings {
    /// The sort a new tab opens with.
    pub fn sort(&self) -> SortOrder {
        let key = match self.default_sort {
            DefaultSort::Name => SortKey::Name,
            DefaultSort::Size => SortKey::Size,
            DefaultSort::Kind => SortKey::Kind,
            DefaultSort::Modified => SortKey::Modified,
            DefaultSort::Created => SortKey::Created,
        };
        let ascending = self.default_sort_order == SortDirection::Ascending;
        SortOrder { key, ascending, folders_first: self.folders_first }
    }
}

impl Default for TroveSettings {
    fn default() -> Self {
        Self {
            show_hidden: false,
            folders_first: true,
            default_view: DefaultView::List,
            default_sort: DefaultSort::Modified,
            default_column_sort: String::new(),
            default_sort_order: SortDirection::Descending,
            default_group: Group::None,
            default_columns: ColumnSet::default().into(),
            single_click: false,
            confirm_trash: false,
            network_thumbnails: false,
            list_zoom: 0,
            grid_zoom: crate::zoom::GRID_DEFAULT as u8,
            usage_developer: false,
        }
    }
}

/// Notified after every change to the settings, from Preferences, a shortcut or the file edited
/// by hand, so each window brings its open tabs up to date.
pub struct Changes;

struct Loaded {
    handle: Option<SettingsHandle<TroveSettings>>,
    fallback: Arc<TroveSettings>,
    changes: Entity<Changes>,
    /// The handle's change reports, which the file watcher sends from its own thread.
    reports: flume::Receiver<()>,
    _watch: Option<WatchGuard>,
}

/// Reads the settings and watches their files; a file that does not load leaves the defaults
/// in force.
pub fn init(cx: &mut App) {
    if cx.has_global::<Loaded>() {
        return;
    }
    let env = crate::env::get();
    let mut opts = Options::new("trove");
    if env.demo {
        opts = opts.paths(nd::settings::Paths::in_dir(&env.home.join(".config/trove")));
    }
    let handle = match SettingsHandle::<TroveSettings>::load(opts) {
        Ok(h) => Some(h),
        Err(e) => {
            eprintln!("trove: settings: {e}");
            None
        }
    };
    let (tx, reports) = flume::unbounded();
    let mut watch = None;
    if let Some(h) = &handle {
        nd::components::forms::settings::provide(cx, h.clone());
        h.on_event(move |e| {
            if matches!(e, Event::Changed(_)) {
                let _ = tx.send(());
            }
        });
        watch = h.watch().map_err(|e| eprintln!("trove: settings: not watched: {e}")).ok();
    }
    let changes = cx.new(|_| Changes);
    crate::pump::pump(reports.clone(), changes.downgrade(), |_, _, cx| {
        cx.notify();
        true
    });
    cx.set_global(Loaded { handle, fallback: Arc::new(TroveSettings::default()), changes, reports, _watch: watch });
}

/// What to observe for changes to the settings.
pub fn changes(cx: &App) -> Option<Entity<Changes>> {
    cx.try_global::<Loaded>().map(|l| l.changes.clone())
}

/// Delivers the changes waiting where no host runs to pump them (tier 1 tests). Returns
/// whether there were any.
pub fn drain(cx: &mut App) -> bool {
    let Some(l) = cx.try_global::<Loaded>() else { return false };
    if l.reports.try_iter().count() == 0 {
        return false;
    }
    l.changes.clone().update(cx, |_, cx| cx.notify());
    true
}

pub fn get(cx: &App) -> Arc<TroveSettings> {
    match cx.try_global::<Loaded>() {
        Some(Loaded { handle: Some(h), .. }) => h.get(),
        Some(l) => l.fallback.clone(),
        None => Arc::new(TroveSettings::default()),
    }
}

/// Writes one key, keeping the file's comments. A key Nix or fspec manages stays as it is.
pub fn set<V: Serialize>(cx: &App, key: &str, value: &V) {
    if let Some(Loaded { handle: Some(h), .. }) = cx.try_global::<Loaded>()
        && let Err(e) = h.set(key, value)
    {
        eprintln!("trove: settings: {key}: {e}");
    }
}
