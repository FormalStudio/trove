//! Reads what an archive holds, one record at a time, in the order it is stored.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use trove_i18n::{tr, tr_mark};

use flate2::read::MultiGzDecoder;

use crate::archive::find_in_path;
use crate::sys;

pub(crate) const BROKEN: &str = tr_mark!("The archive is damaged");
pub(crate) const LOCKED: &str = tr_mark!("The archive is locked with a password");
/// More than this is no archive anyone looks through, and each name costs memory.
const MOST: u32 = 5_000_000;
/// The longest path, in bytes and in folders, that an entry can have.
const LONGEST: usize = 4096;
const DEEPEST: usize = 256;
/// The most that names too long for an entry's own header may take, before each entry.
const LONG_NAMES: u64 = 1 << 20;
pub(crate) const TOO_MANY: &str = tr_mark!("The archive holds too many files to show");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Zip,
    Tar,
    Gzip,
    /// A tar packed by the tool of this name.
    Packed(&'static str),
    SevenZip,
}

impl Format {
    pub fn of(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        let ends = |suffixes: &[&str]| suffixes.iter().any(|s| lower.len() > s.len() && lower.ends_with(s));
        Some(match () {
            () if ends(&[".zip"]) => Self::Zip,
            () if ends(&[".tar"]) => Self::Tar,
            () if ends(&[".tar.gz", ".tgz"]) => Self::Gzip,
            () if ends(&[".tar.xz", ".txz"]) => Self::Packed("xz"),
            () if ends(&[".tar.zst"]) => Self::Packed("zstd"),
            () if ends(&[".tar.bz2", ".tbz2"]) => Self::Packed("bzip2"),
            () if ends(&[".7z"]) => Self::SevenZip,
            () => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Dir,
    File,
    Symlink,
    /// Another name for the file at this path.
    Hardlink(PathBuf),
}

#[derive(Clone, Debug)]
pub(crate) struct Record {
    pub path: PathBuf,
    pub kind: Kind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mode: Option<u32>,
    /// Its number in the archive, counting the ones left out too.
    pub nth: u32,
}

/// Asked between reads; false ends the reading with an error.
pub(crate) type Alive = Arc<dyn Fn() -> bool + Send + Sync>;

/// Hands every record of `archive` to `each`.
pub(crate) fn records(
    archive: &Path,
    format: Format,
    alive: &Alive,
    each: &mut dyn FnMut(Record),
) -> Result<(), String> {
    match format {
        Format::Zip => zip_records(archive, alive, each),
        Format::SevenZip => listed_by_bsdtar(archive, alive, each),
        _ => stream(archive, format, alive, &mut |record, _| {
            each(record);
            Ok(true)
        }),
    }
}

/// `path` as an archive names it, from the archive's own top: no root, no `.`, and nothing for
/// one that climbs out with `..` or is longer than any disk takes.
pub(crate) fn clean(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().len() > LONGEST || path.components().nth(DEEPEST).is_some() {
        return None;
    }
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            // On Windows `a:b` is a stream of the file `a`, such as the one that marks a download.
            Component::Normal(name) if cfg!(windows) && name.to_string_lossy().contains(sys::bad_name_char) => {
                return None;
            }
            Component::Normal(name) => out.push(name),
            Component::ParentDir => return None,
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

pub(crate) fn io_text(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => tr!("The archive is gone").to_owned(),
        io::ErrorKind::PermissionDenied => tr!("You cannot read this archive").to_owned(),
        _ => e.to_string(),
    }
}

// Tar, and 7z turned into tar.

type Each<'a> = &'a mut dyn FnMut(Record, &mut dyn Read) -> Result<bool, String>;

/// Hands over every record with its contents, until `each` says it has enough.
pub(crate) fn stream(archive: &Path, format: Format, alive: &Alive, each: Each<'_>) -> Result<(), String> {
    let file = || File::open(archive).map_err(|e| io_text(&e));
    match format {
        Format::Tar => {
            let input = Watched::new(BufReader::new(file()?), alive);
            let left = input.left.clone();
            let mut tar = tar::Archive::new(input);
            walk(tar.entries_with_seek().map_err(|_| BROKEN)?, &left, each).map(|_| ())
        }
        Format::Gzip => {
            let input = Watched::new(MultiGzDecoder::new(BufReader::new(file()?)), alive);
            let left = input.left.clone();
            walk(tar::Archive::new(input).entries().map_err(|_| BROKEN)?, &left, each).map(|_| ())
        }
        Format::Zip => Err(BROKEN.to_owned()),
        Format::Packed(_) | Format::SevenZip => {
            file()?;
            let mut piped = Piped::start(unpacker(archive, format, alive)?)?;
            let input = Watched::new(&mut piped, alive);
            let left = input.left.clone();
            let walked = walk(tar::Archive::new(input).entries().map_err(|_| BROKEN)?, &left, each);
            match walked {
                Ok(false) => Ok(()),
                // Read to the end, so that the tool can say how it went.
                Ok(true) => piped.end(alive),
                Err(why) if why == BROKEN => Err(piped.end(alive).err().unwrap_or(why)),
                Err(why) => Err(why),
            }
        }
    }
}

/// The command that writes `archive` out as a plain tar.
fn unpacker(archive: &Path, format: Format, alive: &Alive) -> Result<Command, String> {
    if let Format::Packed(tool) = format
        && let Some(found) = find_in_path(tool)
    {
        let mut cmd = Command::new(found);
        cmd.args(["-dc", "--"]).arg(archive);
        return Ok(cmd);
    }
    let bsdtar = bsdtar_for(archive, format, alive)?;
    let mut source = std::ffi::OsString::from("@");
    source.push(archive);
    let mut cmd = Command::new(bsdtar);
    cmd.args(["-cf", "-", "--format=pax"]).arg(source);
    Ok(cmd)
}

/// bsdtar, unless `archive` is an mtree list under another name: bsdtar fills the entries of one
/// with files of this computer that the list names.
fn bsdtar_for(archive: &Path, format: Format, alive: &Alive) -> Result<PathBuf, String> {
    const SAID_MOST: u64 = 1 << 20;
    let bsdtar = find_in_path("bsdtar").ok_or_else(|| missing(format))?;
    let mut cmd = Command::new(&bsdtar);
    // Ends after the first entry, with a line that names the format.
    cmd.arg("-tvvvqf").arg(archive).arg("*");
    let mut piped = Piped::start(cmd)?;
    let mut said = Vec::new();
    let input = Watched::new(&mut piped, alive);
    let read = input.take(SAID_MOST).read_to_end(&mut said).map_err(|_| BROKEN)?;
    let last = said.trim_ascii_end().rsplit(|b| *b == b'\n').next().unwrap_or_default();
    if read as u64 == SAID_MOST || last.starts_with(b"Archive Format: mtree") {
        return Err(BROKEN.to_owned());
    }
    Ok(bsdtar)
}

fn missing(format: Format) -> String {
    let tool = if let Format::Packed(tool) = format { tool } else { "bsdtar" };
    tr!("Opening this archive needs {tool}", tool = tool)
}

/// False when `each` had enough. `left` is how much of the input may still be read.
fn walk<R: Read>(entries: tar::Entries<'_, R>, left: &Cell<u64>, each: Each<'_>) -> Result<bool, String> {
    // The tar crate keeps a long name in memory whole, and one packed small can be endless.
    left.set(LONG_NAMES);
    for (nth, entry) in (0u32..).zip(entries) {
        left.set(u64::MAX);
        if nth >= MOST {
            return Err(TOO_MANY.to_owned());
        }
        let mut entry = entry.map_err(|_| BROKEN)?;
        let header = entry.header();
        let kind = header.entry_type();
        // A sparse file is larger than what is stored of it.
        let stored = if kind.is_gnu_sparse() { header.entry_size().map_err(|_| BROKEN)? } else { entry.size() };
        let sizes = |e: tar::PaxExtensions<'_>| e.flatten().any(|e| e.key_bytes() == b"size");
        if kind.is_gnu_sparse() && entry.pax_extensions().map_err(|_| BROKEN)?.is_some_and(sizes) {
            // Two sizes, which no program writes.
            return Err(BROKEN.to_owned());
        }
        let header = entry.header();
        left.set(stored.saturating_add(LONG_NAMES));
        let named = |path: io::Result<Option<std::borrow::Cow<'_, Path>>>| path.ok().flatten().and_then(|p| clean(&p));
        let kind = if kind.is_dir() {
            Kind::Dir
        } else if kind.is_symlink() {
            Kind::Symlink
        } else if kind.is_hard_link() {
            let Some(target) = named(entry.link_name()) else { continue };
            Kind::Hardlink(target)
        } else if kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse() {
            Kind::File
        } else {
            continue;
        };
        let Some(path) = named(entry.path().map(Some)) else { continue };
        let modified = header.mtime().ok().and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)));
        let size = if kind == Kind::File { entry.size() } else { 0 };
        let record = Record { path, size, modified, mode: header.mode().ok(), nth, kind };
        left.set(u64::MAX);
        let more = if record.kind == Kind::Symlink {
            let target = entry.link_name_bytes().map(|b| b.into_owned()).unwrap_or_default();
            each(record, &mut target.as_slice())?
        } else {
            each(record, &mut entry)?
        };
        if !more {
            return Ok(false);
        }
        // The next one is found past the rest of this one.
        left.set(stored.saturating_sub(u64::MAX - left.get()).saturating_add(LONG_NAMES));
    }
    Ok(true)
}

struct Watched<R> {
    inner: R,
    alive: Alive,
    left: Rc<Cell<u64>>,
}

impl<R> Watched<R> {
    fn new(inner: R, alive: &Alive) -> Self {
        Self { inner, alive: alive.clone(), left: Rc::new(Cell::new(u64::MAX)) }
    }
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !(self.alive)() {
            // Not `Interrupted`, which readers take as a reason to try again.
            return Err(io::Error::other("stopped"));
        }
        let n = self.inner.read(buf)?;
        let left = self.left.get().checked_sub(n as u64).ok_or_else(|| io::Error::other("a name without end"))?;
        self.left.set(left);
        Ok(n)
    }
}

impl<R: Seek> Seek for Watched<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.inner.seek(to)
    }
}

/// A running tool's output. Dropping it ends the tool.
struct Piped {
    child: Child,
    out: ChildStdout,
    said: Option<JoinHandle<String>>,
}

impl Piped {
    fn start(mut cmd: Command) -> Result<Self, String> {
        // Names that are not ASCII need a UTF-8 locale, which an app started from the desktop
        // may not have.
        cmd.env("LC_ALL", if cfg!(target_os = "macos") { "en_US.UTF-8" } else { "C.UTF-8" });
        sys::no_console(&mut cmd);
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let (Some(out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(BROKEN.to_owned());
        };
        // Drained as it runs: a full pipe would stop the tool.
        let said = std::thread::spawn(move || {
            let mut first = Vec::new();
            let _ = err.by_ref().take(4096).read_to_end(&mut first);
            let _ = io::copy(&mut err, &mut io::sink());
            String::from_utf8_lossy(&first).to_lowercase()
        });
        Ok(Self { child, out, said: Some(said) })
    }

    /// How the tool ended, once its output has. Without anyone waiting it is left to be ended.
    fn end(&mut self, alive: &Alive) -> Result<(), String> {
        // It can still be writing after an error in what it wrote.
        let mut rest = Watched::new(&mut self.out, alive);
        io::copy(&mut rest, &mut io::sink()).map_err(|_| BROKEN)?;
        let status = self.child.wait().map_err(|e| e.to_string())?;
        let said = self.said.take().and_then(|t| t.join().ok()).unwrap_or_default();
        if status.success() {
            Ok(())
        } else if said.contains("encrypt") || said.contains("passphrase") || said.contains("password") {
            Err(LOCKED.to_owned())
        } else {
            Err(BROKEN.to_owned())
        }
    }
}

impl Read for &mut Piped {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.out.read(buf)
    }
}

impl Drop for Piped {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// 7z: its names are at the end of the file, and bsdtar lists them without unpacking anything.

fn listed_by_bsdtar(archive: &Path, alive: &Alive, each: &mut dyn FnMut(Record)) -> Result<(), String> {
    File::open(archive).map_err(|e| io_text(&e))?;
    let bsdtar = bsdtar_for(archive, Format::SevenZip, alive)?;
    let mut cmd = Command::new(bsdtar);
    cmd.env("TZ", "UTC").arg("-tvf").arg(archive);
    let mut piped = Piped::start(cmd)?;
    let mut lines = BufReader::new(Watched::new(&mut piped, alive));
    let mut line = Vec::new();
    let now = SystemTime::now();
    for nth in 0u32.. {
        if nth >= MOST {
            return Err(TOO_MANY.to_owned());
        }
        line.clear();
        if lines.read_until(b'\n', &mut line).map_err(|_| BROKEN)? == 0 {
            break;
        }
        if let Some(record) = verbose_line(line.trim_ascii_end(), nth, now) {
            each(record);
        }
    }
    drop(lines);
    piped.end(alive)
}

/// `-rw-r--r--  0 user group  123 Jan  1 12:00 name`, or the year in place of the time.
fn verbose_line(line: &[u8], nth: u32, now: SystemTime) -> Option<Record> {
    let mut rest = line;
    let mut word = || {
        rest = rest.trim_ascii_start();
        let end = rest.iter().position(|b| *b == b' ')?;
        let (word, after) = rest.split_at(end);
        rest = after;
        std::str::from_utf8(word).ok()
    };
    let perms = word()?;
    let (_, _, _) = (word()?, word()?, word()?);
    let size = word()?.parse().unwrap_or(0);
    let (month, day, time) = (word()?, word()?.parse().ok()?, word()?);
    let name = unescape(rest.strip_prefix(b" ")?);
    let kind = match perms.as_bytes().first()? {
        b'd' => Kind::Dir,
        b'l' => Kind::Symlink,
        b'-' => Kind::File,
        _ => return None,
    };
    let name = match kind {
        Kind::Symlink => name.windows(4).position(|w| w == b" -> ").map_or(name.as_slice(), |at| &name[..at]),
        _ => name.as_slice(),
    };
    let mode = perms.as_bytes().get(1..10)?.iter().fold(0, |m, b| m << 1 | u32::from(*b != b'-'));
    let path = clean(Path::new(&sys::os_name(name)))?;
    Some(Record { path, kind, size, modified: listed_time(month, day, time, now), mode: Some(mode), nth })
}

fn listed_time(month: &str, day: i64, time: &str, now: SystemTime) -> Option<SystemTime> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let month = MONTHS.iter().position(|m| *m == month)? as i64 + 1;
    let at = |year: i64, seconds: i64| {
        UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(days(year, month, day) * 86400 + seconds).ok()?))
    };
    let Some((hour, minute)) = time.split_once(':') else { return at(time.parse().ok()?, 0) };
    // Only a time within half a year of now is written without its year.
    let seconds = hour.parse::<i64>().ok()? * 3600 + minute.parse::<i64>().ok()? * 60;
    let year = i64::from(sys::local_time(now).0);
    let apart = |t: &SystemTime| t.duration_since(now).unwrap_or_else(|e| e.duration());
    [year - 1, year, year + 1].into_iter().filter_map(|y| at(y, seconds)).min_by_key(apart)
}

/// Days from 1970 to a date of the Gregorian calendar.
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// bsdtar writes what is not printable as `\ooo`, and a backslash as two.
fn unescape(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while let Some(&b) = text.get(at) {
        at += 1;
        if b != b'\\' {
            out.push(b);
            continue;
        }
        let digits = text.get(at..at + 3).filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)));
        if let Some(d) = digits {
            out.push(d.iter().fold(0u8, |n, c| n.wrapping_mul(8).wrapping_add(c - b'0')));
            at += 3;
        } else if let Some(&c) = text.get(at) {
            out.push(match c {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'v' => 11,
                c => c,
            });
            at += 1;
        }
    }
    out
}

// Zip: the directory at the end of the file, read as a stream. The zip crate builds all of it in
// memory before it gives the first name.

fn zip_records(archive: &Path, alive: &Alive, each: &mut dyn FnMut(Record)) -> Result<(), String> {
    let mut file = File::open(archive).map_err(|e| io_text(&e))?;
    let (start, count) = directory(&mut file).map_err(|_| BROKEN)?.ok_or(BROKEN)?;
    file.seek(SeekFrom::Start(start)).map_err(|_| BROKEN)?;
    let mut input = BufReader::with_capacity(256 * 1024, Watched::new(file, alive));
    if count > u64::from(MOST) {
        return Err(TOO_MANY.to_owned());
    }
    for nth in 0..count as u32 {
        if let Some(record) = zip_record(&mut input, nth).map_err(|_| BROKEN)? {
            each(record);
        }
    }
    Ok(())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from(u16_at(b, at)) | u32::from(u16_at(b, at + 2)) << 16
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << 32
}

/// Where the directory starts and how many entries it has.
fn directory(file: &mut File) -> io::Result<Option<(u64, u64)>> {
    const END: usize = 22;
    let len = file.seek(SeekFrom::End(0))?;
    let tail_at = len.saturating_sub((END + usize::from(u16::MAX)) as u64);
    file.seek(SeekFrom::Start(tail_at))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let Some(at) = (0..=tail.len().saturating_sub(END)).rev().find(|i| tail[*i..].starts_with(b"PK\x05\x06")) else {
        return Ok(None);
    };
    let end = &tail[at..];
    let mut end_at = tail_at + at as u64;
    let (mut count, mut size, mut start) =
        (u64::from(u16_at(end, 10)), u64::from(u32_at(end, 12)), u64::from(u32_at(end, 16)));
    if let Some(locator) = at.checked_sub(20).map(|i| &tail[i..at]).filter(|l| l.starts_with(b"PK\x06\x07")) {
        let mut big = [0; 56];
        file.seek(SeekFrom::Start(u64_at(locator, 8)))?;
        file.read_exact(&mut big)?;
        if big.starts_with(b"PK\x06\x06") {
            end_at = u64_at(locator, 8);
            (count, size, start) = (u64_at(&big, 32), u64_at(&big, 40), u64_at(&big, 48));
        }
    }
    // Something put before the archive moves everything by its length; the directory still ends
    // where its own end begins.
    let start = end_at.checked_sub(size).filter(|_| size > 0).unwrap_or(start);
    Ok(Some((start, count)))
}

fn zip_record(input: &mut impl Read, nth: u32) -> io::Result<Option<Record>> {
    let mut head = [0; 46];
    input.read_exact(&mut head)?;
    if !head.starts_with(b"PK\x01\x02") {
        return Err(io::Error::other("not a directory entry"));
    }
    let len = |at| usize::from(u16_at(&head, at));
    let (name_len, extra_len, comment_len) = (len(28), len(30), len(32));
    let mut rest = vec![0; name_len + extra_len + comment_len];
    input.read_exact(&mut rest)?;
    let (name, extra) = (&rest[..name_len], &rest[name_len..name_len + extra_len]);
    let mut size = u64::from(u32_at(&head, 24));
    let mut modified = None;
    let mut fields = extra;
    while fields.len() >= 4 {
        let (id, len) = (u16_at(fields, 0), usize::from(u16_at(fields, 2)));
        let body = &fields[4..(4 + len).min(fields.len())];
        match id {
            // The sizes that do not fit in 32 bits, the full one first.
            0x0001 if size == u64::from(u32::MAX) && body.len() >= 8 => size = u64_at(body, 0),
            0x5455 if body.first().is_some_and(|f| f & 1 == 1) && body.len() >= 5 => {
                modified = UNIX_EPOCH.checked_add(Duration::from_secs(u64::from(u32_at(body, 1))));
            }
            _ => {}
        }
        fields = fields.get(4 + len..).unwrap_or_default();
    }
    let external = u32_at(&head, 38);
    // Written on a Unix or by macOS, the high half is the mode.
    let mode = matches!(head[5], 3 | 19).then_some(external >> 16).filter(|m| *m != 0);
    let kind = match mode.map(|m| m & 0o170_000) {
        Some(0o120_000) => Kind::Symlink,
        _ if name.ends_with(b"/") || external & 0x10 != 0 => Kind::Dir,
        _ => Kind::File,
    };
    let Some(path) = zip_path(name) else { return Ok(None) };
    let modified = modified.or_else(|| dos_time(u16_at(&head, 14), u16_at(&head, 12)));
    let size = if kind == Kind::File { size } else { 0 };
    Ok(Some(Record { path, kind, size, modified, mode, nth }))
}

fn dos_time(date: u16, time: u16) -> Option<SystemTime> {
    let part = |of: u16, shift: u32, bits: u32| u32::from(of >> shift & ((1 << bits) - 1));
    let (month, day) = (part(date, 5, 4), part(date, 0, 5));
    if !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let (hour, minute, second) = (part(time, 11, 5), part(time, 5, 6), part(time, 0, 5) * 2);
    sys::from_local_time((1980 + part(date, 9, 7) as i32, month, day, hour, minute, second))
}

/// The path a zip's raw name stands for: UTF-8, whatever the entry's flag says, since macOS does
/// not set it, or else the code page of DOS.
pub(crate) fn zip_path(raw: &[u8]) -> Option<PathBuf> {
    const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀\
αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
    let name = match std::str::from_utf8(raw) {
        Ok(name) => name.to_owned(),
        Err(_) => raw
            .iter()
            .map(|b| match b.checked_sub(128) {
                Some(high) => HIGH.chars().nth(usize::from(high)).unwrap_or('?'),
                None => char::from(*b),
            })
            .collect(),
    };
    if name.contains('\0') {
        return None;
    }
    clean(Path::new(&name))
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::sys::ModeExt;

    #[test]
    fn a_cancelled_read_ends_the_tool_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (tool, archive) = (dir.path().join("endless"), dir.path().join("a.tar.xz"));
        let mut header = tar::Header::new_gnu();
        header.set_path("big").unwrap();
        header.set_size(1 << 32);
        header.set_cksum();
        std::fs::write(&archive, header.as_bytes()).unwrap();
        let script = "#!/bin/sh\necho $$ > \"$3.pid\"\ncat \"$3\"\nexec yes\n";
        let mut open = File::options();
        open.write(true).create_new(true).unix_mode(0o755);
        io::Write::write_all(&mut open.open(&tool).unwrap(), script.as_bytes()).unwrap();
        // An absolute path is found as it is.
        let format = Format::Packed(Box::leak(tool.to_str().unwrap().to_owned().into_boxed_str()));

        let going = Arc::new(AtomicBool::new(true));
        let asked = going.clone();
        let (tx, rx) = flume::bounded(1);
        let at = archive.clone();
        std::thread::spawn(move || {
            let alive: Alive = Arc::new(move || asked.load(Ordering::Relaxed));
            let result = stream(&at, format, &alive, &mut |_, _| {
                going.store(false, Ordering::Relaxed);
                Ok(true)
            });
            let _ = tx.send(result);
        });
        let ended = rx.recv_timeout(Duration::from_secs(10));
        let pid = std::fs::read_to_string(dir.path().join("a.tar.xz.pid")).unwrap().trim().parse().unwrap();
        // SAFETY: signal 0 only asks whether the process is there.
        let there = unsafe { libc::kill(pid, 0) } == 0;
        if there {
            // SAFETY: the tool started above, which nothing else would end.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert_eq!(ended, Ok(Err(BROKEN.to_owned())));
        assert!(!there, "the tool still runs");
    }
}
