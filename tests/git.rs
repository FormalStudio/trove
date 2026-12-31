//! Tier 1: Git states on rows and tiles and in columns, and the branch in the status bar, over
//! repositories made here with no configuration but their own.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nd::prelude::*;
use nd::test::{Size, TestApp};
use nd::virtual_list::ListProps;
use trove::actions::*;
use trove::keys::ColumnsView;
use trove::{Root, Tab, git};

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// The fixture's Documents as a repository.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = trove::demo_root_in(dir.path());
        repository(&root.join("Documents"));
        let mut cx = TestApp::new();
        let start = root.join("Documents");
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.set_global(git::Config { on: true });
            cx.new(|cx| Root::new(trove::Start::Path(start), window, cx))
        });
        let mut h = Self { cx, window, root, _dir: dir };
        h.settle();
        h
    }

    fn settle(&mut self) {
        self.cx.run_until_idle();
        self.window.root().clone().update(&mut self.cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        self.cx.run_until_idle();
    }

    fn tab(&self) -> Entity<Tab> {
        self.window.root().read(&self.cx).active_tab().clone()
    }

    /// Waits for one answer about each folder shown.
    fn hear(&mut self) {
        self.tab().update(&mut self.cx, |t, cx| t.drain_git(Duration::from_secs(5), cx));
        self.cx.run_until_idle();
    }

    fn act(&mut self, action: impl Action) {
        let id = self.window.id();
        self.cx.dispatch_action(id, &action);
        self.settle();
    }

    fn has(&mut self, test_id: &str) -> bool {
        let id = self.window.id();
        // No window lays the columns out here, and one without a height draws two rows.
        for list in ["column-0", "column-1"] {
            let Some(node) = nd::test::by_test_id(&mut self.cx, id, list) else { continue };
            let props = self.cx.backend().props(node.id).unwrap();
            if let Some(list) = props.downcast_ref::<ListProps>() {
                list.handle.0.borrow_mut().set_viewport(900., 2000.);
            }
        }
        self.tab().update(&mut self.cx, |_, cx| cx.notify());
        self.settle();
        nd::test::by_test_id(&mut self.cx, id, test_id).is_some()
    }

    fn assert_has(&mut self, test_id: &str) {
        assert!(self.has(test_id), "no `{test_id}` in\n{}", self.cx.semantic_tree().snapshot());
    }
}

fn run(dir: &Path, args: &[&str]) {
    let run = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(run.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&run.stderr));
}

/// `pair` and `fresh` hold two files each: a table draws no more rows without a window.
fn repository(dir: &Path) {
    run(dir, &["init", "-q", "-b", "trunk"]);
    for folder in ["code/deep", "pair", "fresh"] {
        fs::create_dir_all(dir.join(folder)).unwrap();
    }
    for name in ["changed.txt", "pair/staged.txt", "pair/changed.txt", "code/deep/in.rs", "code/deep/also.rs"] {
        fs::write(dir.join(name), "a").unwrap();
    }
    run(dir, &["add", "changed.txt", "pair", "code"]);
    fs::write(dir.join("changed.txt"), "longer").unwrap();
    fs::write(dir.join("pair/changed.txt"), "longer").unwrap();
    fs::write(dir.join("code/deep/in.rs"), "longer").unwrap();
    fs::write(dir.join("fresh/new.txt"), "a").unwrap();
    fs::write(dir.join("fresh/out.log"), "a").unwrap();
    fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
}

#[test]
fn rows_and_tiles_carry_the_state_after_the_names() {
    let mut h = Harness::new();
    let docs = h.root.join("Documents");
    // Listed, and nothing heard yet.
    assert!(h.has("file-code"));
    assert!(!h.has("git-modified-code"));
    h.hear();
    h.assert_has("git-modified-code");
    for (folder, marks) in
        [("pair", ["staged-staged.txt", "modified-changed.txt"]), ("fresh", ["untracked-new.txt", "ignored-out.log"])]
    {
        h.act(GoTo(docs.join(folder)));
        h.hear();
        for mark in marks {
            h.assert_has(&format!("git-{mark}"));
        }
    }
    h.act(GoTo(docs));
    h.hear();
    h.act(GridView);
    h.assert_has("git-modified-code");
}

#[test]
fn a_change_is_read_again_and_leaving_drops_the_folder() {
    let mut h = Harness::new();
    let docs = h.root.join("Documents");
    h.act(GoTo(docs.join("fresh")));
    h.hear();
    h.assert_has("git-untracked-new.txt");
    // Only the index changes.
    run(&docs, &["add", "fresh/new.txt"]);
    h.hear();
    h.assert_has("git-staged-new.txt");
    assert!(!h.has("git-untracked-new.txt"));

    h.act(GoTo(h.root.clone()));
    h.hear();
    assert!(!h.has("status-branch"));
    assert!(!h.has("git-modified-Documents"), "the folder around a repository is not in it");
}

#[test]
fn the_branch_is_in_the_status_bar() {
    let mut h = Harness::new();
    assert!(!h.has("status-branch"));
    h.hear();
    h.assert_has("status-branch");
    assert!(h.cx.semantic_tree().snapshot().contains("trunk"));
}

#[test]
fn columns_beside_the_tab_carry_states_too() {
    let mut h = Harness::new();
    h.act(ColumnsView);
    h.act(GoTo(h.root.join("Documents/code")));
    // The columns are lined up when they are drawn.
    h.has("");
    h.tab().update(&mut h.cx, |t, cx| t.drain_columns(Duration::from_secs(5), cx));
    h.hear();
    h.assert_has("git-modified-deep");
    h.assert_has("git-modified-changed.txt");
}
