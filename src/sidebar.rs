//! The sidebar: Favourites, Bookmarks, Devices and Network as one source list. Volumes follow
//! `watch_volumes`; a volume's usage bar fills in when statvfs answers, asked off the main
//! thread and given up on after two seconds, so a dead share costs the window nothing. Files dropped on a place go into it, and a folder dropped
//! between the bookmarks becomes one. Drives not mounted yet are listed dimmed beside them, and
//! the tailnet's machines under Network (`drives`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use trove_i18n::tr;

use nd::prelude::*;
use trove_fs::{Place, PlaceIcon, Usage, Volume, VolumeKind};

use crate::actions::{DRAG_FILES, DropOnto, OpenPlaceInNewTab, refuses};
use crate::drives::{self, Drives};
use crate::env::is_device;
use crate::format;
use crate::icons;
use crate::location::Location;
use crate::menus;
use crate::pump::pump;

type OnOpen = Rc<dyn Fn(Location, &mut Window, &mut App)>;

const RECENT: &str = "recent";
const TRASH: &str = "trash";
const EJECT: &str = "eject";
const DRIVE: &str = "drive:";
const MACHINE: &str = "machine:";

pub struct Sidebar {
    places: Vec<Place>,
    bookmarks: Vec<Place>,
    volumes: Vec<Volume>,
    usage: HashMap<PathBuf, Usage>,
    /// Why the last eject of a volume failed, shown under it.
    eject_errors: HashMap<PathBuf, String>,
    current: Option<Location>,
    on_open: OnOpen,
    drives: Entity<Drives>,
    _drives: Subscription,
}

impl Sidebar {
    pub fn new(on_open: impl Fn(Location, &mut Window, &mut App) + 'static, cx: &mut Context<Self>) -> Self {
        let env = crate::env::get();
        if let Some(watch) = crate::env::watch_volumes() {
            pump(watch, cx.weak_entity(), |this: &mut Sidebar, sets, cx| {
                if let Some(volumes) = sets.into_iter().last() {
                    this.set_volumes(volumes, cx);
                }
                true
            });
        }
        let drives = drives::shared(cx);
        let watch_drives = cx.observe(&drives, |_, _, cx| cx.notify());
        let mut this = Self {
            places: env.places.clone(),
            bookmarks: env.bookmarks.clone(),
            volumes: Vec::new(),
            usage: HashMap::new(),
            eject_errors: HashMap::new(),
            current: None,
            on_open: Rc::new(on_open),
            drives,
            _drives: watch_drives,
        };
        this.set_volumes(crate::env::volumes(), cx);
        this
    }

    pub fn volumes(&self) -> &[Volume] {
        &self.volumes
    }

    /// The bytes free on the volume mounted at `mount`, once its file system has answered.
    pub fn free_of(&self, mount: &std::path::Path) -> Option<u64> {
        self.usage.get(mount).map(|u| u.free)
    }

    /// Highlights the row for the active tab's location, if it has one.
    pub fn set_current(&mut self, location: &Location, cx: &mut Context<Self>) {
        if self.current.as_ref() != Some(location) {
            self.current = Some(location.clone());
            // A folder was just left or entered, so what the volumes had free may have moved on.
            let mounts = self.volumes.iter().map(|v| v.mount_point.clone()).collect();
            self.ask_usage(mounts, cx);
            cx.notify();
        }
    }

    fn set_volumes(&mut self, volumes: Vec<Volume>, cx: &mut Context<Self>) {
        let unknown: Vec<PathBuf> = volumes
            .iter()
            .filter(|v| !self.usage.contains_key(&v.mount_point))
            .map(|v| v.mount_point.clone())
            .collect();
        self.ask_usage(unknown, cx);
        self.volumes = volumes;
        cx.notify();
    }

    fn ask_usage(&mut self, mounts: Vec<PathBuf>, cx: &mut Context<Self>) {
        for mount in mounts {
            let answer = crate::env::usage(mount.clone(), Duration::from_secs(2));
            if !crate::pump::live() {
                if let Ok(Some(u)) = answer.try_recv() {
                    self.usage.insert(mount, u);
                }
                continue;
            }
            pump(answer, cx.weak_entity(), move |this: &mut Sidebar, answers, cx| {
                if let Some(u) = answers.into_iter().flatten().last()
                    && this.usage.insert(mount.clone(), u) != Some(u)
                {
                    cx.notify();
                }
                false
            });
        }
    }

    fn id_for(&self, location: &Location) -> Option<SharedString> {
        let env = crate::env::get();
        match location {
            Location::Recent => Some(RECENT.into()),
            Location::Dir(p) if *p == env.trash => Some(TRASH.into()),
            Location::Dir(p) => {
                let place = self.places.iter().chain(&self.bookmarks).find(|pl| pl.path == *p);
                let volume = self.volumes.iter().find(|v| v.mount_point == *p);
                place.map(|pl| place_id(&pl.path)).or_else(|| volume.map(|v| volume_id(&v.mount_point)))
            }
        }
    }

    fn location_of(id: &str) -> Option<Location> {
        if id == RECENT {
            return Some(Location::Recent);
        }
        if id == TRASH {
            return Some(Location::Dir(crate::env::get().trash.clone()));
        }
        let path = id.strip_prefix("place:").or_else(|| id.strip_prefix("volume:"))?;
        Some(Location::Dir(PathBuf::from(path)))
    }

    /// For tests.
    pub fn bookmarks(&self) -> &[Place] {
        &self.bookmarks
    }

    /// The bookmarks with a row of their own: one of a place is that place's row above.
    fn listed_bookmarks(&self) -> impl Iterator<Item = &Place> {
        self.bookmarks.iter().filter(|b| self.places.iter().all(|p| p.path != b.path))
    }

    /// The slots a folder dropped between rows becomes a bookmark in: their parent, and the only
    /// index there. Any in Bookmarks; without that section, where it will be, below the places.
    fn bookmark_slots(&self) -> (Option<&'static str>, Option<usize>) {
        if self.listed_bookmarks().next().is_some() {
            return (Some("bookmarks"), None);
        }
        // Recent and the Trash are rows among the places, and Adwaita sets the rest of them apart.
        let rows = self.places.len() + 2;
        if crate::theme::adwaita() {
            (None, Some(rows + usize::from(self.places.len() > 1)))
        } else {
            (Some("favourites"), Some(rows))
        }
    }

    /// Adds `path` to Bookmarks, before the one at `before` or after them all. The demo keeps it in
    /// memory: the real bookmarks file is never written from the fixture.
    pub fn add_bookmark(&mut self, path: PathBuf, before: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.bookmarks.iter().any(|b| b.path == path) {
            return;
        }
        let label = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        let at = before.as_ref().and_then(|b| self.bookmarks.iter().position(|p| p.path == *b));
        let place = Place { label, path: path.clone(), icon: PlaceIcon::Folder };
        self.bookmarks.insert(at.unwrap_or(self.bookmarks.len()), place);
        cx.notify();
        if crate::env::get().demo {
            return;
        }
        crate::ops::in_order(
            cx.weak_entity(),
            move || trove_fs::add_bookmark(&path, None, before.as_deref()).map_err(|e| e.to_string()),
            |_, result, _| {
                if let Err(e) = result {
                    eprintln!("trove: adding a bookmark: {e}");
                }
            },
        );
    }

    pub fn remove_bookmark(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|b| b.path != path);
        if self.bookmarks.len() == before {
            return;
        }
        cx.notify();
        if crate::env::get().demo {
            return;
        }
        let path = path.to_path_buf();
        crate::ops::in_order(
            cx.weak_entity(),
            move || trove_fs::remove_bookmark(&path).map_err(|e| e.to_string()),
            |_, result, _| {
                if let Err(e) = result {
                    eprintln!("trove: removing a bookmark: {e}");
                }
            },
        );
    }

    pub fn eject_mount(&mut self, mount: &std::path::Path, cx: &mut Context<Self>) {
        self.eject(&volume_id(mount), cx);
    }

    /// What the menu of the row `id` acts on.
    fn menu_place(&self, id: &str, cx: &App) -> Option<menus::Place> {
        let env = crate::env::get();
        let drives = self.drives.read(cx);
        let erase = |block: &str| {
            let (format, disk) = drives.erasable(block);
            menus::Erase { format, disk }
        };
        if let Some(block) = id.strip_prefix(DRIVE) {
            let shown = drives.unmounted().into_iter().find(|s| s.block == block)?;
            let (encrypted, blank) = (shown.encrypted, shown.blank);
            return Some(menus::Place::Drive { block: shown.block, encrypted, blank, erase: erase(block) });
        }
        match Self::location_of(id)? {
            Location::Recent => Some(menus::Place::Recent),
            Location::Dir(p) if p == env.trash => Some(menus::Place::Trash),
            Location::Dir(p) => {
                if id.starts_with("volume:")
                    && let Some(v) = self.volumes.iter().find(|v| v.mount_point == p)
                {
                    let erase = drives.block_at(&p).map(erase).unwrap_or_default();
                    return Some(menus::Place::Volume { mount: p, ejectable: ejectable(v.kind), erase });
                }
                let bookmark = id.starts_with("place:") && self.bookmarks.iter().any(|b| b.path == p);
                Some(menus::Place::Folder { path: p, bookmark })
            }
        }
    }

    /// Files dropped on a place go into it (into the Trash, trashed); folders dropped between
    /// the bookmarks become bookmarks.
    fn dropped(me: WeakEntity<Self>, e: &Dropped, files: &DropFiles, window: &mut Window, cx: &mut App) {
        let Some(slot) = &e.slot else { return };
        if let Some(on) = &slot.on {
            if let Some(Location::Dir(dest)) = Self::location_of(on) {
                DropOnto::send(files, e.modifiers, dest, window, cx);
            }
            return;
        }
        let before = me.upgrade().and_then(|this| Some(this.read(cx).listed_bookmarks().nth(slot.index)?.path.clone()));
        files.then(window, cx, move |item, _, window, cx| {
            let (id, left_out) = (window.id(), item.left_out);
            let paths: Vec<PathBuf> = item.ids.iter().map(|id| PathBuf::from(id.as_ref())).collect();
            let _ = me.update(cx, |_, cx| {
                crate::ops::background(
                    cx.weak_entity(),
                    move || {
                        let named = paths.len() + left_out;
                        let folders: Vec<_> = paths.into_iter().filter(|p| p.is_dir()).collect();
                        (named - folders.len(), folders)
                    },
                    move |this, (left_out, folders), cx| {
                        crate::ops::notify_left_out(cx, id, left_out);
                        for path in folders {
                            this.add_bookmark(path, before.clone(), cx);
                        }
                    },
                );
            });
        });
    }

    fn eject(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(mount) = id.strip_prefix("volume:").map(PathBuf::from) else { return };
        let Some(volume) = self.volumes.iter().find(|v| v.mount_point == mount).cloned() else { return };
        self.eject_errors.remove(&mount);
        if crate::env::get().demo {
            self.volumes.retain(|v| v.mount_point != mount);
            cx.notify();
            return;
        }
        pump(trove_fs::unmount(&volume), cx.weak_entity(), move |this: &mut Sidebar, results, cx| {
            if let Some(Err(why)) = results.into_iter().last() {
                this.eject_errors.insert(mount.clone(), why);
                cx.notify();
            }
            false
        });
    }

    /// The row of a drive not mounted or of a machine on the tailnet was clicked.
    fn activate(drives: &Entity<Drives>, id: &str, window: &mut Window, cx: &mut App) {
        let window = window.id();
        if let Some(block) = id.strip_prefix(DRIVE) {
            drives.update(cx, |d, cx| d.open(block, window, cx));
        } else if let Some(host) = id.strip_prefix(MACHINE)
            && let Ok((address, _)) = trove_drives::gvfs::Address::parse(&format!("sftp://{host}/"))
        {
            drives::open_connect(cx, window, Some(address));
        }
    }

    fn nodes(&self, cx: &App) -> Vec<SourceNode> {
        let drives = self.drives.read(cx);
        let adwaita = crate::theme::adwaita();
        let mut nodes = Vec::new();
        let place = |p: &Place| {
            // Every other label is the folder's name on disk.
            let label = if p.icon == PlaceIcon::Home { tr!("Home").to_owned() } else { p.label.clone() };
            source_node(place_id(&p.path), label).icon(icons::for_place(p.icon))
        };
        let recent = source_node(RECENT, tr!("Recent")).icon(icons::recent());
        let trash = source_node(TRASH, tr!("Trash")).icon(Icon::Trash);
        let mut places = self.places.iter().map(place);
        if adwaita {
            nodes.extend(places.next());
            nodes.extend([recent, trash]);
            if places.len() > 0 {
                nodes.push(nd::components::source_separator("folders", ""));
                nodes.extend(places);
            }
        } else {
            nodes.push(source_section("favourites", tr!("Favourites")));
            nodes.extend(
                places.next().into_iter().chain([recent]).chain(places).chain([trash]).map(|n| n.parent("favourites")),
            );
        }

        if self.listed_bookmarks().next().is_some() {
            nodes.push(source_section("bookmarks", tr!("Bookmarks")));
            nodes.extend(self.listed_bookmarks().map(|p| place(p).parent("bookmarks")));
        }
        for (section, title, wanted) in [("devices", tr!("Devices"), true), ("network", tr!("Network"), false)] {
            let vols: Vec<&Volume> = self.volumes.iter().filter(|v| is_device(v.kind) == wanted).collect();
            let unmounted = if wanted { drives.unmounted() } else { Vec::new() };
            let machines = if wanted { &[] } else { drives.machines() };
            if vols.is_empty() && unmounted.is_empty() && machines.is_empty() {
                continue;
            }
            nodes.push(source_section(section, title));
            for v in vols {
                let mut node = source_node(volume_id(&v.mount_point), volume_label(v))
                    .icon(icons::for_volume(v.kind))
                    .parent(section);
                let usage = self.usage.get(&v.mount_point).filter(|u| u.total > 0);
                if let Some(u) = usage {
                    let used = u.total.saturating_sub(u.free) as f64 / u.total as f64;
                    node = node.caption(tr!("{size} free", size = format::size(u.free))).meter(used as f32);
                }
                if let Some(why) = self.eject_errors.get(&v.mount_point) {
                    node = node.caption(why.clone());
                }
                if ejectable(v.kind) {
                    node = node.actions([EJECT]);
                }
                nodes.push(node);
            }
            for s in unmounted {
                let icon = icons::for_volume(if s.removable { VolumeKind::Removable } else { VolumeKind::Internal });
                let size = trove_drives::model::size_text(s.size);
                let caption = match drives.error(&s.block) {
                    Some(why) => why.to_owned(),
                    None if s.blank => tr!("{size}, not formatted", size = size),
                    None if s.encrypted => tr!("{size}, locked", size = size),
                    None => size,
                };
                nodes.push(
                    source_node(format!("{DRIVE}{}", s.block), s.name)
                        .icon(if s.encrypted { Icon::Lock } else { icon })
                        .caption(caption)
                        .busy(drives.is_mounting(&s.block))
                        .dimmed(true)
                        .parent(section),
                );
            }
            for m in machines {
                nodes.push(
                    source_node(format!("{MACHINE}{}", m.host), m.name.clone())
                        .icon(icons::for_volume(VolumeKind::Network))
                        .parent(section),
                );
            }
        }
        nodes
    }
}

fn ejectable(kind: VolumeKind) -> bool {
    matches!(kind, VolumeKind::Removable | VolumeKind::Phone | VolumeKind::Network | VolumeKind::Gvfs)
}

fn place_id(path: &std::path::Path) -> SharedString {
    format!("place:{}", path.display()).into()
}

fn volume_id(path: &std::path::Path) -> SharedString {
    format!("volume:{}", path.display()).into()
}

fn volume_label(v: &Volume) -> String {
    if !v.label.is_empty() {
        return v.label.clone();
    }
    if v.kind == VolumeKind::Root {
        return tr!("Computer").to_owned();
    }
    v.mount_point.file_name().map_or_else(|| v.mount_point.display().to_string(), |n| n.to_string_lossy().into_owned())
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, act, drop) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        let (menu, spring) = (cx.weak_entity(), cx.weak_entity());
        let (parent, index) = self.bookmark_slots();
        let drives = self.drives.clone();
        let tree = source_tree("places")
            .size_full()
            .nodes(self.nodes(cx))
            .actions([source_action(EJECT, icons::eject()).tooltip(tr!("Eject"))])
            .selected_opt(self.current.as_ref().and_then(|l| self.id_for(l)))
            .on_select(move |e: &SourceSelected, window, cx| {
                Self::activate(&drives, &e.id, window, cx);
                let found = open.update(cx, |this, _| (Self::location_of(&e.id), this.on_open.clone()));
                if let Some((Some(location), on_open)) = found {
                    on_open(location, window, cx);
                }
            })
            .context_menu(move |id, m, _, cx| {
                crate::presses::take_turn(cx);
                match menu.upgrade().and_then(|s| s.read(cx).menu_place(id, cx)) {
                    Some(place) => menus::sidebar(m, &place),
                    None => m,
                }
            })
            .on_middle_click(move |e: &nd::components::SourceMiddleClicked, window, cx| {
                if let Some(at) = Self::location_of(&e.id) {
                    cx.dispatch_action(window.id(), &OpenPlaceInNewTab(at));
                }
            })
            .on_action(move |e: &SourceActionClicked, _, cx| {
                if e.action.as_ref() == EJECT {
                    let _ = act.update(cx, |this, cx| this.eject(&e.id, cx));
                }
            })
            .accepts_drops([DRAG_FILES, DragItem::FILES])
            .drops_onto_rows()
            .refuses_drops(move |item, slot| {
                let Some(slot) = slot else { return true };
                match &slot.on {
                    Some(on) => {
                        Self::location_of(on).as_ref().and_then(Location::dir).is_none_or(|dir| refuses(item, dir))
                    }
                    None => slot.parent.as_deref() != parent || index.is_some_and(|i| i != slot.index),
                }
            })
            .on_drop_files(move |e, files, window, cx| {
                Self::dropped(drop.clone(), e, files, window, cx);
            })
            .on_spring_load(move |e: &SpringLoaded, window, cx| {
                let on = e.slot.as_ref().and_then(|s| s.on.clone());
                let on_open = spring.update(cx, |this, _| this.on_open.clone());
                if let Some((location, on_open)) = on.and_then(|id| Self::location_of(&id)).zip(on_open) {
                    on_open(location, window, cx);
                }
            });
        crate::root::history_pane(div().id("places-menu").size_full()).child(tree)
    }
}
