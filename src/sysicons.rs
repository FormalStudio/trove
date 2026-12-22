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

pub fn symbol(name: &'static str, fallback: Icon) -> Icon {
    platform::symbol(name, fallback).unwrap_or(fallback)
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

    pub fn with_thumbnail(mut self, source: ImageSource) -> Self {
        self.source = source;
        self
    }

    pub fn decoded(mut self, size: (f32, f32), window: &Window, cx: &mut App) -> Option<Self> {
        let Some(icons) = get(cx) else { return Some(self) };
        let scale = window.scale_factor();
        icons.update(cx, |icons, _| {
            let ready = icons.ready(&self.source, size, scale);
            let side = (size.0.min(size.1) / 2.).clamp(12., 32.);
            self.link = self.link.filter(|s| icons.ready(s, (side, side), scale));
            self.emblem = self.emblem.filter(|s| icons.ready(s, (side, side), scale));
            ready.then_some(self)
        })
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

struct Slot {
    request: u64,
    picture: Option<Picture>,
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
        self.entries.clear();
    }

    fn invalidate(&mut self, dir: &Path, changes: &[Change]) {
        let mut ids = IdSet::default();
        for change in changes {
            match change {
                Change::Added(e) => ids.insert(e.id),
                Change::Removed(id) | Change::Updated(id, _) => ids.insert(*id),
                Change::Renamed { from, to } => {
                    ids.insert(*from);
                    ids.insert(to.id)
                }
            };
        }
        self.entries.retain(|key, _| {
            key.path.parent() != Some(dir) || key.path.file_name().is_none_or(|name| !ids.contains(&EntryId::of(name)))
        });
    }

    fn lookup(&mut self, mut key: Key, send: impl FnOnce(Key, u64) -> bool) -> Option<Picture> {
        key.revision = self.revision;
        if let Some(slot) = self.entries.get(&key) {
            return slot.picture.clone();
        }
        self.next += 1;
        if send(key.clone(), self.next) {
            if self.entries.len() >= CAPACITY {
                let cutoff = self.next - CAPACITY as u64 / 2;
                self.entries.retain(|_, slot| slot.request >= cutoff);
            }
            self.entries.insert(key, Slot { request: self.next, picture: None });
        }
        None
    }

    fn arrive(&mut self, key: Key, request: u64, picture: Option<Picture>) {
        if let Some(slot) = self.entries.get_mut(&key)
            && slot.request == request
        {
            slot.picture = picture;
        }
    }
}

pub struct SysIcons {
    ask: flume::Sender<(Key, u64, PathBuf)>,
    cache: Cache,
    decoding: HashSet<DecodeRequest>,
    decoded: flume::Sender<DecodeRequest>,
}

impl SysIcons {
    fn ready(&mut self, source: &ImageSource, size: (f32, f32), scale: f32) -> bool {
        let request = DecodeRequest::at(source.clone(), size.0, size.1, scale, ImageFit::Contain);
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
            let count = icons.cache.entries.len();
            icons.cache.invalidate(dir, changes);
            if icons.cache.entries.len() != count {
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
                icons.decoding.remove(&request);
            }
            cx.notify();
            true
        });
        SysIcons { ask, cache: Cache::default(), decoding: HashSet::new(), decoded }
    });
    cx.set_global(Shared(entity.clone()));
    Some(entity)
}

pub fn icon(path: &Path, is_dir: bool, kind: FileKind, points: f32, window: &Window, cx: &mut App) -> Option<Picture> {
    let icons = get(cx)?;
    let kind = if is_dir { FileKind::Folder } else { kind };
    let key = Key::new(path, kind, points, Appearance::current(window));
    icons.update(cx, |icons, _| {
        icons.cache.lookup(key, |key, request| icons.ask.try_send((key, request, path.to_owned())).is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(path: &str) -> Key {
        Key::new(Path::new(path), FileKind::Folder, 24., Appearance::default())
    }

    #[test]
    fn a_late_result_cannot_replace_a_changed_folder() {
        let mut cache = Cache::default();
        let folder = key("dir/one");
        cache.lookup(folder.clone(), |_, _| true);
        let first = cache.next;
        cache.lookup(key("dir/two"), |_, _| true);
        cache.invalidate(Path::new("dir"), &[Change::Removed(EntryId::of("one"))]);
        assert!(cache.entries.contains_key(&key("dir/two")));
        cache.lookup(folder.clone(), |_, _| true);
        cache.arrive(folder.clone(), first, Some(Picture::new(ImageSource::path("old"))));
        assert!(cache.lookup(folder.clone(), |_, _| unreachable!()).is_none());
        cache.arrive(folder.clone(), cache.next, Some(Picture::new(ImageSource::path("new"))));
        assert!(cache.lookup(folder.clone(), |_, _| unreachable!()).is_some());
        cache.reset();
        cache.lookup(folder.clone(), |next, _| {
            assert_ne!(next.revision, folder.revision);
            true
        });
    }

    #[test]
    fn the_cache_bounds_pending_and_finished_requests() {
        let mut cache = Cache::default();
        for i in 0..CAPACITY * 2 {
            let key = key(&i.to_string());
            cache.lookup(key.clone(), |_, _| true);
            if i % 2 == 0 {
                cache.arrive(key, cache.next, None);
            }
            assert!(cache.entries.len() <= CAPACITY);
        }
        assert!(!cache.entries.contains_key(&key("0")));
    }
}
