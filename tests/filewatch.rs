//! When a watch on a file tells of its changes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::time::{Duration, Instant};

use trove::filewatch::FileWatch;

/// Writes a file every 20 ms for `length`; when each telling came, and the last write.
fn told(name: &str, length: Duration) -> (Vec<Duration>, Duration) {
    let dir = std::env::temp_dir().join(format!("trove-filewatch-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("live.log");
    fs::write(&file, "").unwrap();
    let (out, told) = flume::unbounded();
    let start = Instant::now();
    let watch = FileWatch::new(&file, move |is_there| {
        assert!(is_there);
        let _ = out.send(start.elapsed());
    })
    .expect("a watch");
    let (mut text, mut last) = (String::new(), Duration::ZERO);
    while start.elapsed() < length {
        text.push_str("line\n");
        last = start.elapsed();
        fs::write(&file, &text).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_secs(1));
    drop(watch);
    fs::remove_dir_all(&dir).unwrap();
    (told.drain().collect(), last)
}

#[test]
fn a_file_written_over_and_over_is_told_of_once_it_rests() {
    let (told, last) = told("rests", Duration::from_millis(1200));
    // A thread the machine holds up looks like a rest.
    assert!((1..=4).contains(&told.len()), "{told:?}");
    assert!(told.last().unwrap() > &last, "{told:?} and a write at {last:?}");
}

#[test]
fn a_file_that_never_rests_is_told_of_meanwhile() {
    let (told, last) = told("never", Duration::from_secs(3));
    assert!((2..=6).contains(&told.len()), "{told:?}");
    assert!(told[0] < last && told.last().unwrap() > &last, "{told:?} and a write at {last:?}");
}

#[test]
fn a_file_is_gone_once_nothing_takes_its_place() {
    let dir = std::env::temp_dir().join(format!("trove-filewatch-gone-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    fs::write(&file, "one").unwrap();
    let (out, told) = flume::unbounded();
    let _watch = FileWatch::new(&file, move |is_there| {
        let _ = out.send(is_there);
    })
    .expect("a watch");
    // As an editor saves.
    fs::remove_file(&file).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    fs::write(&file, "another").unwrap();
    assert_eq!(told.recv_timeout(Duration::from_secs(10)), Ok(true));
    fs::remove_file(&file).unwrap();
    assert_eq!(told.recv_timeout(Duration::from_secs(10)), Ok(false));
    fs::remove_dir_all(&dir).unwrap();
}

// nd-allow(cfg-target-os): macOS watches the file's own folder alone, and none that is not there.
#[cfg(target_os = "linux")]
#[test]
fn a_file_is_followed_from_before_it_is_there_and_through_its_folders() {
    let dir = tempfile::tempdir().unwrap();
    let (outer, elsewhere) = (dir.path().join("outer"), dir.path().join("elsewhere"));
    let folder = outer.join("inner");
    let file = folder.join("a.txt");
    let (out, told) = flume::unbounded();
    let _watch = FileWatch::new(&file, move |is_there| {
        let _ = out.send(is_there);
    })
    .expect("a watch");
    let hears = |what: bool| assert_eq!(told.recv_timeout(Duration::from_secs(20)), Ok(what));
    hears(false);
    fs::create_dir_all(&folder).unwrap();
    fs::write(&file, "one").unwrap();
    hears(true);
    fs::rename(&outer, &elsewhere).unwrap();
    hears(false);
    fs::rename(&elsewhere, &outer).unwrap();
    hears(true);
    // The folder that is back is watched as the one that went was.
    fs::write(&file, "two").unwrap();
    hears(true);
}

/// `a/link` leads to `b/link` and that to `c/photo`, all in a folder of their own: the folder, what
/// a watch on `a/link` tells, and the watch.
#[cfg(unix)]
fn linked() -> (tempfile::TempDir, flume::Receiver<bool>, FileWatch) {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    for name in ["a", "b", "c", "d"] {
        fs::create_dir(at(name)).unwrap();
    }
    fs::write(at("c/photo"), "one").unwrap();
    std::os::unix::fs::symlink(at("c/photo"), at("b/link")).unwrap();
    std::os::unix::fs::symlink("../b/link", at("a/link")).unwrap();
    let (out, told) = flume::unbounded();
    let watch = FileWatch::new(&at("a/link"), move |is_there| {
        let _ = out.send(is_there);
    })
    .expect("a watch");
    (dir, told, watch)
}

#[cfg(unix)]
#[test]
fn a_link_in_the_middle_that_leads_elsewhere_is_told_of() {
    let (dir, told, _watch) = linked();
    let at = |name: &str| dir.path().join(name);
    let hears = |what: bool| assert_eq!(told.recv_timeout(Duration::from_secs(20)), Ok(what));
    fs::write(at("d/photo"), "another").unwrap();
    std::os::unix::fs::symlink(at("d/photo"), at("b/new")).unwrap();
    fs::rename(at("b/new"), at("b/link")).unwrap();
    hears(true);
    fs::write(at("d/photo"), "another, written again").unwrap();
    hears(true);
}

#[cfg(unix)]
#[test]
fn a_file_behind_links_is_followed_when_it_is_back() {
    let (dir, told, watch) = linked();
    let photo = dir.path().join("c/photo");
    let hears = |what: bool| assert_eq!(told.recv_timeout(Duration::from_secs(20)), Ok(what));
    fs::remove_file(&photo).unwrap();
    hears(false);
    fs::write(&photo, "it is back").unwrap();
    hears(true);
    fs::write(&photo, "and written again").unwrap();
    hears(true);
    watch.found();
    assert!(told.recv_timeout(Duration::from_secs(1)).is_err(), "nothing changed");
}

#[cfg(unix)]
#[test]
fn links_that_lead_round_in_a_ring_have_an_end() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    std::os::unix::fs::symlink(&two, &one).unwrap();
    std::os::unix::fs::symlink(&one, &two).unwrap();
    let (out, told) = flume::unbounded();
    let _watch = FileWatch::new(&one, move |is_there| {
        let _ = out.send(is_there);
    });
    assert_eq!(told.recv_timeout(Duration::from_secs(20)), Ok(false));
    fs::write(dir.path().join("new"), "a file").unwrap();
    fs::rename(dir.path().join("new"), &two).unwrap();
    assert_eq!(told.recv_timeout(Duration::from_secs(20)), Ok(true));
}
