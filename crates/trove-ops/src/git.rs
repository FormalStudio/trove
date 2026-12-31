//! What Git says about the files of one folder, from the `git` binary. A repository is data
//! someone else may have written, so nothing its own configuration names is ever run.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::sys;

/// From weakest to strongest: a folder takes the strongest one under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Ignored,
    Untracked,
    Staged,
    Modified,
    Conflicted,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The branch, or the short commit id of a detached head.
    pub branch: String,
    /// The state of every name not in `names`: a folder that is itself untracked or ignored.
    pub rest: Option<Status>,
    pub names: HashMap<OsString, Status>,
}

/// A folder's place in the work tree it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub dir: PathBuf,
    /// Where the index and HEAD are.
    pub git_dir: PathBuf,
    /// The folder as Git names it from the top of the work tree, without a slash at the end.
    prefix: Vec<OsString>,
}

/// The work tree `dir` is in, by looking for `.git` in it and the folders above. No process runs.
pub fn place(dir: &Path) -> Option<Place> {
    let dir = std::fs::canonicalize(dir).ok()?;
    let top = dir.ancestors().find(|d| d.join(".git").symlink_metadata().is_ok())?;
    let link = top.join(".git");
    let git_dir = if link.is_dir() {
        link
    } else {
        // A linked work tree or a submodule: a file naming the folder.
        let text = std::fs::read_to_string(&link).ok()?;
        top.join(text.strip_prefix("gitdir:")?.trim())
    };
    // A repository from elsewhere can name a server, but only one it is on itself is asked.
    let elsewhere = |path: &Path| sys::share(path).is_some_and(|share| sys::share(top) != Some(share));
    if elsewhere(&git_dir) {
        return None;
    }
    let common = std::fs::read_to_string(git_dir.join("commondir")).unwrap_or_default();
    let common = git_dir.join(common.trim());
    if elsewhere(&common) {
        return None;
    }
    let says = |file: PathBuf| std::fs::read(file).is_ok_and(|text| names_server(&String::from_utf8_lossy(&text)));
    if cfg!(windows)
        && (says(common.join("config"))
            || says(git_dir.join("config.worktree"))
            // Each folder it lists can hold a list of its own.
            || common.join("objects/info/alternates").exists())
    {
        return None;
    }
    let prefix = dir.strip_prefix(top).ok()?.components().map(|c| c.as_os_str().to_owned()).collect();
    Some(Place { git_dir, prefix, dir })
}

/// Whether Git could be sent to a server by a path in `text`, a configuration, or by a file it
/// includes. What it says of remotes is not looked at for a status.
fn names_server(text: &str) -> bool {
    let text = text.replace("\\\r\n", "").replace("\\\n", "").replace('"', "").to_lowercase();
    text.lines().map(str::trim_start).any(|line| {
        let key = line.split(['=', ' ', '\t']).next().unwrap_or_default();
        let slash = |b: &u8| matches!(b, b'/' | b'\\');
        let mut before = b' ';
        let double = line.as_bytes().windows(2).any(|pair| {
            let found = before != b':' && pair.iter().all(slash);
            before = pair[0];
            found
        });
        line.contains("[include") || (double && !matches!(key, "url" | "pushurl"))
    })
}

/// Stops the `git` a [`status`] call waits for, from another thread.
#[derive(Debug, Default)]
pub struct Stop {
    stopped: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Stop {
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(child) = self.child().as_mut() {
            let _ = child.kill();
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn child(&self) -> MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The states in the folder, or `None` without `git`, when it refuses the repository, and once
/// stopped.
pub fn status(place: &Place, stop: &Stop) -> Option<Report> {
    let git = binary()?;
    // The user's own filters stay off too: Git LFS for one runs what the repository's configuration
    // tells it to. They only matter for a file touched since Git last looked at it.
    let mut overrides = Vec::new();
    let mut config = command(&git, place);
    config.args(["config", "-z", "--name-only", "--get-regexp", r"^filter\..*\.(clean|process|required)$"]);
    // Exits with 1 when there are none.
    let code = run(&mut config, stop, |key| overrides.push(key.to_vec()))?;
    if !matches!(code, 0 | 1) {
        return None;
    }
    let mut cmd = command(&git, place);
    for key in overrides {
        // One that is not text cannot be named exactly, and would stay on.
        let key = String::from_utf8(key).ok()?;
        // `-c` splits at the first `=`, so such a name cannot be switched off.
        if key.contains('=') {
            return None;
        }
        cmd.arg("-c").arg(format!("{key}={}", if key.ends_with(".required") { "false" } else { "" }));
    }
    cmd.args([
        "status",
        "--porcelain=v2",
        "--branch",
        "-z",
        "--untracked-files=normal",
        "--ignored=traditional",
        // Git would run inside each submodule, under that one's configuration.
        "--ignore-submodules=dirty",
        "--no-renames",
        "--",
        ".",
    ]);
    let mut parser = Parser { prefix: &place.prefix, report: Report::default(), oid: String::new() };
    let code = run(&mut cmd, stop, |record| parser.record(record))?;
    (code == 0).then_some(parser.report)
}

fn command(git: &Path, place: &Place) -> Command {
    let mut cmd = Command::new(git);
    cmd.current_dir(&place.dir)
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false", "-c", "safe.bareRepository=explicit"])
        // A partial clone would fetch what it lacks, over a transport its configuration names.
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        // In a UTF-8 locale the `.` of a pattern passes over bytes that are not text.
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_PREFIX"] {
        cmd.env_remove(name);
    }
    // Git passes over a `.git` it cannot use, and would go on to a repository above the one checked.
    if let Some(above) = place.dir.ancestors().nth(place.prefix.len() + 1) {
        cmd.env("GIT_CEILING_DIRECTORIES", above);
    }
    sys::no_console(&mut cmd);
    cmd
}

/// Runs `cmd` and hands over each NUL-ended record as it arrives.
fn run(cmd: &mut Command, stop: &Stop, mut each: impl FnMut(&[u8])) -> Option<i32> {
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take();
    *stop.child() = Some(child);
    if stop.stopped() {
        stop.stop();
    }
    if let Some(stdout) = stdout {
        let mut out = BufReader::with_capacity(64 * 1024, stdout);
        let mut record = Vec::new();
        while matches!(out.read_until(0, &mut record), Ok(n) if n > 0) {
            if record.last() == Some(&0) {
                record.pop();
            }
            each(&record);
            record.clear();
        }
    }
    let mut child = stop.child().take()?;
    let code = child.wait().ok()?.code()?;
    (!stop.stopped()).then_some(code)
}

struct Parser<'a> {
    prefix: &'a [OsString],
    report: Report,
    oid: String,
}

impl Parser<'_> {
    fn record(&mut self, record: &[u8]) {
        let (status, fields) = match record.first() {
            Some(b'#') => return self.header(&String::from_utf8_lossy(record)),
            // `1 XY sub mH mI mW hH hI path`: what is staged, then what is not.
            Some(b'1') if record.get(3).is_some_and(|y| *y != b'.') => (Status::Modified, 8),
            Some(b'1') => (Status::Staged, 8),
            Some(b'u') => (Status::Conflicted, 10),
            Some(b'?') => (Status::Untracked, 1),
            Some(b'!') => (Status::Ignored, 1),
            _ => return,
        };
        if let Some(path) = record.splitn(fields + 1, |b| *b == b' ').nth(fields) {
            self.path(&sys::os_name(path), status);
        }
    }

    fn header(&mut self, line: &str) {
        if let Some(oid) = line.strip_prefix("# branch.oid ") {
            self.oid = oid.chars().take(7).collect();
        } else if let Some(head) = line.strip_prefix("# branch.head ") {
            self.report.branch = if head == "(detached)" { self.oid.clone() } else { head.to_owned() };
        }
    }

    /// Files the state of a path, named from the top of the work tree, under the folder's child
    /// that is or holds it.
    fn path(&mut self, path: &OsString, status: Status) {
        let mut parts = Path::new(path).components().filter_map(|c| match c {
            Component::Normal(name) => Some(name),
            _ => None,
        });
        for mine in self.prefix {
            match parts.next() {
                Some(name) if name == mine => {}
                Some(_) => return,
                // The folder is inside an untracked or ignored one.
                None => {
                    self.report.rest = Some(status);
                    return;
                }
            }
        }
        let Some(name) = parts.next() else {
            self.report.rest = Some(status);
            return;
        };
        // One ignored file does not make its folder an ignored one.
        if status == Status::Ignored && parts.next().is_some() {
            return;
        }
        let held = self.report.names.entry(name.to_owned()).or_insert(status);
        *held = status.max(*held);
    }
}

impl Report {
    pub fn of(&self, name: &std::ffi::OsStr) -> Option<Status> {
        self.names.get(name).copied().or(self.rest.filter(|_| name != ".git"))
    }
}

/// `git` on PATH or where macOS keeps it. `/usr/bin/git` there offers to install the developer
/// tools when they are missing, so the ones it stands for are looked for instead.
fn binary() -> Option<PathBuf> {
    let file = sys::exe_name("git");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path).filter(|d| d.is_absolute()).collect();
    if cfg!(target_os = "macos") {
        dirs.retain(|d| d != Path::new("/usr/bin"));
        dirs.extend(
            [
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/Library/Developer/CommandLineTools/usr/bin",
                "/Applications/Xcode.app/Contents/Developer/usr/bin",
            ]
            .map(PathBuf::from),
        );
    }
    dirs.into_iter().map(|d| d.join(&*file)).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_to_a_server_is_noticed() {
        for text in [
            "[core]\n\texcludesFile = //server/share/x",
            r#"[core] attributesFile = "\\\\server\\share\\x""#,
            "excludesFile = /\\\n/server/x",
            "[Include]\n\tpath = other",
        ] {
            assert!(names_server(text), "{text}");
        }
        let plain =
            "[core]\n\tworktree = C:/work\n[remote \"origin\"]\n\turl = https://host/x.git\n\tpushurl = //nas/x.git\n";
        assert!(!names_server(plain));
    }
}
