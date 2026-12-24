//! File artwork is resolved on a worker. NativeDesktop shares image decodes by source.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use nd::components::{DecodeRequest, ImageFit, ImagePipeline};
use nd::platform::Feature;
use nd::prelude::*;
use trove_fs::{Change, EntryId, FileKind, IdSet};

use crate::pump::pump;

// nd-allow(cfg-target-os): only the Linux backend exports freedesktop icon lookup.
#[cfg_attr(target_os = "linux", path = "sysicons/linux.rs")]
#[cfg_attr(not(target_os = "linux"), path = "sysicons/shell.rs")]
mod platform;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Appearance {
    theme: String,
    scale: u32,
}

impl Appearance {
    fn current(window: &Window) -> Self {
        let scale = window.scale_factor().ceil().max(1.) as u32;
        let theme = if crate::pump::live() { platform::theme() } else { String::new() };
        Self { theme, scale }
    }

    pub fn changed(&mut self, window: &Window) -> bool {
        let next = Self::current(window);
        let changed = self.scale != 0 && *self != next;
        *self = next;
        changed
    }
}

/// What an icon is drawn for: the theme and scale of a window.
#[derive(Clone, Debug)]
pub struct Look {
    appearance: Appearance,
    scale: f32,
}

impl Look {
    pub fn of(window: &Window) -> Self {
        Self { appearance: Appearance::current(window), scale: window.scale_factor() }
    }
}

pub fn path_separator(window: &Window) -> Option<ImageSource> {
    platform::path_separator(window.scale_factor().ceil().max(1.) as u32)
}

pub fn named(path: &Path, kind: FileKind, size: u32, window: &Window) -> Option<ImageSource> {
    if !crate::pump::live() {
        return None;
    }
    platform::named(path, kind, size, window.scale_factor().ceil().max(1.) as u32)
}

#[derive(Clone)]
pub struct Picture {
    source: ImageSource,
    link: Option<ImageSource>,
    emblem: Option<ImageSource>,
}

impl Picture {
    pub fn new(source: ImageSource) -> Self {
        Self { source, link: None, emblem: None }
    }

    /// The picture without the badges on it.
    pub fn source(&self) -> ImageSource {
        self.source.clone()
    }

    pub fn with_thumbnail(mut self, source: ImageSource) -> Self {
        self.source = source;
        self
    }

    pub fn decoded(mut self, size: (f32, f32), window: &Window, cx: &mut App) -> Option<Self> {
        let Some(icons) = get(cx) else { return Some(self) };
        let scale = window.scale_factor();
        icons.update(cx, |icons, _| icons.decodes.ready(&mut self, size, scale).then_some(self))
    }

    pub fn draw(&self, width: f32, height: f32, alt: &str) -> AnyElement {
        let art = image(self.source.clone()).contain().w(px(width)).h(px(height)).alt(alt.to_owned());
        if self.link.is_none() && self.emblem.is_none() {
            return art.into_any_element();
        }
        let side = (width.min(height) / 2.).clamp(12., 32.);
        let badge =
            |source: &ImageSource| div().absolute().bottom_0().child(image(source.clone()).contain().size(px(side)));
        div()
            .relative()
            .w(px(width))
            .h(px(height))
            .child(art)
            .when_some(self.link.as_ref(), |d, link| d.child(badge(link).left_0()))
            .when_some(self.emblem.as_ref(), |d, emblem| d.child(badge(emblem).right_0()))
            .into_any_element()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    path: PathBuf,
    kind: FileKind,
    points: u32,
    appearance: Appearance,
    revision: u64,
}

impl Key {
    fn new(path: &Path, kind: FileKind, points: f32, appearance: Appearance) -> Self {
        Self { path: platform::subject(path, kind), kind, points: points.ceil() as u32, appearance, revision: 0 }
    }
}

const CAPACITY: usize = 4096;

#[derive(Default)]
struct Slot {
    request: u64,
    stale: bool,
    picture: Option<Picture>,
    replacement: Option<Picture>,
}

impl Slot {
    fn invalidate(&mut self) {
        self.stale = true;
        self.replacement = None;
    }
}

#[derive(Default)]
struct Cache {
    revision: u64,
    next: u64,
    entries: HashMap<Key, Slot>,
}

impl Cache {
    fn reset(&mut self) {
        self.revision += 1;
        self.entries = self
            .entries
            .drain()
            .map(|(mut key, mut slot)| {
                key.revision = self.revision;
                slot.invalidate();
                (key, slot)
            })
            .collect();
    }

    fn invalidate(&mut self, dir: &Path, changes: &[Change]) -> bool {
        let mut removed = IdSet::default();
        let mut stale = IdSet::default();
        for change in changes {
            match change {
                Change::Added(e) => stale.insert(e.id),
                Change::Updated(id, _) => stale.insert(*id),
                Change::Removed(id) => removed.insert(*id),
                Change::Renamed { from, to } => {
                    removed.insert(*from);
                    removed.insert(to.id)
                }
            };
        }
        let mut changed = false;
        self.entries.retain(|key, slot| {
            if key.path.parent() != Some(dir) {
                return true;
            }
            let Some(name) = key.path.file_name() else { return true };
            let id = EntryId::of(name);
            if removed.contains(&id) {
                changed = true;
                return false;
            }
            if stale.contains(&id) {
                slot.invalidate();
                changed = true;
            }
            true
        });
        changed
    }

    fn lookup(
        &mut self,
        mut key: Key,
        send: impl FnOnce(Key, u64) -> bool,
        ready: impl FnOnce(&mut Picture) -> bool,
    ) -> Option<Picture> {
        key.revision = self.revision;
        if let Some(slot) = self.entries.get_mut(&key) {
            if slot.stale {
                self.next += 1;
                if send(key, self.next) {
                    slot.request = self.next;
                    slot.stale = false;
                }
            }
            if slot.replacement.as_mut().is_some_and(ready) {
                slot.picture = slot.replacement.take();
            }
            return slot.picture.clone();
        }
        self.next += 1;
        if send(key.clone(), self.next) {
            if self.entries.len() >= CAPACITY {
                let cutoff = self.next - CAPACITY as u64 / 2;
                self.entries.retain(|_, slot| slot.request >= cutoff);
            }
            self.entries.insert(key, Slot { request: self.next, ..Slot::default() });
        }
        None
    }

    fn arrive(&mut self, key: Key, request: u64, picture: Option<Picture>) {
        if let Some(slot) = self.entries.get_mut(&key)
            && !slot.stale
            && slot.request == request
        {
            slot.replacement = picture;
        }
    }
}

pub struct SysIcons {
    ask: flume::Sender<(Key, u64, PathBuf)>,
    cache: Cache,
    decodes: Decodes,
}

struct Decodes {
    decoding: HashSet<DecodeRequest>,
    decoded: flume::Sender<DecodeRequest>,
}

impl Decodes {
    fn ready(&mut self, picture: &mut Picture, size: (f32, f32), scale: f32) -> bool {
        let mut ready =
            self.decode(DecodeRequest::at(picture.source.clone(), size.0, size.1, scale, ImageFit::Contain));
        let side = (size.0.min(size.1) / 2.).clamp(12., 32.);
        for badge in [&mut picture.link, &mut picture.emblem] {
            let Some(source) = badge else { continue };
            let request = DecodeRequest::at(source.clone(), side, side, scale, ImageFit::Contain);
            if ImagePipeline::global().failed(&request).is_some() {
                *badge = None;
            } else {
                ready &= self.decode(request);
            }
        }
        ready
    }

    fn decode(&mut self, request: DecodeRequest) -> bool {
        let pipeline = ImagePipeline::global();
        if pipeline.get(&request).is_some() {
            return true;
        }
        if pipeline.failed(&request).is_none() && self.decoding.insert(request.clone()) {
            let done = self.decoded.clone();
            pipeline.load(request.clone(), move |_| {
                let _ = done.send(request);
            });
        }
        false
    }
}

struct Shared(Entity<SysIcons>);

pub fn reload(cx: &mut App) {
    if let Some(icons) = get(cx) {
        icons.update(cx, |icons, cx| {
            icons.cache.reset();
            cx.notify();
        });
    }
}

pub fn changed(dir: &Path, changes: &[Change], cx: &mut App) {
    if let Some(icons) = get(cx) {
        icons.update(cx, |icons, cx| {
            if icons.cache.invalidate(dir, changes) {
                cx.notify();
            }
        });
    }
}

pub fn get(cx: &mut App) -> Option<Entity<SysIcons>> {
    if !nd::platform::has(Feature::FileIcons) || !crate::pump::live() {
        return None;
    }
    if let Some(shared) = cx.try_global::<Shared>() {
        return Some(shared.0.clone());
    }
    let entity = cx.new(|cx| {
        let (ask, asks) = flume::bounded::<(Key, u64, PathBuf)>(CAPACITY);
        let (tx, rx) = flume::unbounded();
        let (refresh, changes) = flume::bounded(1);
        let mut load = platform::loader(refresh);
        let spawned = std::thread::Builder::new().name("trove-icons".into()).spawn(move || {
            for (key, request, path) in asks.iter() {
                let picture = load(&path, &key);
                if tx.send((key, request, picture)).is_err() {
                    break;
                }
            }
        });
        if let Err(e) = spawned {
            eprintln!("trove: no thread for file icons: {e}");
        }
        pump(rx, cx.weak_entity(), |icons: &mut SysIcons, batch, cx| {
            for (key, request, picture) in batch {
                icons.cache.arrive(key, request, picture);
            }
            cx.notify();
            true
        });
        pump(changes, cx.weak_entity(), |icons: &mut SysIcons, _, cx| {
            icons.cache.reset();
            cx.notify();
            true
        });
        let (decoded, ready) = flume::unbounded();
        pump(ready, cx.weak_entity(), |icons: &mut SysIcons, batch, cx| {
            for request in batch {
                icons.decodes.decoding.remove(&request);
            }
            cx.notify();
            true
        });
        SysIcons { ask, cache: Cache::default(), decodes: Decodes { decoding: HashSet::new(), decoded } }
    });
    cx.set_global(Shared(entity.clone()));
    Some(entity)
}

pub fn icon(path: &Path, is_dir: bool, kind: FileKind, points: f32, window: &Window, cx: &mut App) -> Option<Picture> {
    icon_in(path, is_dir, kind, points, &Look::of(window), cx)
}

/// [`icon`] for a window that is elsewhere, by its look.
pub fn icon_in(path: &Path, is_dir: bool, kind: FileKind, points: f32, look: &Look, cx: &mut App) -> Option<Picture> {
    let icons = get(cx)?;
    let kind = if is_dir { FileKind::Folder } else { kind };
    let key = Key::new(path, kind, points, look.appearance.clone());
    icons.update(cx, |icons, _| {
        icons.cache.lookup(
            key,
            |key, request| icons.ask.try_send((key, request, path.to_owned())).is_ok(),
            |picture| icons.decodes.ready(picture, (points, points), look.scale),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(path: &str) -> Key {
        Key::new(Path::new(path), FileKind::Folder, 24., Appearance::default())
    }

    fn updated() -> Change {
        Change::Updated(
            EntryId::of("one"),
            trove_fs::Meta {
                size: 12,
                modified: None,
                created: None,
                accessed: None,
                mode: 0,
                uid: 0,
                gid: 0,
                kind: trove_fs::EntryKind::Dir,
                child_count: None,
            },
        )
    }

    fn source(cache: &mut Cache, ready: bool) -> Option<ImageSource> {
        cache.lookup(key("dir/one"), |_, _| true, |_| ready).map(|p| p.source)
    }

    fn loaded() -> Cache {
        let mut cache = Cache::default();
        assert_eq!(source(&mut cache, false), None);
        cache.arrive(key("dir/one"), cache.next, Some(Picture::new(ImageSource::path("old"))));
        assert_eq!(source(&mut cache, true), Some(ImageSource::path("old")));
        cache
    }

    #[test]
    fn updates_keep_the_old_picture_through_resolution_and_decode() {
        let mut cache = loaded();
        let old = Some(ImageSource::path("old"));
        assert!(cache.invalidate(Path::new("dir"), &[updated()]));
        assert_eq!(source(&mut cache, false), old);
        cache.arrive(key("dir/one"), cache.next, Some(Picture::new(ImageSource::path("new"))));
        assert_eq!(source(&mut cache, false), old);
        assert_eq!(source(&mut cache, true), Some(ImageSource::path("new")));
    }

    #[test]
    fn reset_retains_the_picture_and_retries_a_full_queue() {
        let mut cache = loaded();
        let folder = key("dir/one");
        cache.reset();
        let old = cache.lookup(folder.clone(), |_, _| false, |_| true);
        assert_eq!(old.map(|p| p.source), Some(ImageSource::path("old")));
        let mut sent = None;
        let old = cache.lookup(
            folder.clone(),
            |next, id| {
                sent = Some((next, id));
                true
            },
            |_| true,
        );
        assert_eq!(old.map(|p| p.source), Some(ImageSource::path("old")));
        let Some((next, id)) = sent else { panic!("refresh was not retried") };
        assert_ne!(next.revision, folder.revision);
        cache.arrive(next, id, Some(Picture::new(ImageSource::path("new"))));
        assert_eq!(source(&mut cache, false), Some(ImageSource::path("old")));
        assert_eq!(source(&mut cache, true), Some(ImageSource::path("new")));
    }

    #[test]
    fn a_late_result_cannot_replace_a_changed_folder() {
        let mut cache = loaded();
        let folder = key("dir/one");
        let old = Some(ImageSource::path("old"));
        cache.invalidate(Path::new("dir"), &[updated()]);
        assert_eq!(source(&mut cache, true), old);
        let first = cache.next;
        cache.invalidate(Path::new("dir"), &[updated()]);
        cache.arrive(folder.clone(), first, Some(Picture::new(ImageSource::path("late"))));
        assert_eq!(source(&mut cache, true), old);
        cache.arrive(folder.clone(), first, Some(Picture::new(ImageSource::path("late"))));
        assert_eq!(source(&mut cache, true), old);
        cache.arrive(folder.clone(), cache.next, Some(Picture::new(ImageSource::path("new"))));
        assert_eq!(source(&mut cache, true), Some(ImageSource::path("new")));
        cache.lookup(key("dir/two"), |_, _| true, |_| true);
        cache.invalidate(Path::new("dir"), &[Change::Removed(EntryId::of("one"))]);
        assert!(!cache.entries.contains_key(&folder));
        assert!(cache.entries.contains_key(&key("dir/two")));
    }

    #[test]
    fn the_cache_bounds_pending_and_finished_requests() {
        let mut cache = Cache::default();
        for i in 0..CAPACITY * 2 {
            let key = key(&i.to_string());
            cache.lookup(key.clone(), |_, _| true, |_| true);
            if i % 2 == 0 {
                cache.arrive(key, cache.next, None);
            }
            assert!(cache.entries.len() <= CAPACITY);
        }
        assert!(!cache.entries.contains_key(&key("0")));
    }
}
