//! Git states read from repositories made here, with no configuration but their own.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

use trove_ops::git::{Place, Report, Status, Stop, place, status};

fn git(dir: &Path, args: &[&str]) {
    let run = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(run.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&run.stderr));
}

fn put(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "trunk"]);
    put(dir, ".gitignore", "build/\n*.log\n");
    put(dir, "staged.txt", "a");
    put(dir, "changed.txt", "a");
    put(dir, "src/deep/staged.rs", "a");
    put(dir, "src/changed.rs", "a");
    put(dir, "logs/only.log", "a");
    put(dir, "mixed/kept.log", "a");
    put(dir, "mixed/staged.txt", "a");
    git(dir, &["add", "staged.txt", "changed.txt", "src", "mixed/staged.txt"]);
    put(dir, "changed.txt", "longer");
    put(dir, "src/changed.rs", "longer");
    put(dir, "new file \u{e9}.txt", "a");
    put(dir, "fresh/inner/one.txt", "a");
    put(dir, "build/out/a.o", "a");
    tmp
}

fn read(dir: &Path) -> Report {
    status(&place(dir).unwrap(), &Stop::default()).unwrap()
}

fn of(report: &Report, name: &str) -> Option<Status> {
    report.of(OsStr::new(name))
}

#[test]
fn files_and_folders_carry_their_strongest_state() {
    let tmp = repo();
    let r = read(tmp.path());
    assert_eq!(r.branch, "trunk");
    assert_eq!(of(&r, "staged.txt"), Some(Status::Staged));
    assert_eq!(of(&r, "changed.txt"), Some(Status::Modified));
    assert_eq!(of(&r, "src"), Some(Status::Modified));
    assert_eq!(of(&r, "new file \u{e9}.txt"), Some(Status::Untracked));
    assert_eq!(of(&r, "fresh"), Some(Status::Untracked));
    assert_eq!(of(&r, "build"), Some(Status::Ignored));
    assert_eq!(of(&r, "logs"), Some(Status::Ignored), "nothing else is in it");
    assert_eq!(of(&r, "mixed"), Some(Status::Staged));
    assert_eq!(of(&r, ".git"), None);

    let r = read(&tmp.path().join("src"));
    assert_eq!(of(&r, "deep"), Some(Status::Staged));
    assert_eq!(of(&r, "changed.rs"), Some(Status::Modified));
    assert_eq!(of(&r, "staged.txt"), None);
}

#[test]
fn everything_in_an_untracked_or_ignored_folder_has_its_state() {
    let tmp = repo();
    assert_eq!(of(&read(&tmp.path().join("build/out")), "a.o"), Some(Status::Ignored));
    assert_eq!(of(&read(&tmp.path().join("fresh/inner")), "one.txt"), Some(Status::Untracked));
}

#[test]
fn a_conflict_is_the_strongest() {
    let tmp = repo();
    let dir = tmp.path();
    // The three sides of a merge, put in the index without one.
    let blob = Command::new("git").current_dir(dir).args(["hash-object", "-w", "staged.txt"]).output().unwrap();
    let id = String::from_utf8(blob.stdout).unwrap().trim().to_owned();
    let mut info = Command::new("git")
        .current_dir(dir)
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let sides: String = (1..=3).map(|n| format!("100644 {id} {n}\tsrc/both.rs\n")).collect();
    std::io::Write::write_all(&mut info.stdin.take().unwrap(), sides.as_bytes()).unwrap();
    assert!(info.wait().unwrap().success());
    assert_eq!(of(&read(dir), "src"), Some(Status::Conflicted));
}

#[test]
fn nothing_the_repository_configures_runs() {
    let tmp = repo();
    let dir = tmp.path();
    let ran = dir.join("ran");
    let hook = dir.join("hook.sh");
    put(dir, "hook.sh", &format!("#!/bin/sh\ntouch '{}'\ncat\n", ran.display()));
    let mut mode = fs::metadata(&hook).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    fs::set_permissions(&hook, mode).unwrap();
    let hook = hook.to_str().unwrap();
    put(dir, ".gitattributes", "*.txt filter=own.one\n");
    git(dir, &["config", "core.fsmonitor", hook]);
    put(dir, ".git/more", &format!("[filter \"own.one\"]\n\tclean = {hook}\n\tprocess = {hook}\n\trequired = true\n"));
    git(dir, &["config", "include.path", "more"]);
    // The same size with another time: only the contents tell whether it changed.
    put(dir, "staged.txt", "b");
    assert_eq!(of(&read(dir), "staged.txt"), Some(Status::Modified));
    assert!(!ran.exists());

    put(dir, ".git/more", &format!("[filter \"a=b\"]\n\tclean = {hook}\n"));
    assert_eq!(status(&place(dir).unwrap(), &Stop::default()), None);

    // A name that is not text cannot be switched off either.
    fs::write(dir.join(".gitattributes"), b"*.txt filter=\xff\n").unwrap();
    let config = [b"[filter \"\xff\"]\n\tclean = ".as_slice(), hook.as_bytes(), b"\n"].concat();
    fs::write(dir.join(".git/more"), config).unwrap();
    assert_eq!(status(&place(dir).unwrap(), &Stop::default()), None);
    assert!(!ran.exists());
}

#[test]
fn a_linked_work_tree_is_found_and_a_plain_folder_is_not() {
    let tmp = repo();
    let link = tempfile::tempdir().unwrap();
    fs::write(link.path().join(".git"), format!("gitdir: {}\n", tmp.path().join(".git").display())).unwrap();
    let found: Place = place(link.path()).unwrap();
    assert_eq!(found.git_dir, tmp.path().join(".git"));
    let plain = tempfile::tempdir().unwrap();
    assert_eq!(place(plain.path()), None);
}

#[test]
fn a_repository_above_a_broken_one_is_not_asked() {
    let repo = repo();
    let inner = repo.path().join("inner");
    fs::create_dir_all(inner.join(".git")).unwrap();
    fs::write(inner.join("new.txt"), "").unwrap();
    let place = place(&inner).unwrap();
    assert_eq!(place.git_dir, fs::canonicalize(&inner).unwrap().join(".git"));
    assert_eq!(status(&place, &Stop::default()), None);
}

#[test]
fn a_stopped_read_says_nothing() {
    let tmp = repo();
    let stop = Stop::default();
    stop.stop();
    assert_eq!(status(&place(tmp.path()).unwrap(), &stop), None);
}
