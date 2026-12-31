//! The user's preferences, through `nd-settings`: `config.toml` in the app's config folder,
//! layered with Nix, fspec and `TROVE_*` variables. The demo keeps its own inside the fixture.

use std::sync::Arc;

use nd::components::{Form, FormRow};
use nd::prelude::*;
use nd::settings::{Event, Field, FieldKind, KeyState, Options, SettingsHandle, SettingsSchema, WatchGuard};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use trove_fs::{SortKey, SortOrder};
use trove_i18n::tr;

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

/// The Preferences form. nd's `settings_form` takes its titles, help and choices from the
/// schema and has no way to translate them.
pub fn form_view(cx: &App) -> Form {
    let handle = cx.try_global::<Loaded>().and_then(|l| l.handle.clone());
    let schema = handle.as_ref().map_or_else(SettingsSchema::of::<TroveSettings>, |h| h.schema().clone());
    let values = serde_json::to_value(&*get(cx)).unwrap_or_default();
    form().child(form_section().children(schema.fields.iter().map(|f| field_row(f, &values, handle.as_ref()))))
}

fn field_texts(path: &str) -> Option<(&'static str, &'static str)> {
    Some(match path {
        "show_hidden" => (tr!("Show hidden"), tr!("Show hidden files (Ctrl+H).")),
        "folders_first" => (tr!("Folders first"), tr!("Folders before files, whatever the sort.")),
        "default_view" => (tr!("Default view"), tr!("The view a new tab opens in.")),
        "default_sort" => (
            tr!("Default sort"),
            tr!("What a new tab sorts by. Created is when the file arrived at its path, such as a download."),
        ),
        "default_column_sort" => (
            tr!("Default column sort"),
            tr!("A list view column to sort by instead, by id, while it is among the default columns: \
                 permissions, owner, dimensions, duration, artist or album. Empty for none."),
        ),
        "default_sort_order" => {
            (tr!("Default sort order"), tr!("Which way a new tab sorts: descending puts the newest and largest first."))
        }
        "default_group" => {
            (tr!("Default group"), tr!("What the list and grid group by in folders with no view of their own."))
        }
        "default_columns" => (
            tr!("Default columns"),
            tr!("The list view's columns there, by id: size, kind, modified, created, permissions, owner, \
                 dimensions, duration, artist, album."),
        ),
        "single_click" => (tr!("Single click"), tr!("Open folders and files with one click instead of two.")),
        "confirm_trash" => (tr!("Confirm trash"), tr!("Ask before moving items to the Trash.")),
        "network_thumbnails" => {
            (tr!("Network thumbnails"), tr!("Read files on network mounts to make their thumbnails."))
        }
        "list_zoom" => {
            (tr!("List zoom"), tr!("Row size in the list and columns views, 0 to 2 (Ctrl+= and Ctrl+- there)."))
        }
        "grid_zoom" => (tr!("Grid zoom"), tr!("Tile size in the grid view, 0 to 4 (Ctrl+= and Ctrl+- there).")),
        "usage_developer" => {
            (tr!("Usage developer"), tr!("Open Disk Usage on worktrees, build output, dependencies and caches."))
        }
        _ => return None,
    })
}

fn choice_text(value: &str) -> &str {
    match value {
        "list" => tr!("List"),
        "grid" => tr!("Grid"),
        "columns" => tr!("Columns"),
        "name" => tr!("Name"),
        "size" => tr!("Size"),
        "kind" => tr!("Kind"),
        "modified" => tr!("Modified"),
        "created" => tr!("Created"),
        "ascending" => tr!("Ascending"),
        "descending" => tr!("Descending"),
        "none" => tr!("None"),
        "date" => tr!("Date"),
        other => other,
    }
}

fn write(handle: Option<&SettingsHandle<TroveSettings>>, key: &str, value: Value, cx: &mut App) {
    let Some(handle) = handle else { return };
    if let Err(e) = handle.set(key, &value) {
        eprintln!("trove: settings: {key}: {e}");
    }
    cx.refresh_windows();
}

fn field_row(field: &Field, values: &Value, handle: Option<&SettingsHandle<TroveSettings>>) -> FormRow {
    let path = field.path.clone();
    let value = values.get(&path);
    let state = handle.map_or(KeyState::Editable, |h| h.key_state(&path));
    let locked = handle.is_none() || state != KeyState::Editable;
    let note = match &state {
        KeyState::ManagedByNix { option, .. } => Some(tr!("Set in your Nix configuration: {option}", option = option)),
        KeyState::ManagedByFspec { option, .. } => Some(tr!("Set in your fspec spec: {option}", option = option)),
        KeyState::Overridden { by } => Some(tr!("Overridden by {source}", source = by.label)),
        KeyState::Editable => None,
    };
    let (title, help) = match field_texts(&path) {
        Some((title, help)) => (title.to_owned(), Some(help.to_owned())),
        None => (field.title.clone(), field.help.clone()),
    };
    let help = match (help, note) {
        (Some(help), Some(note)) => Some(format!("{help}\n{note}")),
        (help, note) => help.or(note),
    };
    let mut row = form_row(title.clone()).id(format!("{path}.row"));
    if let Some(help) = help {
        row = row.help(help);
    }
    let handle = handle.cloned();
    let key = path.clone();
    let control: AnyElement = match &field.kind {
        FieldKind::Toggle => switch(path.clone())
            .label(title)
            .checked(value.and_then(Value::as_bool).unwrap_or(false))
            .disabled(locked)
            .on_toggle(move |e: &Toggled, _, cx| write(handle.as_ref(), &key, Value::Bool(e.checked), cx))
            .into_any_element(),
        FieldKind::Integer { min, max } => stepper(path.clone(), value.and_then(Value::as_f64).unwrap_or(0.))
            .range(min.unwrap_or(0.)..=max.unwrap_or(f64::from(u8::MAX)))
            .with_field(0)
            .label(title)
            .disabled(locked)
            .on_change(move |e: &StepperChanged, _, cx| {
                write(handle.as_ref(), &key, Value::from(e.value.round() as i64), cx)
            })
            .into_any_element(),
        FieldKind::Choice(choices) => {
            let current = value.and_then(Value::as_str).unwrap_or_default();
            let index = choices.iter().position(|c| c.value == current).unwrap_or(0);
            let labels: Vec<String> = choices.iter().map(|c| choice_text(&c.value).to_owned()).collect();
            let values: Vec<String> = choices.iter().map(|c| c.value.clone()).collect();
            select(path.clone(), labels)
                .selected(index)
                .label(title)
                .disabled(locked)
                .on_change(move |e: &SelectChanged, _, cx| {
                    if let Some(v) = values.get(e.index) {
                        write(handle.as_ref(), &key, Value::String(v.clone()), cx);
                    }
                })
                .into_any_element()
        }
        _ => text_field(path.clone())
            .text(value.and_then(Value::as_str).unwrap_or_default().to_owned())
            .label(title)
            .disabled(locked)
            .w(px(220.))
            .on_change(move |e: &TextChanged, _, cx| {
                write(handle.as_ref(), &key, Value::String(e.text.to_string()), cx)
            })
            .into_any_element(),
    };
    row.child(control)
}

/// Writes one key, keeping the file's comments. A key Nix or fspec manages stays as it is.
pub fn set<V: Serialize>(cx: &App, key: &str, value: &V) {
    if let Some(Loaded { handle: Some(h), .. }) = cx.try_global::<Loaded>()
        && let Err(e) = h.set(key, value)
    {
        eprintln!("trove: settings: {key}: {e}");
    }
}
