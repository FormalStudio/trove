//! Whether what the window has of another app's file may still be believed. Nothing of such a file
//! is read before a look at it, and what was read counts for as long as all of this holds:
//!
//! 1. The file stayed on screen or a step away since that look. One that left is looked at again
//!    before it is read again.
//! 2. No later look found another state of it. Only the last look asked for counts.
//!
//! The file on screen is looked at once more after its watch stands. A change before that differs
//! from the first look, and the watch tells of one after it.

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
    was_there: bool,
}

impl Look {
    /// A file that was there may be away for a moment: many programs save by putting another in
    /// its place.
    pub fn take(&self) -> Seen {
        // nd-allow(clock-in-ui): on a thread of its own, which has no executor
        let end = Instant::now() + AWAY;
        loop {
            let seen = Seen::at(&self.path);
            // nd-allow(clock-in-ui): as above
            if seen.stamp.is_some() || !self.was_there || Instant::now() >= end {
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
    /// It is of another state of the file.
    Other,
    /// The file it is of is gone.
    Gone,
}

#[derive(Debug)]
struct Known {
    seen: Seen,
    /// The user asked for it, heavy or not.
    is_wanted: bool,
    /// By the first rule above.
    is_near: bool,
}

#[derive(Debug, Default)]
pub struct Files {
    known: HashMap<PathBuf, Known>,
    /// The last look at a file that is still to come.
    asked: HashMap<PathBuf, u64>,
    count: u64,
}

impl Files {
    /// Whether what was read of the file at `path` counts, or it may be read now.
    pub fn is_known(&self, path: &Path) -> bool {
        self.known.get(path).is_some_and(|k| k.is_near)
    }

    /// Whether it is not to be read before the user asks.
    pub fn is_held_back(&self, path: &Path) -> bool {
        self.known.get(path).is_some_and(|k| k.is_near && k.seen.is_heavy && !k.is_wanted)
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        self.known.get(path).is_some_and(|k| k.seen.is_dir)
    }

    /// The user asks for the file at `path`.
    pub fn want(&mut self, path: &Path) {
        if let Some(known) = self.known.get_mut(path) {
            known.is_wanted = true;
        }
    }

    /// The files on screen and a step away are `near`: the looks to take at those that are new.
    pub fn stay(&mut self, near: &[&Path]) -> Vec<Look> {
        let near: HashSet<&Path> = near.iter().copied().collect();
        self.asked.retain(|path, _| near.contains(path.as_path()));
        self.known.retain(|path, known| {
            known.is_near &= near.contains(path.as_path());
            known.is_near || known.is_wanted || known.seen.is_dir
        });
        let new = |path: &&Path| !self.is_known(path) && !self.asked.contains_key(*path);
        let new: Vec<PathBuf> = near.into_iter().filter(new).map(Path::to_path_buf).collect();
        new.into_iter().map(|path| self.look(path)).collect()
    }

    /// The file at `path` is to be looked at now, whatever is on its way.
    pub fn look(&mut self, path: PathBuf) -> Look {
        self.count += 1;
        self.asked.insert(path.clone(), self.count);
        let was_there = self.known.get(&path).is_some_and(|k| k.is_near && k.seen.stamp.is_some());
        Look { path, number: self.count, was_there }
    }

    pub fn saw(&mut self, look: &Look, seen: Seen) -> Verdict {
        if self.asked.get(&look.path) != Some(&look.number) {
            return Verdict::Holds;
        }
        self.asked.remove(&look.path);
        let before = self.known.get(&look.path);
        let verdict = match before.filter(|k| k.is_near).map(|k| k.seen.stamp) {
            None => Verdict::First,
            Some(stamp) if stamp == seen.stamp => return Verdict::Holds,
            Some(_) if seen.stamp.is_none() => Verdict::Gone,
            Some(_) => Verdict::Other,
        };
        let is_wanted = before.is_some_and(|k| k.is_wanted);
        self.known.insert(look.path.clone(), Known { seen, is_wanted, is_near: true });
        verdict
    }

    pub fn clear(&mut self) {
        self.known.clear();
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
        assert!(files.is_known(&path) && files.stay(&[&path]).is_empty());

        let late = files.look(path.clone());
        assert!(files.stay(&[]).is_empty() && !files.is_known(&path));
        std::fs::File::options().write(true).open(&path).unwrap().set_len(HEAVY + 1).unwrap();
        let again = only(files.stay(&[&path]));
        assert_eq!(files.saw(&late, small), Verdict::Holds);
        assert!(!files.is_known(&path), "the look from before it left counted");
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
            let look = files.look(path.clone());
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
        assert_eq!(look(&mut files), Verdict::Holds);
    }
}
