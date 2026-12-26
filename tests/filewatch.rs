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
