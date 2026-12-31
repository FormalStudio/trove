#![allow(clippy::expect_used, clippy::unwrap_used)]
#![cfg(unix)]

//! Tier 1: Dropbox states and links against a daemon of the test's own, on its own socket.

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nd::chrome::services::{AlertCallback, Chrome, ChromeServices, OpenCallback, SaveCallback};
use nd::chrome::{Alert, ContextMenu, Menu, OpenDialog, SaveDialog};
use nd::core::{NodeId, WindowId};
use nd::prelude::*;
use nd::test::{Size, TestApp};
use trove::actions::{CloseTabWithId, CopyDropboxLink, OpenPlaceInNewTab};
use trove::{Location, Root, Tab, dropbox};

thread_local! {
    static FIXTURE: PathBuf = {
        let dir = tempfile::Builder::new().prefix("trove-dbx").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap().keep();
        // The window draws only a few rows, so the two files get a folder of their own.
        let synced = trove::demo_root_in(&dir).join("Synced");
        std::fs::create_dir(&synced).unwrap();
        std::fs::write(synced.join("Notes.md"), "notes").unwrap();
        std::fs::write(synced.join("todo.txt"), "todo").unwrap();
        // The first row drawn is asked about alone, so a test that counts on it lists one file.
        let alone = synced.with_file_name("Alone");
        std::fs::create_dir(&alone).unwrap();
        std::fs::write(alone.join("todo.txt"), "todo").unwrap();
        synced
    };
}

fn fixture() -> PathBuf {
    FIXTURE.with(Clone::clone)
}

fn alone() -> PathBuf {
    fixture().with_file_name("Alone")
}

#[derive(Clone)]
struct Daemon {
    /// Every command heard, with its path.
    heard: Arc<Mutex<Vec<(String, String)>>>,
    /// How many answers say that `todo.txt` is syncing.
    syncing: Arc<AtomicUsize>,
}

impl Default for Daemon {
    fn default() -> Self {
        Self { heard: Arc::default(), syncing: Arc::new(AtomicUsize::new(1)) }
    }
}

impl Daemon {
    /// `Notes.md` is synced, `todo.txt` is syncing the first times it is asked about.
    fn answer(&self, name: &str, path: &str) -> String {
        let before = self.heard.lock().unwrap().iter().filter(|(n, p)| n == name && p == path).count();
        self.heard.lock().unwrap().push((name.to_owned(), path.to_owned()));
        let file = Path::new(path).file_name().and_then(|f| f.to_str()).unwrap_or_default();
        match (name, file) {
            ("get_shared_link", "todo.txt") => "notok\nnot shared\ndone\n".to_owned(),
            ("get_shared_link", _) => "ok\nlink\thttps://www.dropbox.com/s/abc/Notes.md\ndone\n".to_owned(),
            (_, "Notes.md") => "ok\nstatus\tup to date\ndone\n".to_owned(),
            (_, "todo.txt") if before < self.syncing.load(Ordering::Relaxed) => {
                "ok\nstatus\tsyncing\ndone\n".to_owned()
            }
            (_, "todo.txt") => "ok\nstatus\tunsyncable\ndone\n".to_owned(),
            _ => "ok\nstatus\tunwatched\ndone\n".to_owned(),
        }
    }

    fn asked_about(&self, name: &str) -> usize {
        self.heard.lock().unwrap().iter().filter(|(_, p)| p.ends_with(name)).count()
    }

    fn serve(&self, dir: &Path) {
        let listener = UnixListener::bind(dir.join("command_socket")).unwrap();
        let daemon = self.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let daemon = daemon.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut lines = Vec::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "done\n" {
                                break;
                            }
                            lines.push(line.trim_end_matches('\n').to_owned());
                        }
                        let path = lines[1].strip_prefix("path\t").unwrap();
                        let reply = daemon.answer(&lines[0], path);
                        if reader.get_mut().write_all(reply.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
    }
}

/// A platform that keeps each alert's title and message.
#[derive(Default)]
struct Alerts(RefCell<Vec<String>>);

impl ChromeServices for Alerts {
    fn set_menus(&self, _: &mut App, _: Vec<Menu>) {}
    fn show_context_menu(&self, _: &mut App, _: WindowId, _: NodeId, _: f32, _: f32, _: ContextMenu) {}
    fn alert(&self, _: &mut App, _: WindowId, alert: Alert, _: AlertCallback) {
        let message = alert.message.map(|m| m.to_string()).unwrap_or_default();
        self.0.borrow_mut().push(format!("{}: {message}", alert.title));
    }
    fn open_dialog(&self, cx: &mut App, _: WindowId, _: OpenDialog, done: OpenCallback) {
        done(None, cx);
    }
    fn save_dialog(&self, cx: &mut App, _: WindowId, _: SaveDialog, done: SaveCallback) {
        done(None, cx);
    }
}

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
    alerts: Rc<Alerts>,
}

impl Harness {
    fn new(dir: &Path) -> Self {
        let mut h = Self::open(dir, fixture());
        h.settle();
        h
    }

    /// The rows are drawn and asked about; no answer is delivered yet.
    fn open(dir: &Path, home: PathBuf) -> Self {
        let config = dropbox::Config { dir: Some(dir.to_path_buf()), recheck: Duration::ZERO };
        let mut cx = TestApp::new();
        let alerts = Rc::new(Alerts::default());
        cx.set_global(Chrome(alerts.clone()));
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.set_global(config);
            cx.new(|cx| Root::new(trove::Start::Path(home), window, cx))
        });
        let mut h = Self { cx, window, alerts };
        h.list();
        // Rows are drawn when the tree is read.
        nd::test::by_test_id(&mut h.cx, h.window.id(), "");
        h.cx.run_until_idle();
        h
    }

    fn list(&mut self) {
        self.cx.run_until_idle();
        self.window.root().clone().update(&mut self.cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        self.cx.run_until_idle();
    }

    fn settle(&mut self) {
        self.list();
        for _ in 0..4 {
            trove::ops::run_deferred(&mut self.cx);
            self.cx.run_until_idle();
        }
    }

    fn tab(&self) -> Entity<Tab> {
        self.window.root().read(&self.cx).active_tab().clone()
    }

    fn has(&mut self, test_id: &str) -> bool {
        let id = self.window.id();
        // Rows are drawn, and so asked about, when the tree is read.
        for _ in 0..3 {
            nd::test::by_test_id(&mut self.cx, id, test_id);
            self.settle();
        }
        nd::test::by_test_id(&mut self.cx, id, test_id).is_some()
    }

    /// Selects `name` as a right click would, and says whether the menu offers its link.
    fn linkable(&mut self, name: &str) -> bool {
        self.tab().update(&mut self.cx, |t, cx| {
            t.select_names(&[name], cx);
            let id = t.cursor().unwrap();
            t.menu_target(id, cx).dropbox
        })
    }

    fn copy_link(&mut self) {
        let id = self.window.id();
        self.cx.dispatch_action(id, &CopyDropboxLink);
        self.settle();
    }
}

/// A daemon directory naming the fixture's two folders as synced.
fn daemon_dir() -> tempfile::TempDir {
    // Unix socket paths are short: the target directory is too deep for one.
    let dir = tempfile::Builder::new().prefix("dbx").tempdir().unwrap();
    let info = serde_json::json!({ "personal": { "path": fixture() }, "business": { "path": alone() } });
    std::fs::write(dir.path().join("info.json"), info.to_string()).unwrap();
    dir
}

#[test]
fn rows_carry_the_state_and_a_syncing_one_is_asked_again() {
    let dir = daemon_dir();
    let daemon = Daemon::default();
    daemon.serve(dir.path());
    let mut h = Harness::new(dir.path());
    assert!(h.has("dropbox-synced-Notes.md"), "{}", h.cx.semantic_tree().snapshot());
    assert!(h.has("dropbox-failed-todo.txt"), "{}", h.cx.semantic_tree().snapshot());
    assert_eq!(daemon.asked_about("Notes.md"), 1, "a synced file is not asked about twice");
}

#[test]
fn a_changed_state_does_not_hand_the_listing_over_again() {
    let dir = daemon_dir();
    let daemon = Daemon::default();
    daemon.serve(dir.path());
    let mut h = Harness::open(dir.path(), alone());
    assert_eq!(daemon.asked_about("todo.txt"), 1);
    let generation = |h: &Harness| h.tab().read(&h.cx).list_state().handle().0.borrow().generation();
    let before = generation(&h);
    assert!(h.has("dropbox-failed-todo.txt"), "{}", h.cx.semantic_tree().snapshot());
    assert_eq!(generation(&h), before);
}

/// `todo.txt` is found syncing in one tab, then another tab opens elsewhere.
fn syncing_beside_another_tab(answers: usize) -> (tempfile::TempDir, Daemon, Harness, u64) {
    let dir = daemon_dir();
    let daemon = Daemon::default();
    daemon.syncing.store(answers, Ordering::Relaxed);
    daemon.serve(dir.path());
    let mut h = Harness::open(dir.path(), alone());
    let id = h.window.id();
    let first = h.window.root().read(&h.cx).tab_ids()[0];
    assert_eq!(daemon.asked_about("todo.txt"), 1);
    let elsewhere = fixture().parent().unwrap().to_path_buf();
    h.cx.dispatch_action(id, &OpenPlaceInNewTab(Location::Dir(elsewhere)));
    h.cx.run_until_idle();
    (dir, daemon, h, first)
}

#[test]
fn another_tab_moving_on_keeps_a_syncing_file_watched() {
    let (_dir, daemon, mut h, _) = syncing_beside_another_tab(3);
    h.settle();
    assert_eq!(daemon.asked_about("todo.txt"), 4, "asked until it was done");
}

#[test]
fn a_closed_tab_leaves_nothing_watched() {
    let (_dir, daemon, mut h, first) = syncing_beside_another_tab(3);
    let id = h.window.id();
    h.cx.dispatch_action(id, &CloseTabWithId(first));
    h.settle();
    assert_eq!(daemon.asked_about("todo.txt"), 1);
}

#[test]
fn a_link_is_asked_of_the_daemon_and_a_refusal_is_said() {
    let dir = daemon_dir();
    let daemon = Daemon::default();
    daemon.serve(dir.path());
    let link = dropbox::share_link(dir.path(), &fixture().join("Notes.md")).unwrap();
    assert_eq!(link, "https://www.dropbox.com/s/abc/Notes.md");
    let mut h = Harness::new(dir.path());
    assert!(h.has("dropbox-synced-Notes.md"));
    assert!(h.linkable("Notes.md"));
    h.copy_link();
    assert!(h.alerts.0.borrow().is_empty());
    assert!(h.linkable("todo.txt"));
    h.copy_link();
    assert_eq!(*h.alerts.0.borrow(), ["Could not get a Dropbox link: not shared"]);
    let asked = daemon.heard.lock().unwrap().iter().filter(|(n, _)| n == "get_shared_link").count();
    assert_eq!(asked, 3);
}

#[test]
fn without_a_daemon_nothing_shows() {
    let dir = daemon_dir();
    let mut h = Harness::new(dir.path());
    assert!(!h.has("dropbox-synced-Notes.md"));
    assert!(!h.linkable("Notes.md"));
}
