//! The context menus: on files, on a folder's empty space, on a sidebar row and on a tab.
//! Every item is an action, so a menu item, its key and its toolbar button never disagree; the
//! files' menu acts on the selection it opened on, which a right click on an unselected row moves
//! to that row first.

use std::path::{Path, PathBuf};
use trove_i18n::{tr, tr_n};

use nd::prelude::*;
use trove_fs::SortKey;

use crate::actions::*;
use crate::arrange::{ColumnSet, Group, GroupBy, OpenFilter, UseAsDefault, column_items};
use crate::drives::{FormatDrive, OpenDrive, WriteImage};
use crate::keys::ColumnsView;
use crate::location::Location;
use crate::tab::View;
use crate::templates::Node;

/// What a menu on files acts on, read from the tab when the menu opens.
#[derive(Clone, Debug, Default)]
pub struct Target {
    pub paths: Vec<PathBuf>,
    pub folders: usize,
    /// The one archive selected, for Extract here.
    pub archive: bool,
    /// They are entries of an archive, which only opening and copying work on.
    pub inside: bool,
    /// The listing is a trash.
    pub in_trash: bool,
    /// The listing is Recent, which has no folder to paste into.
    pub recent: bool,
    /// Search rows have no inline rename editor.
    pub searching: bool,
    pub split: bool,
    /// One item that Dropbox can give a link to.
    pub dropbox: bool,
    /// The custom actions that apply to the whole selection.
    pub actions: Vec<trove_ops::AppInfo>,
    /// What the whole selection can be converted to.
    pub converts: Vec<trove_ops::convert::Format>,
}

impl Target {
    /// Whether the menu lists apps to open the selection with: only files, and none in a trash
    /// or an archive.
    pub fn opens_with(&self) -> bool {
        self.folders == 0 && !self.paths.is_empty() && !self.in_trash && !self.inside
    }
}

/// The menu on a selection of files and folders.
pub fn files(menu: ContextMenu, t: &Target) -> ContextMenu {
    let one_folder = t.paths.len() == 1 && t.folders == 1;
    let mut menu = menu.item(tr!("Open"), Open);
    if one_folder {
        menu = menu.item(tr!("Open in new tab"), OpenInNewTab);
        if !t.in_trash {
            menu = menu.item(tr!("Open in terminal"), OpenTerminal);
        }
    }
    if t.opens_with() {
        menu = menu.submenu(open_with(t));
    }
    menu = menu.separator();
    if t.in_trash {
        return menu
            .item(tr!("Restore"), Restore)
            .item(tr!("Copy path"), CopyPath)
            .separator()
            .item_destructive(tr!("Delete permanently"), DeletePermanently);
    }
    menu = menu.item(tr!("Cut"), Cut).item(tr!("Copy"), Copy);
    if t.split {
        menu = menu
            .item(trove_i18n::text(COPY_OTHER), CopyToOtherPane)
            .item(trove_i18n::text(MOVE_OTHER), MoveToOtherPane);
    }
    if one_folder {
        menu = menu.item(tr!("Paste into folder"), PasteInto);
    }
    menu = menu.item(tr!("Copy to\u{2026}"), CopyTo).item(tr!("Move to\u{2026}"), MoveTo);
    menu = menu.item(tr!("Duplicate"), Duplicate).item(tr!("Make link"), MakeLink);
    if t.paths.len() == 1 && !t.searching {
        menu = menu.item(tr!("Rename\u{2026}"), Rename);
    } else if t.paths.len() > 1 {
        menu =
            menu.item(tr_n!(t.paths.len(), "Rename {count} item\u{2026}", "Rename {count} items\u{2026}"), BatchRename);
    }
    menu = menu.separator().item(tr!("Compress"), Compress);
    if !t.converts.is_empty() {
        let to = t.converts.iter().map(|&f| MenuItem::action(f.label(), ConvertTo(f)));
        menu = menu.submenu(Menu::new(tr!("Convert to")).items(to));
    }
    if t.archive {
        let extract = Menu::new(tr!("Extract"))
            .item(MenuItem::action(tr!("Extract here"), ExtractHere))
            .item(MenuItem::action(tr!("Extract and trash archive"), ExtractAndTrash))
            .item(MenuItem::action(tr!("Extract to…"), ExtractTo));
        menu = menu.submenu(extract);
    }
    menu = menu.item(tr!("Copy path"), CopyPath);
    if t.dropbox {
        menu = menu.item(tr!("Copy Dropbox link"), CopyDropboxLink);
    }
    if t.folders == 0 {
        menu = menu.item(tr!("Send to Nearby Device\u{2026}"), SendNearby);
    }
    if one_folder {
        menu = menu.item(tr!("Add to bookmarks"), AddBookmark).item(tr!("Disk usage"), DiskUsage);
    }
    if !t.actions.is_empty() {
        menu = menu.separator();
        for action in &t.actions {
            let item = MenuItem::action(action.name.clone(), RunAction(action.clone()));
            menu = menu.entry(match &action.icon {
                Some(icon) => item.app_icon(icon.clone()),
                None => item,
            });
        }
    }
    menu = menu
        .separator()
        .item_destructive(tr!("Move to Trash"), Trash)
        .separator()
        .item(tr!("Properties\u{2026}"), Properties);
    if t.inside {
        limit(&mut menu.items);
    }
    menu
}

/// Turns off what does nothing in an archive.
fn limit(entries: &mut [MenuItem]) {
    for entry in entries {
        match entry {
            MenuItem::Action { action, enabled, .. } => *enabled &= crate::archives::takes(action.as_any()),
            MenuItem::Submenu(menu) => limit(&mut menu.items),
            MenuItem::Buttons { .. } | MenuItem::Separator | MenuItem::Heading(_) | MenuItem::Role(_) => {}
        }
    }
}

/// `menu` acting on `items`, whatever is selected by the time one of its commands runs.
pub fn on_items(mut menu: ContextMenu, items: &Items) -> ContextMenu {
    bind(&mut menu.items, items);
    menu
}

fn bind(entries: &mut [MenuItem], items: &Items) {
    for entry in entries {
        match entry {
            MenuItem::Action { action, .. } => *action = on(items, action.as_ref()),
            MenuItem::Buttons { buttons, .. } => {
                for button in buttons {
                    button.action = on(items, button.action.as_ref());
                }
            }
            MenuItem::Submenu(menu) => bind(&mut menu.items, items),
            MenuItem::Separator | MenuItem::Heading(_) | MenuItem::Role(_) => {}
        }
    }
}

fn on(items: &Items, action: &dyn Action) -> Box<dyn Action> {
    Box::new(OnItems { items: Some(items.clone()), action: action.boxed_clone() })
}

/// "Open with": the apps for the first file's type with their icons, the default under a heading of
/// its own as in GNOME's app chooser, then a submenu that makes another one the default.
fn open_with(t: &Target) -> Menu {
    let menu = apps_of(t);
    if !trove_ops::open_with::LISTS_APPS {
        return menu;
    }
    menu.item(MenuItem::separator()).item(MenuItem::action(tr!("Other Application\u{2026}"), OtherApp))
}

fn apps_of(t: &Target) -> Menu {
    let mut menu = Menu::new(tr!("Open with"));
    let Some(first) = t.paths.first() else { return menu };
    let Some(apps) = crate::ops::apps_for(first) else {
        return menu.item(MenuItem::action(tr!("Could not list the apps"), OpenWith(String::new())).enabled(false));
    };
    if apps.list.is_empty() {
        return menu.item(MenuItem::action(tr!("No apps for this type"), OpenWith(String::new())).enabled(false));
    }
    let icon = |app: &trove_ops::AppInfo| app.icon.clone().unwrap_or_default();
    let open =
        |app: &trove_ops::AppInfo| MenuItem::action(app.name.clone(), OpenWith(app.id.clone())).app_icon(icon(app));
    let (default, others) = apps.split();
    if let Some(app) = default {
        menu = menu.item(MenuItem::heading(tr!("Default app"))).item(open(app)).item(MenuItem::separator());
    }
    if !others.is_empty() {
        menu = menu.item(MenuItem::heading(tr!("Recommended apps"))).items(others.iter().map(open));
    }
    if !others.is_empty() && !crate::env::get().demo {
        let mut set = Menu::new(tr!("Set as default"));
        for app in others {
            set = set.item(MenuItem::action(app.name.clone(), SetDefaultApp(app.id.clone())).app_icon(icon(app)));
        }
        menu = menu.item(MenuItem::separator()).item(MenuItem::submenu(set));
    }
    menu
}

/// What the empty-space menu shows checked.
#[derive(Clone, Debug)]
pub struct Here {
    pub show_hidden: bool,
    pub sort: trove_fs::SortOrder,
    pub view: View,
    pub group: Group,
    pub columns: ColumnSet,
    pub in_trash: bool,
    pub recent: bool,
    /// The folder is an archive or in one, where nothing can be put.
    pub archive: bool,
    /// The folder is an entry of an archive, not the archive itself.
    pub inside: bool,
    /// What the folder's own commands act on in the menu of a column beside the active one, and
    /// `None` in the menu of the folder shown.
    pub column: Option<Items>,
}

/// The menu on a folder's empty space.
/// `templates` is the last read of the templates folder, `None` while the first is under way.
pub fn folder(menu: ContextMenu, h: &Here, templates: Option<&[Node]>) -> ContextMenu {
    let own = |menu: ContextMenu| match &h.column {
        Some(items) => on_items(menu, items),
        None => menu,
    };
    let mut menu = menu;
    if !h.in_trash && !h.recent {
        let mut folder = ContextMenu::default()
            .item(tr!("New folder"), NewFolder)
            .item(tr!("New file"), NewFile)
            .submenu(from_template(templates))
            .item(tr!("Paste"), Paste)
            .separator()
            .item(tr!("Open in terminal"), OpenTerminal)
            .item(tr!("Disk usage"), DiskUsage)
            .separator();
        if h.archive {
            limit(&mut folder.items);
        }
        menu.items.extend(own(folder).items);
    }
    let key = |label: &'static str, k: SortKey| MenuItem::action(label, SortBy(k)).radio(h.sort.key == k);
    let sort = Menu::new(tr!("Sort by")).items([
        key(tr!("Name"), SortKey::Name),
        key(tr!("Size"), SortKey::Size),
        key(tr!("Kind"), SortKey::Kind),
        key(tr!("Modified"), SortKey::Modified),
        key(tr!("Created"), SortKey::Created),
        MenuItem::separator(),
        MenuItem::action(tr!("Ascending"), SortAscending).radio(h.sort.ascending),
        MenuItem::action(tr!("Descending"), SortDescending).radio(!h.sort.ascending),
        MenuItem::separator(),
        MenuItem::action(tr!("Folders first"), ToggleFoldersFirst).checked(h.sort.folders_first),
    ]);
    let view = Menu::new(tr!("View")).items([
        MenuItem::action(tr!("List"), ListView).radio(h.view == View::List),
        MenuItem::action(tr!("Grid"), GridView).radio(h.view == View::Grid),
        MenuItem::action(tr!("Columns"), ColumnsView).radio(h.view == View::Columns),
    ]);
    let mut menu = menu
        .entry(MenuItem::action(tr!("Show hidden files"), ToggleHidden).checked(h.show_hidden))
        .submenu(sort)
        .submenu(view);
    if h.column.is_none() {
        menu = menu.item(tr!("Filter\u{2026}"), OpenFilter);
        if h.view != View::Columns {
            let by = |label: &'static str, g: Group| MenuItem::action(label, GroupBy(g)).radio(h.group == g);
            menu = menu.submenu(Menu::new(tr!("Group by")).items([
                by(tr!("None"), Group::None),
                by(tr!("Kind"), Group::Kind),
                by(tr!("Date"), Group::Date),
                by(tr!("Size"), Group::Size),
            ]));
        }
        if h.view == View::List && !h.in_trash {
            menu = menu.submenu(Menu::new(tr!("Columns")).items(column_items(h.columns)));
        }
        if !h.recent && !h.in_trash {
            menu = menu.item(tr!("Use as Default"), UseAsDefault);
        }
    }
    if h.recent {
        return menu;
    }
    let properties = MenuItem::action(tr!("Properties\u{2026}"), Properties).enabled(!h.inside);
    menu.items.extend(own(ContextMenu::default().separator().entry(properties)).items);
    // Last, as the keyboard opens a menu on its first item.
    if h.in_trash { menu.separator().item_destructive(tr!("Empty Trash"), EmptyTrash) } else { menu }
}

/// "New from template": the templates folder's files, a subfolder as a submenu of its own.
fn from_template(templates: Option<&[Node]>) -> Menu {
    let mut menu = Menu::new(tr!("New from template"));
    let none = |label: &'static str| MenuItem::action(label, NewFromTemplate(PathBuf::new())).enabled(false);
    match templates {
        None => menu.item(none(tr!("Looking\u{2026}"))),
        Some([]) => {
            menu = menu.item(none(tr!("No templates")));
            match &crate::env::get().templates {
                Some(dir) => menu
                    .item(MenuItem::separator())
                    .item(MenuItem::action(tr!("Open templates folder"), OpenTemplatesFolder(dir.clone()))),
                None => menu,
            }
        }
        Some(nodes) => menu.items(nodes.iter().map(template_item)),
    }
}

fn template_item(node: &Node) -> MenuItem {
    match &node.children {
        Some(children) => MenuItem::submenu(Menu::new(node.label.clone()).items(children.iter().map(template_item))),
        None => MenuItem::action(node.label.clone(), NewFromTemplate(node.path.clone())),
    }
}

/// The menu on a path bar segment: the folder it names, then the folders beside it to jump to.
/// `siblings` is `None` while they are still being read.
pub fn crumb(menu: ContextMenu, path: &Path, siblings: Option<&[String]>) -> ContextMenu {
    let dir = path.to_path_buf();
    let on_disk = trove_ops::browse::archive_of(path).is_none();
    let menu = menu
        .item(tr!("Open in new tab"), OpenPlaceInNewTab(Location::Dir(dir.clone())))
        .entry(MenuItem::action(tr!("Open in terminal"), OpenTerminalAt(dir.clone())).enabled(on_disk))
        .item(tr!("Copy path"), CopyPathOf(dir));
    if crate::trash::is_trash_files(path, &crate::env::get().trash) {
        return menu;
    }
    let Some(parent) = path.parent() else { return menu };
    let own = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut beside = Menu::new(tr!("Folders beside it"));
    match siblings {
        None => {
            beside = beside.item(MenuItem::action(tr!("Looking\u{2026}"), GoTo(parent.to_path_buf())).enabled(false))
        }
        Some([]) => {
            beside = beside.item(MenuItem::action(tr!("No other folders"), GoTo(parent.to_path_buf())).enabled(false))
        }
        Some(names) => {
            for name in names {
                beside = beside.item(MenuItem::action(name.clone(), GoTo(parent.join(name))).radio(*name == own));
            }
        }
    }
    menu.separator().submenu(beside)
}

/// What a drive's Format and Write disk image act on, each only where it may be erased.
#[derive(Clone, Debug, Default)]
pub struct Erase {
    pub format: Option<String>,
    pub disk: Option<String>,
}

fn erase_items(mut menu: ContextMenu, erase: &Erase) -> ContextMenu {
    if erase.format.is_some() || erase.disk.is_some() {
        menu = menu.separator();
    }
    if let Some(block) = &erase.format {
        menu = menu.item_destructive(tr!("Format\u{2026}"), FormatDrive(block.clone()));
    }
    if let Some(disk) = &erase.disk {
        menu = menu.item_destructive(tr!("Write disk image\u{2026}"), WriteImage(disk.clone()));
    }
    menu
}

/// What a sidebar row's menu acts on.
#[derive(Clone, Debug)]
pub enum Place {
    Folder {
        path: PathBuf,
        bookmark: bool,
    },
    Volume {
        mount: PathBuf,
        ejectable: bool,
        erase: Erase,
    },
    /// A drive that is not mounted.
    Drive {
        block: String,
        encrypted: bool,
        blank: bool,
        erase: Erase,
    },
    Trash,
    Recent,
}

pub fn sidebar(menu: ContextMenu, place: &Place) -> ContextMenu {
    match place {
        Place::Folder { path, bookmark } => {
            let menu = menu
                .item(tr!("Open in new tab"), OpenPlaceInNewTab(Location::Dir(path.clone())))
                .item(tr!("Disk usage"), DiskUsageOf(path.clone()))
                .separator();
            if *bookmark {
                menu.item(tr!("Remove from bookmarks"), RemoveBookmark(path.clone()))
            } else {
                menu.item(tr!("Add to bookmarks"), BookmarkPlace(path.clone()))
            }
        }
        Place::Volume { mount, ejectable, erase } => {
            let mut menu = menu
                .item(tr!("Open in new tab"), OpenPlaceInNewTab(Location::Dir(mount.clone())))
                .item(tr!("Disk usage"), DiskUsageOf(mount.clone()));
            if *ejectable {
                menu = menu.separator().item(tr!("Eject"), Eject(mount.clone()));
            }
            erase_items(menu, erase)
        }
        Place::Drive { block, encrypted, blank, erase } => {
            let menu = if *blank {
                menu
            } else {
                let mount = if *encrypted { tr!("Unlock\u{2026}") } else { tr!("Mount") };
                menu.item(mount, OpenDrive(block.clone()))
            };
            erase_items(menu, erase)
        }
        Place::Trash => menu
            .item(tr!("Open in new tab"), OpenPlaceInNewTab(Location::Dir(crate::env::get().trash.clone())))
            .separator()
            .item_destructive(tr!("Empty Trash"), EmptyTrash),
        Place::Recent => menu.item(tr!("Open in new tab"), OpenPlaceInNewTab(Location::Recent)),
    }
}

/// The menu on the tab with id `tab`.
pub fn tab(menu: ContextMenu, tab: u64, count: usize) -> ContextMenu {
    let menu =
        menu.item(tr!("Duplicate tab"), DuplicateTab(tab)).separator().item(tr!("Close tab"), CloseTabWithId(tab));
    if count > 1 { menu.item(tr!("Close other tabs"), CloseOtherTabs(tab)) } else { menu }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use nd::components::MenuButton;
    use nd::test::TestApp;

    #[test]
    fn a_row_of_buttons_acts_on_the_items_the_menu_opened_on() {
        let tab = TestApp::new().new(|_| ()).entity_id();
        let items = Items {
            tab,
            paths: vec![PathBuf::from("/a")],
            target: None,
            folder: None,
            in_trash: false,
            sendable: false,
        };
        let buttons = [MenuButton::icon("Copy", Icon::Copy, Copy), MenuButton::icon("Cut", Icon::Copy, Cut)];
        let menu = on_items(ContextMenu::default().entry(MenuItem::buttons("Clipboard", buttons)), &items);
        let [MenuItem::Buttons { buttons, .. }] = menu.items.as_slice() else { panic!("one row of buttons") };
        let on: Vec<&OnItems> = buttons.iter().map(|b| b.action.as_any().downcast_ref().unwrap()).collect();
        assert!(on.iter().all(|o| o.items.as_ref().unwrap().paths == items.paths));
        assert!(on[0].action.partial_eq(&Copy) && on[1].action.partial_eq(&Cut));
    }

    #[test]
    fn a_columns_menu_acts_on_its_own_folder_and_sets_the_view_for_all() {
        let tab = TestApp::new().new(|_| ()).entity_id();
        let folder = Some(PathBuf::from("/a"));
        let here = Here {
            show_hidden: false,
            sort: trove_fs::SortOrder::default(),
            view: View::Columns,
            in_trash: false,
            recent: false,
            group: Default::default(),
            columns: Default::default(),
            archive: false,
            inside: false,
            column: Some(Items {
                tab,
                paths: Vec::new(),
                target: None,
                folder: folder.clone(),
                in_trash: false,
                sendable: false,
            }),
        };
        let menu = super::folder(ContextMenu::default(), &here, Some(&[]));
        let own: Vec<&str> = menu
            .items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { label, action, .. } => Some((label, action.as_any().downcast_ref::<OnItems>()?)),
                _ => None,
            })
            .map(|(label, on)| {
                assert_eq!(on.items.as_ref().unwrap().folder, folder, "{label}");
                label.as_ref()
            })
            .collect();
        assert_eq!(own, ["New folder", "New file", "Paste", "Open in terminal", "Disk usage", "Properties\u{2026}"]);
    }
}
