use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::hash::{BuildHasher, BuildHasherDefault, Hasher, RandomState};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;
use trove_i18n::tr_mark;

/// Key for one name inside one directory: the list's row key. A hash of the name's bytes, so it
/// survives re-listing and re-sorting, keyed per process so names cannot be crafted to collide.
/// Never persist one: the next run hashes with another key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(pub u64);

static ID_KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);

impl EntryId {
    pub fn of(name: impl AsRef<OsStr>) -> Self {
        Self(ID_KEY.hash_one(name.as_ref().as_encoded_bytes()))
    }
}

/// Hashes an [`EntryId`], which is already a keyed hash of the name, with one mixing step instead
/// of SipHash: a 100k-entry folder rebuilds its maps on every sort and filter.
#[derive(Clone, Copy, Default)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        // splitmix64's finaliser, so the low bits a table indexes by depend on every bit.
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 ^= n;
    }
}

pub type IdMap<V> = HashMap<EntryId, V, BuildHasherDefault<IdHasher>>;
pub type IdSet = HashSet<EntryId, BuildHasherDefault<IdHasher>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    Dir,
    File,
    /// A symlink; `to_dir` once its target has been stat'd and is a directory.
    Symlink {
        to_dir: bool,
        broken: bool,
    },
    Other,
}

impl EntryKind {
    pub fn is_dir(self) -> bool {
        matches!(self, Self::Dir | Self::Symlink { to_dir: true, .. })
    }
}

/// Metadata that needs a stat. Absent until the listing's second phase reaches the entry, which
/// on a slow network mount can be well after the name is on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    /// st_mode permission bits.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub kind: EntryKind,
    /// Number of entries, for a directory whose listing has been counted. Never computed by stat.
    pub child_count: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: EntryId,
    /// The name for display, lossy where the bytes on disk are not UTF-8.
    pub name: Arc<str>,
    /// The bytes on disk, kept only when `name` lost some.
    pub raw_name: Option<Arc<OsStr>>,
    /// From the directory entry's d_type, so known before any stat.
    pub kind: EntryKind,
    pub file_kind: FileKind,
    pub hidden: bool,
    pub meta: Option<Meta>,
    /// [`natural_key`] of the name, made with the entry (on the listing's thread), so a sort
    /// compares bytes.
    pub sort_key: Box<[u8]>,
}

impl Entry {
    pub fn new(raw: impl AsRef<OsStr>, kind: EntryKind) -> Self {
        let raw = raw.as_ref();
        let lossy = raw.to_string_lossy();
        let raw_name = matches!(lossy, Cow::Owned(_)).then(|| Arc::from(raw));
        let name = &*lossy;
        Self {
            id: EntryId::of(raw),
            name: Arc::from(name),
            raw_name,
            kind,
            file_kind: if kind.is_dir() { FileKind::Folder } else { FileKind::from_name(name) },
            hidden: name.starts_with('.') || name.ends_with('~'),
            meta: None,
            sort_key: natural_key(name),
        }
    }

    /// The name as it is on disk, for building paths.
    pub fn raw_name(&self) -> &OsStr {
        self.raw_name.as_deref().unwrap_or_else(|| OsStr::new(&*self.name))
    }

    pub fn is_dir(&self) -> bool {
        self.meta.as_ref().map_or(self.kind, |m| m.kind).is_dir()
    }

    pub fn set_meta(&mut self, meta: Meta) {
        if self.is_dir() != meta.kind.is_dir() {
            self.file_kind = if meta.kind.is_dir() { FileKind::Folder } else { FileKind::from_name(&self.name) };
        }
        self.meta = Some(meta);
    }

    pub fn path_in(&self, dir: &Path) -> PathBuf {
        dir.join(self.raw_name())
    }

    /// Lowercased extension without the dot, empty for none or for a dotfile like `.bashrc`.
    pub fn extension(&self) -> &str {
        extension_of(&self.name)
    }
}

pub fn extension_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(0) | None => "",
        Some(i) => &name[i + 1..],
    }
}

/// What a file is, from its name alone: no content sniffing, so it costs nothing per row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    Folder,
    Image,
    Video,
    Audio,
    Text,
    Code,
    Pdf,
    Document,
    Spreadsheet,
    Presentation,
    Archive,
    DiskImage,
    Font,
    Executable,
    Unknown,
}

impl FileKind {
    pub fn from_name(name: &str) -> Self {
        let ext = extension_of(name).to_ascii_lowercase();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "svg" | "ico" | "avif"
            | "heic" | "heif" | "jxl" | "qoi" | "tga" | "psd" | "xcf" | "raw" | "cr2" | "nef" | "arw"
            | "dng" => Self::Image,
            "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "wmv" | "flv" | "mpg" | "mpeg" | "ogv"
            | "3gp" => Self::Video,
            "mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" | "aac" | "wma" | "aiff" | "alac" | "mka" => {
                Self::Audio
            }
            "txt" | "md" | "markdown" | "rst" | "log" | "csv" | "tsv" | "org" | "nfo" | "srt" | "vtt" => {
                Self::Text
            }
            "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "cxx" | "py" | "js" | "mjs" | "cjs" | "jsx"
            | "tsx" | "go" | "java" | "kt" | "swift" | "rb" | "php" | "lua" | "sh" | "bash" | "zsh"
            | "fish" | "nix" | "star" | "toml" | "yaml" | "yml" | "json" | "jsonc" | "xml" | "html"
            | "htm" | "css" | "scss" | "sql" | "zig" | "hs" | "ml" | "ex" | "exs" | "erl" | "cs"
            | "dart" | "vue" | "svelte" | "astro" | "ini" | "conf" | "cfg" | "desktop" | "service"
            | "diff" | "patch" | "cmake" | "mk" | "gradle" | "tf" | "proto" | "graphql" | "el"
            | "vim" | "ps1" | "bat" | "r" | "jl" | "scala" | "clj" | "lock"
            // TypeScript, not MPEG transport stream: by far the likelier `.ts` in a home directory.
            | "ts" => Self::Code,
            "pdf" => Self::Pdf,
            "doc" | "docx" | "odt" | "rtf" | "pages" | "epub" | "tex" => Self::Document,
            "xls" | "xlsx" | "ods" | "numbers" => Self::Spreadsheet,
            "ppt" | "pptx" | "odp" | "key" => Self::Presentation,
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" | "lz" | "lzma" | "cab"
            | "deb" | "rpm" | "apk" | "jar" | "whl" | "crate" => Self::Archive,
            "iso" | "img" | "dmg" | "qcow2" | "vdi" | "vmdk" | "raw.xz" => Self::DiskImage,
            "ttf" | "otf" | "woff" | "woff2" | "pcf" | "bdf" => Self::Font,
            "appimage" | "exe" | "msi" | "bin" | "run" | "flatpakref" => Self::Executable,
            _ => match name {
                "Makefile" | "Dockerfile" | "Justfile" | "justfile" | "Containerfile" | "PKGBUILD"
                | "CMakeLists.txt" | "Cargo.lock" | "flake.lock" => Self::Code,
                "README" | "LICENSE" | "COPYING" | "AUTHORS" | "CHANGELOG" | "TODO" => Self::Text,
                _ => Self::Unknown,
            },
        }
    }

    /// The Kind column's words.
    pub fn label(self) -> &'static str {
        trove_i18n::text(self.name())
    }

    /// The label in English: what kinds sort and group by.
    pub fn name(self) -> &'static str {
        match self {
            Self::Folder => tr_mark!("Folder"),
            Self::Image => tr_mark!("Image"),
            Self::Video => tr_mark!("Video"),
            Self::Audio => tr_mark!("Audio"),
            Self::Text => tr_mark!("Text"),
            Self::Code => tr_mark!("Source code"),
            Self::Pdf => tr_mark!("PDF document"),
            Self::Document => tr_mark!("Document"),
            Self::Spreadsheet => tr_mark!("Spreadsheet"),
            Self::Presentation => tr_mark!("Presentation"),
            Self::Archive => tr_mark!("Archive"),
            Self::DiskImage => tr_mark!("Disk image"),
            Self::Font => tr_mark!("Font"),
            Self::Executable => tr_mark!("Application"),
            Self::Unknown => tr_mark!("Document"),
        }
    }
}

/// Finder's ordering: case-insensitive, and runs of digits compared as numbers, so `file2` sorts
/// before `file10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let da = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let db = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (na, nb) = (trim_zeros(&a[..da]), trim_zeros(&b[..db]));
                let ord = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb)).then_with(|| da.cmp(&db));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[da..];
                b = &b[db..];
            }
            (Some(_), Some(_)) => {
                let ca = next_char(a);
                let cb = next_char(b);
                let ord = fold(ca.0).cmp(&fold(cb.0));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[ca.1..];
                b = &b[cb.1..];
            }
        }
    }
}

/// Bytes that compare as [`natural_cmp`] compares the names. A run of digits becomes `0`, its
/// length without leading zeros, those digits and its full length; any other character its
/// folded UTF-8. `0` orders against every non-digit as the digit it stands for would, and no
/// non-digit encodes to it, so two keys stay aligned run by run. A length takes one byte: a
/// file name holds at most 255.
pub fn natural_key(name: &str) -> Box<[u8]> {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 4);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let run = &bytes[start..i];
            let n = trim_zeros(run);
            out.push(b'0');
            out.push(u8::try_from(n.len()).unwrap_or(u8::MAX));
            out.extend_from_slice(n);
            out.push(u8::try_from(run.len()).unwrap_or(u8::MAX));
        } else {
            let c = name[i..].chars().next().unwrap_or('\u{fffd}');
            let mut buf = [0; 4];
            out.extend_from_slice(fold(c).encode_utf8(&mut buf).as_bytes());
            i += c.len_utf8();
        }
    }
    out.into_boxed_slice()
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let n = d.iter().take_while(|c| **c == b'0').count();
    &d[n.min(d.len().saturating_sub(1))..]
}

fn next_char(s: &[u8]) -> (char, usize) {
    let len = match s[0] {
        b if b < 0x80 => 1,
        b if b >> 5 == 0b110 => 2,
        b if b >> 4 == 0b1110 => 3,
        _ => 4,
    }
    .min(s.len());
    let c = std::str::from_utf8(&s[..len]).ok().and_then(|t| t.chars().next()).unwrap_or('\u{fffd}');
    (c, len)
}

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum SortKey {
    #[default]
    Name,
    Size,
    Kind,
    Modified,
    Created,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SortOrder {
    pub key: SortKey,
    pub ascending: bool,
    pub folders_first: bool,
}

impl Default for SortOrder {
    fn default() -> Self {
        Self { key: SortKey::Name, ascending: true, folders_first: true }
    }
}

/// Sorts in place, as [`compare_entries`] orders.
pub fn sort_entries(entries: &mut [Entry], order: SortOrder) {
    entries.sort_by(|a, b| compare_entries(a, b, order));
}

/// Entries whose metadata has not arrived sort as size 0 and no date, then by name, so the order
/// is total and stable while stats stream in.
pub fn compare_entries(a: &Entry, b: &Entry, order: SortOrder) -> Ordering {
    if order.folders_first {
        let d = b.is_dir().cmp(&a.is_dir());
        if d != Ordering::Equal {
            return d;
        }
    }
    let by_key = match order.key {
        SortKey::Name => Ordering::Equal,
        SortKey::Size => size_of(a).cmp(&size_of(b)),
        SortKey::Kind => a.file_kind.name().cmp(b.file_kind.name()).then_with(|| a.extension().cmp(b.extension())),
        SortKey::Modified => meta_time(a, |m| m.modified).cmp(&meta_time(b, |m| m.modified)),
        SortKey::Created => meta_time(a, |m| m.created).cmp(&meta_time(b, |m| m.created)),
    };
    let ord = by_key.then_with(|| a.sort_key.cmp(&b.sort_key)).then_with(|| a.name.cmp(&b.name));
    if order.ascending { ord } else { ord.reverse() }
}

fn size_of(e: &Entry) -> u64 {
    e.meta.as_ref().map_or(0, |m| if m.kind.is_dir() { u64::from(m.child_count.unwrap_or(0)) } else { m.size })
}

fn meta_time(e: &Entry, f: impl Fn(&Meta) -> Option<SystemTime>) -> Option<SystemTime> {
    e.meta.as_ref().and_then(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_key_orders_as_natural_cmp() {
        let parts =
            ["a", "B", "b", "0", "00", "1", "01", "2", "10", "007", "99", "x", "Z", " ", ".", "-", "é", "É", "ß", "_"];
        let mut names = Vec::new();
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..4000 {
            let mut name = String::new();
            for _ in 0..(seed % 5 + 1) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                name.push_str(parts[(seed % parts.len() as u64) as usize]);
            }
            names.push(name);
        }
        for a in &names[..400] {
            for b in &names {
                assert_eq!(natural_key(a).cmp(&natural_key(b)), natural_cmp(a, b), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["file10", "File2", "file1", "file02", "apple", "Banana"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["apple", "Banana", "file1", "File2", "file02", "file10"]);
    }

    #[test]
    fn kinds() {
        assert_eq!(FileKind::from_name("photo.JPG"), FileKind::Image);
        assert_eq!(FileKind::from_name(".bashrc"), FileKind::Unknown);
        assert_eq!(FileKind::from_name("main.ts"), FileKind::Code);
        assert_eq!(FileKind::from_name("Makefile"), FileKind::Code);
        assert_eq!(extension_of("archive.tar.gz"), "gz");
    }
}
