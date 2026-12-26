//! What the window knows of another app's files. Nothing of such a file is read before a look at it,
//! and what was read belongs to the state that the look found: the page of a file has the number of
//! that state for its version, and the user's leave to read a large one is for that state alone. So
//! a look that finds another state leaves neither a page nor leave, on screen or beside it.
//!
//! A file that left the screen and the places a step away is looked at again before it is read
//! again, and only the last look asked for counts. The file on screen is looked at once more after
//! its watch stands: the watch tells of every state after that.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nd::preview::{Kind, kind_of};

use crate::filewatch::{AWAY, Stamp};

/// The most of a file that is read unasked, here and from another machine.
const HEAVY: u64 = 200 << 20;
const HEAVY_REMOTE: u64 = 16 << 20;

/// What a look at a file found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seen {
    pub is_dir: bool,
    /// Shown only when the user asks, for its size and where it is.
    is_heavy: bool,
    /// `None` where there is no file.
    stamp: Option<Stamp>,
}

impl Seen {
    pub fn at(path: &Path) -> Self {
        let Ok(found) = std::fs::metadata(path) else { return Self { is_dir: false, is_heavy: false, stamp: None } };
        let is_played = matches!(kind_of(&path.to_string_lossy(), "", &[]), Kind::Video | Kind::Audio);
        let is_heavy = found.is_file()
            && !is_played
            && (found.len() > HEAVY
                || found.len() > HEAVY_REMOTE && trove_fs::is_network_path(path, &crate::env::volumes()));
        Self { is_dir: found.is_dir(), is_heavy, stamp: Stamp::of(&found) }
    }
}

/// A look that was asked for, to be taken away from the UI: the file may be anywhere.
#[derive(Debug)]
pub struct Look {
    pub path: PathBuf,
    number: u64,
    /// Whether to wait for a file that was there: many programs save by putting another in its
    /// place.
    waits: bool,
}

impl Look {
    pub fn take(&self) -> Seen {
        // nd-allow(clock-in-ui): on a thread of its own, which has no executor
        let end = Instant::now() + AWAY;
        loop {
            let seen = Seen::at(&self.path);
            // nd-allow(clock-in-ui): as above
            if seen.stamp.is_some() || !self.waits || Instant::now() >= end {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// What a look says of what the window has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It still holds, or a later look will tell.
    Holds,
    /// Nothing was read yet, and now it may be.
    First,
    /// The file is in another state.
    Other,
    /// The file was there, and is not now.
    Gone,
}

#[derive(Debug)]
struct Known {
    seen: Seen,
    /// The number of the state that was seen. No other state of any file has it.
    version: u64,
    /// It was there before.
    is_lost: bool,
    /// It stayed on screen or a step away since.
    is_near: bool,
}

#[derive(Debug, Default)]
pub struct Files {
    known: HashMap<PathBuf, Known>,
    /// The state in which the user asked for a file, heavy or not.
    wanted: HashMap<PathBuf, Stamp>,
    /// The last look at a file that is still to come.
    asked: HashMap<PathBuf, u64>,
    count: u64,
}

impl Files {
    fn near(&self, path: &Path) -> Option<&Known> {
        self.known.get(path).filter(|k| k.is_near)
    }

    /// The state the file at `path` is in, once it may be read.
    pub fn version(&self, path: &Path) -> Option<u64> {
        self.near(path).map(|k| k.version)
    }

    /// Whether it is not to be read before the user asks.
    pub fn is_held_back(&self, path: &Path) -> bool {
        self.near(path).is_some_and(|k| k.seen.is_heavy && self.wanted.get(path) != k.seen.stamp.as_ref())
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        self.known.get(path).is_some_and(|k| k.seen.is_dir)
    }

    /// The user asks for the file at `path` as it is now.
    pub fn want(&mut self, path: &Path) {
        if let Some(stamp) = self.near(path).and_then(|k| k.seen.stamp) {
            self.wanted.insert(path.to_path_buf(), stamp);
        }
    }

    /// The files on screen and a step away are `near`: the looks to take at those that are new.
    pub fn stay(&mut self, near: &[&Path]) -> Vec<Look> {
        let near: HashSet<&Path> = near.iter().copied().collect();
        self.asked.retain(|path, _| near.contains(path.as_path()));
        self.known.retain(|path, known| {
            known.is_near &= near.contains(path.as_path());
            known.is_near || known.seen.is_dir
        });
        let new = |path: &&Path| self.version(path).is_none() && !self.asked.contains_key(*path);
        let new: Vec<PathBuf> = near.into_iter().filter(new).map(Path::to_path_buf).collect();
        new.into_iter().map(|path| self.look(path, true)).collect()
    }

    /// The file at `path` is to be looked at now, whatever is on its way. One that is known to be
    /// away for good is not to be waited for.
    pub fn look(&mut self, path: PathBuf, waits: bool) -> Look {
        self.count += 1;
        self.asked.insert(path.clone(), self.count);
        let waits = waits && self.near(&path).is_some_and(|k| k.seen.stamp.is_some());
        Look { path, number: self.count, waits }
    }

    pub fn saw(&mut self, look: &Look, seen: Seen) -> Verdict {
        if self.asked.get(&look.path) != Some(&look.number) {
            return Verdict::Holds;
        }
        self.asked.remove(&look.path);
        let before = self.near(&look.path);
        let is_same = before.is_some_and(|k| k.seen.stamp == seen.stamp);
        let is_lost = seen.stamp.is_none() && before.is_some_and(|k| k.is_lost || k.seen.stamp.is_some());
        let version = before.filter(|_| is_same).map_or(look.number, |k| k.version);
        let verdict = match before {
            _ if is_lost => Verdict::Gone,
            None => Verdict::First,
            Some(_) if is_same => return Verdict::Holds,
            Some(_) => Verdict::Other,
        };
        self.known.insert(look.path.clone(), Known { seen, version, is_lost, is_near: true });
        verdict
    }

    pub fn clear(&mut self) {
        self.known.clear();
        self.wanted.clear();
        self.asked.clear();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn only(mut looks: Vec<Look>) -> Look {
        assert_eq!(looks.len(), 1, "{looks:?}");
        looks.remove(0)
    }

    #[test]
    fn a_file_that_left_is_looked_at_again_and_a_late_look_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.png");
        std::fs::write(&path, b"small").unwrap();
        let mut files = Files::default();
        let first = only(files.stay(&[&path]));
        assert!(files.stay(&[&path]).is_empty(), "it is on its way");
        let small = first.take();
        assert_eq!(files.saw(&first, small), Verdict::First);
        assert!(files.version(&path).is_some() && files.stay(&[&path]).is_empty());

        let late = files.look(path.clone(), true);
        assert!(files.stay(&[]).is_empty() && files.version(&path).is_none());
        std::fs::File::options().write(true).open(&path).unwrap().set_len(HEAVY + 1).unwrap();
        let again = only(files.stay(&[&path]));
        assert_eq!(files.saw(&late, small), Verdict::Holds);
        assert!(files.version(&path).is_none(), "the look from before it left counted");
        let large = again.take();
        assert_eq!(files.saw(&again, large), Verdict::First);
        assert!(files.is_held_back(&path));
        files.want(&path);
        assert!(!files.is_held_back(&path));
    }

    #[test]
    fn another_file_in_its_place_is_told_apart_and_so_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let (path, other) = (dir.path().join("a"), dir.path().join("b"));
        for (path, text) in [(&path, b"one"), (&other, b"two")] {
            std::fs::write(path, text).unwrap();
        }
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::File::options().write(true).open(&other).unwrap().set_modified(written).unwrap();
        let mut files = Files::default();
        let look = |files: &mut Files| {
            let look = files.look(path.clone(), true);
            files.saw(&look, look.take())
        };
        assert_eq!(look(&mut files), Verdict::First);
        assert_eq!(look(&mut files), Verdict::Holds);
        if cfg!(unix) {
            std::fs::rename(&other, &path).unwrap();
            assert_eq!(look(&mut files), Verdict::Other);
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(look(&mut files), Verdict::Gone);
        assert_eq!(look(&mut files), Verdict::Gone, "it is no less gone for a look taken beside the screen");
    }

    #[test]
    fn leave_to_read_a_large_file_is_for_the_state_it_was_given_in() {
        let dir = tempfile::tempdir().unwrap();
        let (path, other) = (dir.path().join("a.png"), dir.path().join("b.png"));
        for path in [&path, &other] {
            std::fs::File::create(path).unwrap().set_len(HEAVY + 1).unwrap();
        }
        let mut files = Files::default();
        let see = |files: &mut Files| {
            let look = only(files.stay(&[&path]));
            files.saw(&look, look.take());
        };
        see(&mut files);
        files.want(&path);
        let version = files.version(&path);
        assert!(files.stay(&[]).is_empty());
        see(&mut files);
        assert!(!files.is_held_back(&path), "the user asks once");
        assert_ne!(files.version(&path), version, "what was read before it left is let go");
        assert!(files.stay(&[]).is_empty());
        std::fs::rename(&other, &path).unwrap();
        see(&mut files);
        assert!(files.is_held_back(&path));
    }
}
