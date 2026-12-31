//! Search inside files: a parallel walk of the scope that reads each text file. Separate from
//! the name search, which never waits on it.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ignore::WalkState;
use memchr::{memchr, memmem};

use crate::mounts::{is_pseudo, mount_of, read_mounts};
use crate::walk::{Prune, lower_priority, walker};
use crate::{CancelOnDrop, Hit, Query, SearchEvent, SearchRun, lock};

/// Larger files are skipped.
pub const CONTENT_MAX_BYTES: u64 = 4 << 20;
/// A NUL this close to the start marks a file as binary.
const SNIFF: usize = 8 << 10;
/// The soonest one answer follows another while the walk runs.
const STREAM_EVERY: Duration = Duration::from_millis(100);

/// Finds `q.text` inside files under `q.scope`, ignoring case unless the text has a capital.
/// Hits stream in the order files answer; dropping the run stops the walk.
pub fn search_contents(q: Query) -> SearchRun {
    let (tx, rx) = flume::unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let _ = std::thread::Builder::new().name("trove-content".into()).spawn(move || {
        lower_priority();
        run(&q, &tx, &flag);
    });
    SearchRun { events: rx, _cancel: CancelOnDrop(cancel) }
}

struct Needle {
    finder: memmem::Finder<'static>,
    exact: bool,
    ascii: bool,
}

impl Needle {
    fn new(text: &str) -> Self {
        let exact = text.chars().any(char::is_uppercase);
        let folded = if exact { text.to_owned() } else { text.to_lowercase() };
        Needle { finder: memmem::Finder::new(folded.as_bytes()).into_owned(), exact, ascii: folded.is_ascii() }
    }

    /// `bytes` is folded in place when the match ignores case.
    fn found(&self, bytes: &mut Vec<u8>) -> bool {
        if !self.exact {
            if self.ascii {
                bytes.make_ascii_lowercase();
            } else {
                *bytes = String::from_utf8_lossy(bytes).to_lowercase().into_bytes();
            }
        }
        self.finder.find(bytes).is_some()
    }
}

/// Whether the text file at `path` holds the needle. `buf` is reused from file to file.
fn matches(path: &Path, needle: &Needle, buf: &mut Vec<u8>) -> bool {
    let Ok(file) = File::open(path) else { return false };
    buf.clear();
    let mut file = file.take(CONTENT_MAX_BYTES + 1);
    if file.by_ref().take(SNIFF as u64).read_to_end(buf).is_err() || memchr(0, buf).is_some() {
        return false;
    }
    if file.read_to_end(buf).is_err() || buf.len() as u64 > CONTENT_MAX_BYTES {
        return false;
    }
    needle.found(buf)
}

struct Found {
    hits: Vec<Hit>,
    sent: usize,
    at: Instant,
}

fn run(q: &Query, tx: &flume::Sender<SearchEvent>, cancel: &AtomicBool) {
    let started = Instant::now();
    let needle = Needle::new(q.text.trim());
    let scanned = AtomicU64::new(0);
    let truncated = AtomicBool::new(false);
    let found = Mutex::new(Found { hits: Vec::new(), sent: 0, at: started });
    let mounts = read_mounts();
    // Reading a file of /proc or /sys can wait for good, where `cancel` is not looked at.
    let scope = q.scope.canonicalize();
    if mount_of(scope.as_deref().unwrap_or(&q.scope), &mounts).is_some_and(|m| is_pseudo(&m.fstype)) {
        let _ = tx.send(SearchEvent::Hits(Vec::new()));
        let _ = tx.send(SearchEvent::Done { scanned: 0, elapsed_ms: 0, truncated: false });
        return;
    }
    walker(&q.scope, Prune::new(&q.scope, &mounts, q.show_hidden), None).run(|| {
        let mut buf = Vec::new();
        let (needle, scanned, truncated, found) = (&needle, &scanned, &truncated, &found);
        Box::new(move |e| {
            if cancel.load(Relaxed) || truncated.load(Relaxed) {
                return WalkState::Quit;
            }
            let Ok(e) = e else { return WalkState::Continue };
            if !e.file_type().is_some_and(|t| t.is_file()) {
                return WalkState::Continue;
            }
            scanned.fetch_add(1, Relaxed);
            let small = e.metadata().is_ok_and(|m| m.len() <= CONTENT_MAX_BYTES);
            let hit = small && matches(e.path(), needle, &mut buf);
            let mut found = lock(found);
            if hit {
                if found.hits.len() >= q.limit {
                    truncated.store(true, Relaxed);
                    return WalkState::Quit;
                }
                found.hits.push(Hit { path: e.into_path(), is_dir: false, score: 0, name_matches: Vec::new() });
            }
            // The first hit goes out at once, the rest in steps.
            let due = found.sent == 0 || found.at.elapsed() >= STREAM_EVERY;
            if due && found.hits.len() > found.sent {
                found.sent = found.hits.len();
                found.at = Instant::now();
                let _ = tx.send(SearchEvent::Hits(found.hits.clone()));
            }
            WalkState::Continue
        })
    });
    if cancel.load(Relaxed) {
        return;
    }
    let hits = std::mem::take(&mut lock(&found).hits);
    let _ = tx.send(SearchEvent::Hits(hits));
    let _ = tx.send(SearchEvent::Done {
        scanned: scanned.load(Relaxed),
        elapsed_ms: started.elapsed().as_millis() as u64,
        truncated: truncated.load(Relaxed),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn hits(dir: &Path, text: &str) -> Vec<String> {
        let run = search_contents(Query { text: text.into(), scope: dir.into(), show_hidden: false, limit: 100 });
        let mut names = Vec::new();
        for event in run.events.iter() {
            if let SearchEvent::Hits(hits) = event {
                names = hits.iter().map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
            }
        }
        names.sort();
        names
    }

    #[test]
    fn finds_text_and_skips_binary_hidden_and_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir(d.join("sub")).unwrap();
        fs::write(d.join("a.txt"), "the Needle is here").unwrap();
        fs::write(d.join("sub/b.txt"), "a needle too").unwrap();
        fs::write(d.join("bin"), b"needle\0needle").unwrap();
        fs::write(d.join(".hidden"), "needle").unwrap();
        let mut big = vec![b'x'; CONTENT_MAX_BYTES as usize];
        big.extend_from_slice(b"needle");
        fs::write(d.join("big.txt"), big).unwrap();
        assert_eq!(hits(d, "needle"), ["a.txt", "b.txt"]);
        assert_eq!(hits(d, "Needle"), ["a.txt"]);
        assert!(hits(d, "absent").is_empty());
    }

    /// Every process's `status` holds the word, and opening some files there never returns.
    #[cfg(target_os = "linux")]
    #[test]
    fn reads_nothing_of_a_pseudo_file_system() {
        assert!(hits(Path::new("/proc/self"), "Threads").is_empty());
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/", dir.path().join("root")).unwrap();
        assert!(hits(&dir.path().join("root/proc/self"), "Threads").is_empty());
    }
}
