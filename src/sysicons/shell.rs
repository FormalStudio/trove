use super::*;

pub fn subject(path: &Path, kind: FileKind) -> PathBuf {
    if !matches!(kind, FileKind::Folder | FileKind::Executable)
        && let Some(ext) = path.extension()
    {
        return ext.to_ascii_lowercase().into();
    }
    path.to_owned()
}

pub fn theme() -> String {
    String::new()
}

pub fn symbol(_: &'static str, _: Icon) -> Option<Icon> {
    None
}

pub fn path_separator(_: u32) -> Option<ImageSource> {
    None
}

pub fn named(_: &Path, _: FileKind, _: u32, _: u32) -> Option<ImageSource> {
    None
}

pub fn loader(_: flume::Sender<()>) -> impl FnMut(&Path, &Key) -> Option<Picture> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let system = nd::system::system();
    let mut pictures = HashMap::new();
    move |path, key| {
        let side = [32, 64, 128, 256, 512].into_iter().find(|s| *s >= key.points * 2).unwrap_or(512);
        let png = system.shell().file_icon(path, side).ok()?;
        let mut hasher = DefaultHasher::new();
        png.hash(&mut hasher);
        let hash = hasher.finish();
        if pictures.len() >= CAPACITY {
            pictures.clear();
        }
        let source = pictures.entry(hash).or_insert_with(|| ImageSource::bytes(format!("sysicon-{hash:016x}"), png));
        Some(Picture::new(source.clone()))
    }
}
