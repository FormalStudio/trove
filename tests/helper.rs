//! nd reads pictures and documents in a copy of this executable. The copy has to be a helper and
//! nothing else: no file written, no name claimed on the bus, no thread of the app's.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)]

use std::io::{ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};

/// What a helper of nd's says once it is confined and waits for a file.
const READY: u8 = 0xc0;

#[test]
fn a_helper_start_runs_nothing_of_the_app() {
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // A socket's path has to be short.
    let run = tempfile::tempdir().unwrap();
    let bus = UnixListener::bind(run.path().join("bus")).unwrap();
    bus.set_nonblocking(true).unwrap();

    let (questions, theirs) = UnixStream::pair().unwrap();
    let mut helper = Command::new(env!("CARGO_BIN_EXE_trove"))
        .args(["--nd-helper", "picture", "1073741824"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_RUNTIME_DIR", run.path())
        .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", run.path().join("bus").display()))
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0];
    let read = helper.stdout.take().unwrap().read_exact(&mut first);
    let threads = std::fs::read_dir(format!("/proc/{}/task", helper.id())).unwrap().count();
    drop(questions);
    let ended = helper.wait().unwrap();

    assert!(read.is_ok() && first == [READY], "it serves: {read:?}, {first:?}, {ended}");
    assert!(ended.success(), "{ended}");
    assert_eq!(threads, 1, "no thread of the app's");
    assert_eq!(bus.accept().map(|_| ()).unwrap_err().kind(), ErrorKind::WouldBlock, "the bus is not asked");
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0, "it writes nothing at home");
    assert_eq!(std::fs::read_dir(run.path()).unwrap().count(), 1, "nor beside the bus");
}
