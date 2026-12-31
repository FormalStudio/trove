//! Mounting against a shell script standing in for `gio`.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use trove_drives::gvfs::{Address, Ask, Event, Reply, Secret, connect};

/// Records its arguments, asks as `gio mount` does, and accepts the password `pa55word`.
fn gio(dir: &Path) -> PathBuf {
    let path = dir.join("gio");
    let script = format!(
        r#"#!/bin/sh
D='{}'
echo "$@" >> "$D/args"
if [ "$1" = info ]; then
  [ -f "$D/mounted" ] && echo "local path: $D/share"
  exit 0
fi
printf 'Identity unknown\n[1] Log In Anyway\n[2] Cancel Login\nChoice: '
read choice
[ "$choice" = 1 ] || {{ echo "gio: $2: Login dialog cancelled" >&2; exit 2; }}
printf 'Enter password for host\nPassword: '
read pass
if [ "$pass" != pa55word ]; then
  printf 'Enter password for host\nPassword: '
  read pass
fi
[ "$pass" = pa55word ] || {{ echo "gio: $2: Permission denied" >&2; exit 2; }}
touch "$D/mounted"
"#,
        dir.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn next(events: &flume::Receiver<Event>) -> Event {
    events.recv_timeout(Duration::from_secs(10)).expect("an event")
}

#[test]
fn a_question_is_passed_on_and_the_password_goes_to_stdin_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (address, password) = Address::parse("sftp://me:pa55word@host/").unwrap();
    let session = connect(gio(dir.path()), address, password);
    let Event::Ask(Ask::Question { choices, .. }) = next(&session.events) else { panic!("a question") };
    assert_eq!(choices, ["Log In Anyway", "Cancel Login"]);
    session.reply(Reply::Choice(0));
    assert_eq!(next(&session.events), Event::Done(Ok(dir.path().join("share"))));
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    assert_eq!(args, "mount sftp://me@host/\ninfo sftp://me@host/\n");
}

#[test]
fn a_refused_password_is_asked_for_again() {
    let dir = tempfile::tempdir().unwrap();
    let (address, _) = Address::parse("sftp://host/").unwrap();
    let session = connect(gio(dir.path()), address, Some("wrong".into()));
    assert!(matches!(next(&session.events), Event::Ask(Ask::Question { .. })));
    session.reply(Reply::Choice(0));
    let Event::Ask(Ask::Secret { what, .. }) = next(&session.events) else { panic!("a second ask") };
    assert_eq!(what, Secret::Password);
    session.reply(Reply::Text("also wrong".into()));
    let Event::Done(Err(why)) = next(&session.events) else { panic!("a failure") };
    assert!(why.ends_with("Permission denied") && !why.contains("wrong"), "{why}");
}
