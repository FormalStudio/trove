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

pub fn path_separator(_: u32) -> Option<ImageSource> {
    None
}

pub fn named(_: &Path, _: FileKind, _: u32, _: u32) -> Option<ImageSource> {
    None
}

/// Something empty on the disk that looks like `path` in an archive: the system draws icons only of
/// what is there.
fn like(path: &Path, kind: FileKind) -> std::io::Result<PathBuf> {
    let dir = crate::archives::room()?.join("like");
    std::fs::create_dir_all(&dir)?;
    if kind == FileKind::Folder {
        return Ok(dir);
    }
    let file = dir.join(Path::new("file").with_extension(path.extension().unwrap_or_default()));
    std::fs::File::options().create(true).append(true).open(&file)?;
    Ok(file)
}

pub fn loader(_: flume::Sender<()>) -> impl FnMut(&Path, &Key) -> Option<Picture> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let system = nd::system::system();
    let mut pictures = HashMap::new();
    move |path, key| {
        let like = if trove_ops::browse::is_inside(path) { Some(like(path, key.kind).ok()?) } else { None };
        let path = like.as_deref().unwrap_or(path);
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
