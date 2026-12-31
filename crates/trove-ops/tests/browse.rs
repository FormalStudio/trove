#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use trove_fs::{Entry, EntryId, ListError, ListEvent, ListOptions};
use trove_ops::browse;
use trove_ops::{Config, JobId, Op, OpEvent, Ops, Resolution, ResolutionChoice, TrashConfig};
use zip::write::SimpleFileOptions;

const WAIT: Duration = Duration::from_secs(30);

fn tempdir() -> TempDir {
    tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap()
}

fn zip_of(at: &Path, files: &[(&str, &str)]) {
    let mut zip = zip::ZipWriter::new(File::create(at).unwrap());
    for (name, text) in files {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

/// A tar of `files`, whose names are written as they are, climbing ones too.
fn tar_of(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, text) in files {
        let mut header = tar::Header::new_ustar();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_000_000_000);
        header.set_cksum();
        tar.append(&header, text.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(bytes).unwrap();
    gz.finish().unwrap()
}

/// `bytes` through `tool -c`, or `None` where it is not installed.
fn packed(tool: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new(tool).arg("-c").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().ok()?;
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    Some(child.wait_with_output().unwrap().stdout)
}

struct Listed {
    entries: Vec<Entry>,
    first: Duration,
    error: Option<ListError>,
}

impl Listed {
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.entries.iter().map(|e| e.name.to_string()).collect();
        names.sort();
        names
    }

    fn entry(&self, name: &str) -> &Entry {
        self.entries.iter().find(|e| *e.name == *name).unwrap()
    }
}

fn list(dir: &Path) -> Listed {
    let started = Instant::now();
    let listing = trove_fs::list_with(dir.to_path_buf(), ListOptions { show_hidden: true }, browse::list);
    let mut listed = Listed { entries: Vec::new(), first: Duration::MAX, error: None };
    loop {
        match listing.events.recv_timeout(WAIT).expect("the listing goes on") {
            ListEvent::Entries(lot) => {
                listed.first = listed.first.min(started.elapsed());
                listed.entries.extend(lot);
            }
            ListEvent::Meta(metas) => {
                for (id, meta) in metas {
                    listed.entries.iter_mut().find(|e| e.id == id).unwrap().set_meta(meta);
                }
            }
            ListEvent::Complete => return listed,
            ListEvent::Error(e) => {
                listed.error = Some(e);
                return listed;
            }
            _ => {}
        }
    }
}

const FILES: &[(&str, &str)] = &[("top.txt", "top"), ("docs/a.txt", "alpha"), ("docs/deep/b.txt", "beta")];

fn assert_lists(archive: &Path) {
    let top = list(archive);
    assert_eq!(top.error, None, "{}", archive.display());
    assert_eq!(top.names(), ["docs", "top.txt"]);
    assert!(top.entry("docs").is_dir());
    assert_eq!(top.entry("docs").meta.as_ref().unwrap().child_count, Some(2));
    assert_eq!(top.entry("top.txt").meta.as_ref().unwrap().size, 3);
    assert_eq!(list(&archive.join("docs")).names(), ["a.txt", "deep"]);
    assert_eq!(list(&archive.join("docs/deep")).names(), ["b.txt"]);
    assert_eq!(list(&archive.join("nowhere")).error, Some(ListError::NotFound));
    let into = tempdir();
    let file = browse::extract_file(&archive.join("docs/deep/b.txt"), into.path(), 100, &Arc::default()).unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "beta");
}

#[test]
fn every_format_lists_as_folders() {
    let dir = tempdir();
    let at = |name: &str| dir.path().join(name);
    zip_of(&at("a.zip"), FILES);
    assert_lists(&at("a.zip"));
    let tar = tar_of(FILES);
    fs::write(at("a.tar"), &tar).unwrap();
    assert_lists(&at("a.tar"));
    fs::write(at("a.tar.gz"), gzip(&tar)).unwrap();
    assert_lists(&at("a.tar.gz"));
    for (tool, name) in [("xz", "a.tar.xz"), ("zstd", "a.tar.zst"), ("bzip2", "a.tar.bz2")] {
        let Some(bytes) = packed(tool, &tar) else {
            eprintln!("no {tool} here");
            continue;
        };
        fs::write(at(name), bytes).unwrap();
        assert_lists(&at(name));
    }
}

#[test]
fn a_7z_lists_as_folders() {
    let dir = tempdir();
    let tree = dir.path().join("tree");
    for (name, text) in FILES {
        fs::create_dir_all(tree.join(name).parent().unwrap()).unwrap();
        fs::write(tree.join(name), text).unwrap();
    }
    let archive = dir.path().join("a.7z");
    let made = Command::new("bsdtar")
        .args(["--format=7zip", "-cf"])
        .arg(&archive)
        .arg("-C")
        .arg(&tree)
        .args(["top.txt", "docs"])
        .status();
    if made.is_ok_and(|s| s.success()) {
        assert_lists(&archive);
    } else {
        eprintln!("no bsdtar here");
    }
}

#[test]
fn a_long_name_without_end_is_not_kept() {
    let dir = tempdir();
    let header = |kind, name: &str, size| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_path(name).unwrap();
        header.set_size(size);
        header.set_cksum();
        header
    };
    let long = |len: usize| {
        let mut tar = tar::Builder::new(Vec::new());
        tar.append(&header(tar::EntryType::Regular, "big", 3 << 20), vec![0; 3 << 20].as_slice()).unwrap();
        tar.append(&header(tar::EntryType::GNULongName, "long", len as u64), vec![b'n'; len].as_slice()).unwrap();
        tar.append(&header(tar::EntryType::Regular, "short", 0), [].as_slice()).unwrap();
        tar.into_inner().unwrap()
    };
    for (len, name) in [(200, "fine.tar.gz"), (8 << 20, "endless.tar.gz")] {
        fs::write(dir.path().join(name), gzip(&long(len))).unwrap();
    }
    let fine = list(&dir.path().join("fine.tar.gz"));
    assert_eq!((fine.names(), fine.error), (vec!["big".to_owned(), "n".repeat(200)], None));
    assert!(matches!(list(&dir.path().join("endless.tar.gz")).error, Some(ListError::Archive(_))));
}

#[test]
fn a_hard_link_to_a_folder_brings_none_of_its_files() {
    let dir = tempdir();
    let archive = dir.path().join("a.tar");
    let mut tar = tar::Builder::new(File::create(&archive).unwrap());
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    tar.append_link(&mut link, "photo.jpg", "many").unwrap();
    for name in ["many/a", "many/b"] {
        let mut file = tar::Header::new_gnu();
        file.set_size(4);
        tar.append_data(&mut file, name, b"text".as_slice()).unwrap();
    }
    tar.finish().unwrap();
    let into = tempdir();
    assert!(browse::extract_file(&archive.join("photo.jpg"), into.path(), 5, &Arc::default()).is_err());
    assert_eq!(fs::read_dir(into.path()).unwrap().count(), 0);
}

/// bsdtar would put this computer's file in the entry.
#[test]
fn a_list_of_files_under_an_archive_name_is_refused() {
    let dir = tempdir();
    let secret = dir.path().join("secret");
    fs::write(&secret, "secret").unwrap();
    let mtree = format!("#mtree\n./got type=file mode=0644 contents={}\n", secret.display());
    // Without its own tool, a packed tar goes through bsdtar too.
    for (name, bytes) in [("a.7z", Some(mtree.clone().into_bytes())), ("a.tar.xz", packed("xz", mtree.as_bytes()))] {
        let Some(bytes) = bytes else { continue };
        let archive = dir.path().join(name);
        fs::write(&archive, bytes).unwrap();
        assert!(matches!(list(&archive).error, Some(ListError::Archive(_))), "{name}");
        assert!(browse::extract_file(&archive.join("got"), dir.path(), 100, &Arc::default()).is_err(), "{name}");
    }
}

#[test]
fn a_name_too_deep_or_too_long_for_a_disk_is_left_out() {
    let dir = tempdir();
    let archive = dir.path().join("a.zip");
    let (deep, long) = ("d/".repeat(5000) + "f", "n".repeat(5000));
    zip_of(&archive, &[(&deep, ""), (&long, ""), ("ok/fine.txt", "fine")]);
    let listed = list(&archive);
    assert_eq!((listed.names(), listed.error), (vec!["ok".to_owned()], None));
}

#[cfg(unix)]
#[test]
fn a_file_taken_out_to_be_opened_cannot_run() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir();
    let archive = dir.path().join("a.zip");
    let mut zip = zip::ZipWriter::new(File::create(&archive).unwrap());
    zip.start_file("run.sh", SimpleFileOptions::default().unix_permissions(0o755)).unwrap();
    zip.finish().unwrap();
    let file = browse::extract_file(&archive.join("run.sh"), dir.path(), 100, &Arc::default()).unwrap();
    assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o444);
}

#[cfg(target_os = "macos")]
#[test]
fn files_of_a_downloaded_archive_are_downloaded_too() {
    const MARK: &str = "com.apple.quarantine";
    let marked = |file: &Path| Command::new("xattr").args(["-p", MARK]).arg(file).output().unwrap().status.success();
    let r = rig();
    let archive = r.work.path().join("a.zip");
    zip_of(&archive, FILES);
    let set = Command::new("xattr").args(["-w", MARK, "0081;00000000;Safari;"]).arg(&archive).status().unwrap();
    assert!(set.success());
    let file = browse::extract_file(&archive.join("top.txt"), r.work.path(), 100, &Arc::default()).unwrap();
    assert!(marked(&file));
    r.run(Op::Copy { sources: vec![archive.join("docs")], dest_dir: r.dest() }).unwrap();
    assert!(marked(&r.dest().join("docs/deep/b.txt")));
}

#[test]
fn a_folder_named_like_an_archive_is_a_folder() {
    let dir = tempdir();
    let folder = dir.path().join("real.zip");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("inside.txt"), "").unwrap();
    assert_eq!(list(&folder).names(), ["inside.txt"]);
    assert_eq!(browse::archive_of(&folder), None);
}

#[test]
fn names_that_climb_out_are_left_out() {
    let dir = tempdir();
    let archive = dir.path().join("evil.tar");
    fs::write(&archive, tar_of(&[("../out.txt", "x"), ("/etc/passwd", "y"), ("ok.txt", "z")])).unwrap();
    assert_eq!(list(&archive).names(), ["etc", "ok.txt"]);
    assert!(browse::extract_file(&archive.join("../out.txt"), dir.path(), 100, &Arc::default()).is_err());
    assert!(!dir.path().join("out.txt").exists());
}

#[cfg(unix)]
#[test]
fn a_link_is_no_file_to_preview_and_nothing_is_written_through_it() {
    let dir = tempdir();
    let archive = dir.path().join("links.tar");
    let mut tar = tar::Builder::new(File::create(&archive).unwrap());
    let mut link = |name: &str, to: &Path| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        tar.append_link(&mut header, name, to).unwrap();
    };
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    link("top/passwd", Path::new("/etc/passwd"));
    link("top/way", &outside);
    let mut header = tar::Header::new_gnu();
    header.set_size(1);
    tar.append_data(&mut header, "top/way/in.txt", &b"x"[..]).unwrap();
    tar.finish().unwrap();
    drop(tar);
    list(&archive);
    assert!(browse::extract_file(&archive.join("top/passwd"), dir.path(), 100, &Arc::default()).is_err());
    let rig = rig();
    let error = rig.run(Op::Copy { sources: vec![archive.join("top")], dest_dir: rig.dest() }).unwrap_err();
    assert!(error.starts_with("Unsafe path in archive"), "{error}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert_eq!(fs::read_dir(rig.dest()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn a_hard_link_reads_no_file_through_a_symlink() {
    let r = rig();
    let secret = r.work.path().join("outside");
    fs::create_dir(&secret).unwrap();
    fs::write(secret.join("key"), "secret").unwrap();
    for (name, link_to, hard_to) in
        [("file.tar", secret.join("key"), "top/way"), ("dir.tar", secret.clone(), "top/way/key")]
    {
        let archive = r.work.path().join(name);
        let mut tar = tar::Builder::new(File::create(&archive).unwrap());
        for (kind, at, to) in [
            (tar::EntryType::Symlink, "top/way", link_to.as_path()),
            (tar::EntryType::Link, "top/copy", Path::new(hard_to)),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            tar.append_link(&mut header, at, to).unwrap();
        }
        tar.finish().unwrap();
        drop(tar);
        let error = r.run(Op::Copy { sources: vec![archive.join("top")], dest_dir: r.dest() }).unwrap_err();
        assert!(error.starts_with("Unsafe path in archive"), "{name}: {error}");
        assert_eq!(fs::read_dir(r.dest()).unwrap().count(), 0);
    }
}

#[test]
fn a_broken_or_locked_archive_says_so_in_one_sentence() {
    let dir = tempdir();
    let broken = Some(ListError::Archive("The archive is damaged".to_owned()));
    for name in ["a.zip", "a.tar", "a.tar.gz"] {
        let archive = dir.path().join(name);
        fs::write(&archive, "no archive at all".repeat(100)).unwrap();
        assert_eq!(list(&archive).error, broken, "{name}");
    }
    let locked = dir.path().join("locked.zip");
    zip_of(&locked, &[("secret.txt", "s")]);
    let mut bytes = fs::read(&locked).unwrap();
    // The flag that says an entry is encrypted, in its own header and in the directory.
    for (mark, at) in [(b"PK\x03\x04", 6), (b"PK\x01\x02", 8)] {
        let i = bytes.windows(4).position(|w| w == mark).unwrap();
        bytes[i + at] |= 1;
    }
    fs::write(&locked, bytes).unwrap();
    assert_eq!(list(&locked).names(), ["secret.txt"]);
    let error = browse::extract_file(&locked.join("secret.txt"), dir.path(), 100, &Arc::default()).unwrap_err();
    assert_eq!(error, "The archive is locked with a password");
}

#[test]
fn a_preview_stops_at_its_limit_and_when_told() {
    let dir = tempdir();
    let archive = dir.path().join("a.tar.gz");
    fs::write(&archive, gzip(&tar_of(&[("big.txt", &"x".repeat(1000))]))).unwrap();
    let take =
        |most, stop| browse::extract_file(&archive.join("big.txt"), dir.path(), most, &Arc::new(AtomicBool::new(stop)));
    assert_eq!(take(10, false).unwrap_err(), "The file is too large to preview");
    list(&archive);
    assert_eq!(take(10, false).unwrap_err(), "The file is too large to preview");
    assert!(take(1000, true).is_err());
    assert!(take(1000, false).is_ok());
}

struct Rig {
    ops: Ops,
    rx: flume::Receiver<OpEvent>,
    work: TempDir,
}

fn rig() -> Rig {
    let work = tempdir();
    fs::create_dir(work.path().join("dest")).unwrap();
    let trash = TrashConfig { data_home: work.path().join("share"), uid: 0, mounts: Some(Vec::new()), native: false };
    let (ops, rx) = Ops::with_config(Config { trash });
    Rig { ops, rx, work }
}

impl Rig {
    fn dest(&self) -> PathBuf {
        self.work.path().join("dest")
    }

    fn run(&self, op: Op) -> Result<Vec<PathBuf>, String> {
        self.answer(self.ops.submit(op), None)
    }

    fn answer(&self, id: JobId, choice: Option<ResolutionChoice>) -> Result<Vec<PathBuf>, String> {
        loop {
            match self.rx.recv_timeout(WAIT).expect("the job goes on") {
                OpEvent::Conflict { .. } => self.ops.resolve(id, choice.expect("no conflict")),
                OpEvent::Finished { created, .. } => return Ok(created),
                OpEvent::Failed { error, .. } => return Err(error),
                OpEvent::Cancelled { .. } => return Err("cancelled".to_owned()),
                _ => {}
            }
        }
    }
}

#[test]
fn entries_copy_out_with_conflicts_and_undo() {
    let r = rig();
    for (name, bytes) in [("a.zip", None), ("a.tar.gz", Some(gzip(&tar_of(FILES))))] {
        let archive = r.work.path().join(name);
        match bytes {
            Some(bytes) => fs::write(&archive, bytes).unwrap(),
            None => zip_of(&archive, FILES),
        }
        let dest = r.dest();
        let copy = || Op::Copy { sources: vec![archive.join("docs"), archive.join("top.txt")], dest_dir: r.dest() };
        let mut made = r.run(copy()).unwrap();
        made.sort();
        assert_eq!(made, [dest.join("docs"), dest.join("top.txt")], "{name}");
        assert_eq!(fs::read_to_string(dest.join("docs/deep/b.txt")).unwrap(), "beta");

        let both = ResolutionChoice { resolution: Resolution::KeepBoth, apply_to_all: true };
        assert_eq!(r.answer(r.ops.submit(copy()), Some(both)).unwrap().len(), 2);
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 4);
        for left in [2, 0] {
            r.answer(r.ops.undo().unwrap(), None).unwrap();
            assert_eq!(fs::read_dir(&dest).unwrap().count(), left);
        }
        assert!(archive.exists());
    }
}

#[test]
fn a_hundred_thousand_entries_stream() {
    const MANY: usize = 100_000;
    let dir = tempdir();
    let (zip_at, tar_at) = (dir.path().join("many.zip"), dir.path().join("many.tar.gz"));
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(File::create(&zip_at).unwrap()));
    let plain = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..MANY {
        zip.start_file(format!("file {i:06}.txt"), plain).unwrap();
    }
    zip.finish().unwrap();
    let names: Vec<String> = (0..MANY).map(|i| format!("file {i:06}.txt")).collect();
    let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "")).collect();
    fs::write(&tar_at, gzip(&tar_of(&files))).unwrap();
    for archive in [zip_at, tar_at] {
        let started = Instant::now();
        let listing = trove_fs::list_with(archive.clone(), ListOptions { show_hidden: true }, browse::list);
        let (mut lots, mut total, mut first) = (0, 0, None);
        let mut ids = std::collections::HashSet::<EntryId>::new();
        loop {
            match listing.events.recv_timeout(WAIT).unwrap() {
                ListEvent::Entries(lot) => {
                    first.get_or_insert_with(|| started.elapsed());
                    (lots, total) = (lots + 1, total + lot.len());
                    ids.extend(lot.iter().map(|e| e.id));
                }
                ListEvent::Complete => break,
                ListEvent::Error(e) => panic!("{e:?}"),
                _ => {}
            }
        }
        eprintln!("{}: first {:?}, all {:?} in {lots} lots", archive.display(), first.unwrap(), started.elapsed());
        assert_eq!((total, ids.len()), (MANY, MANY));
        assert!(lots > 10);
    }
}

/// A tar of hard links, each a name and the file it is a link to, and of files.
fn links_tar(at: &Path, records: &[(&str, Result<&str, &str>)]) {
    let mut tar = tar::Builder::new(File::create(at).unwrap());
    for (name, holds) in records {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        match holds {
            Ok(text) => {
                header.set_size(text.len() as u64);
                tar.append_data(&mut header, name, text.as_bytes()).unwrap();
            }
            Err(target) => {
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                tar.append_link(&mut header, name, target).unwrap();
            }
        }
    }
    tar.finish().unwrap();
}

#[test]
fn every_hard_link_to_a_file_left_behind_is_copied_out() {
    let r = rig();
    let archive = r.work.path().join("links.tar");
    let links = [("rest/file", Ok("words")), ("top/a", Err("rest/file")), ("top/b", Err("rest/file"))];
    links_tar(&archive, &[&links[..], &[("top/c", Err("rest/file")), ("top/c", Ok("newer"))]].concat());
    r.run(Op::Copy { sources: vec![archive.join("top")], dest_dir: r.dest() }).unwrap();
    for (name, text) in [("a", "words"), ("b", "words"), ("c", "newer")] {
        assert_eq!(fs::read_to_string(r.dest().join("top").join(name)).unwrap(), text, "{name}");
    }
}

#[test]
fn a_hard_link_to_nothing_fails_the_copy() {
    let r = rig();
    let archive = r.work.path().join("links.tar");
    links_tar(&archive, &[("top/a", Ok("a")), ("top/lost", Err("rest/none"))]);
    let error = r.run(Op::Copy { sources: vec![archive.join("top")], dest_dir: r.dest() }).unwrap_err();
    assert_eq!(error, "\"lost\" is a link to a file that is not in the archive");
    assert_eq!(fs::read_dir(r.dest()).unwrap().count(), 0);
}

#[test]
fn names_that_differ_in_case_are_never_lost_silently() {
    let r = rig();
    fs::write(r.work.path().join("probe"), "").unwrap();
    let one_file = r.work.path().join("PROBE").exists();
    let archive = r.work.path().join("case.tar");
    fs::write(&archive, tar_of(&[("top/a.txt", "old"), ("top/a.txt", "new"), ("top/A.txt", "other")])).unwrap();
    let copied = r.run(Op::Copy { sources: vec![archive.join("top")], dest_dir: r.dest() });
    if one_file {
        let error = copied.unwrap_err();
        assert_eq!(error, "This disk sees no difference between \"A.txt\" and another file in the archive");
        assert_eq!(fs::read_dir(r.dest()).unwrap().count(), 0);
    } else {
        copied.unwrap();
        assert_eq!(fs::read_to_string(r.dest().join("top/A.txt")).unwrap(), "other");
        assert_eq!(fs::read_to_string(r.dest().join("top/a.txt")).unwrap(), "new");
    }
    // The later record of one name counts everywhere.
    fs::write(&archive, tar_of(&[("top/twice.txt", "old"), ("top/twice.txt", "newer")])).unwrap();
    let both = ResolutionChoice { resolution: Resolution::KeepBoth, apply_to_all: true };
    let copy = Op::Copy { sources: vec![archive.join("top")], dest_dir: r.dest() };
    let made = r.answer(r.ops.submit(copy), Some(both)).unwrap();
    assert_eq!(fs::read_to_string(made[0].join("twice.txt")).unwrap(), "newer");
}

#[test]
fn a_large_first_file_shows_before_it_is_read_past() {
    const MIB: usize = 1 << 20;
    const SIZE: usize = 256;
    let dir = tempdir();
    let archive = dir.path().join("large.tar.gz");
    let mut header = tar::Header::new_gnu();
    header.set_path("large.bin").unwrap();
    header.set_size((SIZE * MIB) as u64);
    header.set_cksum();
    // Gzip streams one after another read as one.
    let mut bytes = gzip(header.as_bytes());
    bytes.extend(gzip(&vec![0; MIB]).repeat(SIZE));
    bytes.extend(gzip(&tar_of(&[("next.txt", "n")])));
    fs::write(&archive, bytes).unwrap();
    let listing = trove_fs::list_with(archive, ListOptions { show_hidden: true }, browse::list);
    let mut lots = Vec::new();
    loop {
        match listing.events.recv_timeout(WAIT).unwrap() {
            ListEvent::Entries(lot) => lots.push(lot.iter().map(|e| e.name.to_string()).collect::<Vec<_>>()),
            ListEvent::Complete => break,
            ListEvent::Error(e) => panic!("{e:?}"),
            _ => {}
        }
    }
    assert_eq!(lots, [["large.bin"], ["next.txt"]]);
}
