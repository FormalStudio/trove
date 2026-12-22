//! File artwork is resolved on a worker. NativeDesktop shares image decodes by source.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use nd::components::{DecodeRequest, ImageFit, ImagePipeline};
use nd::platform::Feature;
use nd::prelude::*;
use trove_fs::FileKind;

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

    pub fn decoded(self, size: (f32, f32), window: &Window, cx: &mut App) -> Option<Self> {
        let Some(icons) = get(cx) else { return Some(self) };
        let request = DecodeRequest::at(self.source.clone(), size.0, size.1, window.scale_factor(), ImageFit::Contain);
        let pipeline = ImagePipeline::global();
        if pipeline.get(&request).is_some() {
            return Some(self);
        }
        if pipeline.failed(&request).is_none() {
            icons.update(cx, |icons, _| {
                if icons.decoding.insert(request.clone()) {
                    let done = icons.decoded.clone();
                    pipeline.load(request.clone(), move |_| {
                        let _ = done.send(request);
                    });
                }
            });
        }
        None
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
}

impl Key {
    fn new(path: &Path, kind: FileKind, points: f32, appearance: Appearance) -> Self {
        Self { path: platform::subject(path, kind), kind, points: points.ceil() as u32, appearance }
    }
}

type Drawn = (Key, Option<Picture>);

pub struct SysIcons {
    ask: flume::Sender<(Key, PathBuf)>,
    done: HashMap<Key, Option<Picture>>,
    asked: HashSet<Key>,
    decoding: HashSet<DecodeRequest>,
    decoded: flume::Sender<DecodeRequest>,
}

struct Shared(Entity<SysIcons>);

pub fn get(cx: &mut App) -> Option<Entity<SysIcons>> {
    if !nd::platform::has(Feature::FileIcons) || !crate::pump::live() {
        return None;
    }
    if let Some(shared) = cx.try_global::<Shared>() {
        return Some(shared.0.clone());
    }
    let entity = cx.new(|cx| {
        let (ask, asks) = flume::unbounded::<(Key, PathBuf)>();
        let (tx, rx) = flume::unbounded::<Drawn>();
        let mut load = platform::loader();
        let spawned = std::thread::Builder::new().name("trove-icons".into()).spawn(move || {
            for (key, path) in asks.iter() {
                let picture = load(&path, &key);
                if tx.send((key, picture)).is_err() {
                    break;
                }
            }
        });
        if let Err(e) = spawned {
            eprintln!("trove: no thread for file icons: {e}");
        }
        pump(rx, cx.weak_entity(), |icons: &mut SysIcons, batch, cx| {
            for (key, picture) in batch {
                icons.asked.remove(&key);
                icons.done.insert(key, picture);
            }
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
        SysIcons { ask, done: HashMap::new(), asked: HashSet::new(), decoding: HashSet::new(), decoded }
    });
    cx.set_global(Shared(entity.clone()));
    Some(entity)
}

pub fn icon(path: &Path, is_dir: bool, kind: FileKind, points: f32, window: &Window, cx: &mut App) -> Option<Picture> {
    let icons = get(cx)?;
    let kind = if is_dir { FileKind::Folder } else { kind };
    let key = Key::new(path, kind, points, Appearance::current(window));
    icons.update(cx, |icons, _| {
        if let Some(done) = icons.done.get(&key) {
            return done.clone();
        }
        if icons.asked.insert(key.clone()) {
            let _ = icons.ask.send((key, path.to_path_buf()));
        }
        None
    })
}
