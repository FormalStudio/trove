#![cfg(not(any(target_os = "macos", windows)))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 1: "Open with" on the menu the platform is asked for, against desktop files of the
//! fixture's own. One test, since it points this process's `XDG_*` and `FLATPAK_*` at them.

use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::time::Duration;

use nd::components::services::{AlertCallback, Chrome, ChromeServices, OpenCallback, SaveCallback};
use nd::components::{
    Alert, AlertResponse, ContextMenu, ContextMenuRequested, Menu, MenuImage, MenuItem, OpenDialog, SaveDialog,
};
use nd::core::{NodeId, WindowId};
use nd::prelude::*;
use nd::test::{Size, TestApp, by_test_id};
use trove::Root;

#[derive(Default)]
struct Platform {
    menus: RefCell<Vec<ContextMenu>>,
}

impl ChromeServices for Platform {
    fn set_menus(&self, _: &mut App, _: Vec<Menu>) {}
    fn show_context_menu(&self, _: &mut App, _: WindowId, _: NodeId, _: f32, _: f32, menu: ContextMenu) {
        self.menus.borrow_mut().push(menu);
    }
    fn alert(&self, cx: &mut App, _: WindowId, _: Alert, done: AlertCallback) {
        done(AlertResponse::Button(0), cx);
    }
    fn open_dialog(&self, cx: &mut App, _: WindowId, _: OpenDialog, done: OpenCallback) {
        done(None, cx);
    }
    fn save_dialog(&self, cx: &mut App, _: WindowId, _: SaveDialog, done: SaveCallback) {
        done(None, cx);
    }
}

/// The entries under "Open with": a heading behind `#`, an app with its icon in brackets, a disabled
/// entry in parentheses.
fn open_with(menu: &ContextMenu) -> Vec<String> {
    let apps = menu.items.iter().find_map(|item| match item {
        MenuItem::Submenu(m) if &*m.title == "Open with" => Some(m),
        _ => None,
    });
    let entries = apps.expect("Open with").items.iter().filter_map(|item| match item {
        MenuItem::Heading(label) => Some(format!("# {label}")),
        MenuItem::Action { label, image: Some(MenuImage::App(icon)), .. } => Some(format!("{label} [{icon}]")),
        MenuItem::Action { label, enabled: true, .. } => Some(label.to_string()),
        MenuItem::Action { label, .. } => Some(format!("({label})")),
        _ => None,
    });
    entries.collect()
}

#[test]
fn the_first_menu_on_a_file_lists_its_apps() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let apps = dir.path().join("share/applications");
    fs::create_dir_all(&apps).unwrap();
    for (id, name, icon) in [("edit", "Edit", ""), ("write", "Write", "Icon=org.example.Write\n")] {
        let entry =
            format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\n{icon}MimeType=text/plain;\n");
        fs::write(apps.join(format!("{id}.desktop")), entry).unwrap();
    }
    let unlisted =
        "[Desktop Entry]\nType=Application\nName=Quiet\nExec=quiet %f\nNoDisplay=true\nMimeType=text/html;\n";
    fs::write(apps.join("quiet.desktop"), unlisted).unwrap();
    let defaults = "[Default Applications]\ntext/plain=write.desktop\ntext/html=quiet.desktop\n";
    fs::write(apps.join("mimeapps.list"), defaults).unwrap();
    // SAFETY: the only test of this process, and nothing it started reads the environment yet.
    unsafe {
        std::env::set_var("XDG_DATA_DIRS", dir.path().join("share"));
        for unset in ["XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CONFIG_DIRS", "FLATPAK_USER_DIR", "FLATPAK_SYSTEM_DIR"] {
            std::env::set_var(unset, dir.path().join("missing"));
        }
    }

    let work = trove::demo_root_in(dir.path()).join("work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("notes.txt"), "notes").unwrap();
    fs::write(work.join("page.html"), "<!doctype html><title>page</title>").unwrap();
    fs::write(work.join("thing.zzz"), [0, 1, 2]).unwrap();
    let platform = Rc::new(Platform::default());
    let mut cx = TestApp::new();
    cx.set_global(Chrome(platform.clone()));
    let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
        trove::init(cx);
        cx.new(|cx| Root::new(trove::Start::Path(work), window, cx))
    });
    let settle = |cx: &mut TestApp| {
        for _ in 0..3 {
            cx.run_until_idle();
            window.root().clone().update(cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        }
        cx.run_until_idle();
    };
    settle(&mut cx);

    let write = "Write [org.example.Write]";
    let other = "Other Application\u{2026}";
    let apps = vec!["# Default app", write, "# Recommended apps", "Edit []", other];
    let no_default = vec!["# Recommended apps", "Edit []", write, other];
    let none = vec!["(No apps for this type)", other];
    for (file, want) in [("notes.txt", apps), ("page.html", no_default), ("thing.zzz", none)] {
        let node = by_test_id(&mut cx, window.id(), &trove::row_id(file)).expect(file).id;
        cx.emit(node, ContextMenuRequested { node, x: 4., y: 4. });
        settle(&mut cx);
        let shown: Vec<_> = platform.menus.borrow_mut().drain(..).map(|m| open_with(&m)).collect();
        assert_eq!(shown, [want], "the one menu a right click on {file} opens");
    }
}
