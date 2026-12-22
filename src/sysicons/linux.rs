use std::hash::{DefaultHasher, Hash, Hasher};

use notify::{RecursiveMode, Watcher};

use super::*;

pub fn theme() -> String {
    nd::icons::theme_name()
}

pub fn subject(path: &Path, _: FileKind) -> PathBuf {
    path.to_owned()
}

#[derive(Default)]
struct Artwork {
    watcher: Option<notify::RecommendedWatcher>,
    sources: HashMap<PathBuf, ImageSource>,
    theme_roots: HashSet<PathBuf>,
}

impl Artwork {
    fn new(refresh: flume::Sender<()>) -> Self {
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if let Ok(event) = event
                && !event.kind.is_access()
            {
                let _ = refresh.try_send(());
            }
        })
        .ok();
        Self { watcher, ..Self::default() }
    }

    fn watch_theme(&mut self, path: &Path, theme: &str) {
        if let Some(watcher) = &mut self.watcher
            && let Some(root) = path.ancestors().find(|p| p.file_name().is_some_and(|name| name == theme))
            && self.theme_roots.insert(root.to_owned())
        {
            let _ = watcher.watch(root, RecursiveMode::NonRecursive);
        }
    }

    fn source(&mut self, path: PathBuf) -> Option<ImageSource> {
        if let Some(source) = self.sources.get(&path) {
            return Some(source.clone());
        }
        if let Some(watcher) = &mut self.watcher {
            let _ = watcher.watch(&path, RecursiveMode::NonRecursive);
        }
        // NativeDesktop keys path decodes by the filename, even after an in-place replacement.
        let bytes = std::fs::read(&path).ok()?;
        let mut hash = DefaultHasher::new();
        bytes.hash(&mut hash);
        let source = ImageSource::bytes(format!("sysicon-{:016x}", hash.finish()), bytes);
        self.sources.insert(path, source.clone());
        Some(source)
    }
}

pub fn loader(refresh: flume::Sender<()>) -> impl FnMut(&Path, &Key) -> Option<Picture> {
    let mut revision = None;
    let mut artwork = Artwork::default();
    move |path, key| {
        if revision != Some(key.revision) || artwork.sources.len() >= CAPACITY {
            artwork = Artwork::new(refresh.clone());
            revision = Some(key.revision);
        }
        load(path, key, &mut artwork)
    }
}

fn load(path: &Path, key: &Key, artwork: &mut Artwork) -> Option<Picture> {
    let (size, scale) = (key.points, key.appearance.scale);
    let Some(file) = nd::icons::file_icon(path, size, scale) else {
        return named(path, key.kind, size, scale).map(Picture::new);
    };
    artwork.watch_theme(&file.path, &key.appearance.theme);
    let badge = (size / 2).clamp(12, 32);
    let mut picture = Picture::new(artwork.source(file.path)?);
    picture.add_emblems(&file.emblems, |name| artwork.source(nd::icons::themed(name, badge, scale)?));
    Some(picture)
}

impl Picture {
    fn add_emblems(&mut self, names: &[String], mut resolve: impl FnMut(&str) -> Option<ImageSource>) {
        for name in names {
            let slot = if name == "emblem-symbolic-link" { &mut self.link } else { &mut self.emblem };
            if slot.is_none() {
                *slot = resolve(name);
            }
        }
    }
}

pub fn path_separator(scale: u32) -> Option<ImageSource> {
    nd::icons::themed("pan-end-symbolic", 16, scale).map(ImageSource::path)
}

pub fn named(path: &Path, kind: FileKind, size: u32, scale: u32) -> Option<ImageSource> {
    let name = match kind {
        FileKind::Folder => "folder",
        FileKind::Pdf => "application-pdf",
        FileKind::Image => "image-x-generic",
        FileKind::Video => "video-x-generic",
        FileKind::Audio => "audio-x-generic",
        FileKind::Text => "text-x-generic",
        FileKind::Code => "text-x-script",
        FileKind::Document => "x-office-document",
        FileKind::Spreadsheet => "x-office-spreadsheet",
        FileKind::Presentation => "x-office-presentation",
        FileKind::Archive => "package-x-generic",
        FileKind::DiskImage => "application-x-cd-image",
        FileKind::Font => "font-x-generic",
        FileKind::Executable => "application-x-executable",
        FileKind::Unknown => "unknown",
    };
    mime_guess::from_path(path)
        .first_raw()
        .filter(|_| kind != FileKind::Folder)
        .and_then(|mime| nd::icons::for_mime(mime, size, scale))
        .or_else(|| nd::icons::themed(name, size, scale))
        .map(ImageSource::path)
}

pub fn symbol(name: &'static str, fallback: Icon) -> Option<Icon> {
    if !crate::theme::adwaita() {
        return None;
    }
    let (key, bytes) = nd::icons::symbolic(fallback, Some(name), 16, 1)?;
    if let Some(icon) = Icon::from_name(&key) {
        return Some(icon);
    }
    let svg = std::str::from_utf8(&bytes).ok()?;
    if svg.contains("transform=") || svg.contains("stroke=") {
        return None;
    }
    // GNOME defaults to filled paths. The Lucide importer defaults to strokes.
    let sized;
    let svg = if svg.contains("viewBox=") {
        svg
    } else {
        let side = svg.split_once("width=\"")?.1.split('"').next()?.trim_end_matches("px").parse::<u32>().ok()?;
        sized = svg.replacen("width=", &format!("viewBox=\"0 0 {side} {side}\" width="), 1);
        &sized
    };
    let filled;
    let svg = if svg.contains("fill=") {
        svg
    } else {
        filled = svg.replace(" d=", " fill=\"currentColor\" d=");
        &filled
    };
    nd::icons::register(&key, svg, &[]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwriting_the_same_icon_wakes_the_cache_and_rekeys_the_decode() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("folder.png");
        std::fs::write(&path, b"before")?;
        let (tx, rx) = flume::bounded(1);
        let before = {
            let mut artwork = Artwork::new(tx);
            let before = artwork.source(path.clone());
            std::fs::write(&path, b"after")?;
            assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok());
            before
        };
        let after = Artwork::default().source(path);
        assert!(before.is_some() && after.is_some());
        assert_ne!(before, after);
        Ok(())
    }

    #[test]
    fn a_link_preserves_the_first_available_custom_emblem() {
        let mut picture = Picture::new(ImageSource::path("folder"));
        let names = ["missing", "favorite", "shared", "emblem-symbolic-link"].map(String::from);
        picture.add_emblems(&names, |name| (name != "missing").then(|| ImageSource::path(name)));
        assert_eq!(picture.emblem, Some(ImageSource::path("favorite")));
        assert_eq!(picture.link, Some(ImageSource::path("emblem-symbolic-link")));
    }

    #[test]
    fn file_cache_distinguishes_overrides_and_display_settings() {
        let key = |path: &str, theme: &str, scale, points| {
            Key::new(Path::new(path), FileKind::Image, points, Appearance { theme: theme.into(), scale })
        };
        let original = key("one.png", "Papirus", 1, 24.);
        assert_ne!(original, key("two.png", "Papirus", 1, 24.));
        assert_ne!(original, key("one.png", "Adwaita", 1, 24.));
        assert_ne!(original, key("one.png", "Papirus", 2, 24.));
        assert_ne!(original, key("one.png", "Papirus", 1, 48.));
    }
}
