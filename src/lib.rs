//! Trove: a file manager on NativeDesktop. The window is `root::Root`; each tab is a
//! `tab::Tab` holding its own listing.

pub mod actions;
pub mod app_chooser;
pub mod app_menu;
mod archives;
pub mod arrange;
pub mod batch_rename;
mod columns;
mod conflict;
mod demo;
mod details;
pub mod drives;
pub mod dropbox;
pub mod du_cli;
mod emblems;
mod env;
mod extras;
// nd-allow(cfg-target-os): FileManager1 is a D-Bus service, and only Linux desktops have the bus.
#[cfg(target_os = "linux")]
pub mod file_manager;
mod fileops;
pub mod filewatch;
pub mod folder_views;
mod format;
pub mod git;
// nd-allow(cfg-target-os): only the Linux preview draws a page itself.
#[cfg(target_os = "linux")]
mod html;
mod icons;
pub mod keys;
mod location;
mod marks;
pub mod menus;
pub mod ops;
mod pathbar;
pub mod picker;
// nd-allow(cfg-target-os): the FileChooser portal backend exists only under xdg-desktop-portal.
#[cfg(target_os = "linux")]
pub mod portal;
mod presses;
mod preview;
pub mod properties;
mod pump;
mod quicklook;
mod results;
mod root;
mod rows;
mod search;
pub mod send;
mod session;
pub mod settings;
mod sidebar;
mod status;
mod sysicons;
mod tab;
pub mod templates;
mod theme;
mod thumbs;
mod trace;
mod trash;
mod treemap;
pub mod usage;
pub mod zoom;

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use nd::prelude::*;

pub use location::Location;
pub use root::{Place, Root, Start};
pub use tab::{Load, RENAME_FIELD, Rename, Tab, View, row_id, stem_chars};
pub use theme::map_colors;
pub use trash::TrashInfo;

pub use columns::Columns;
pub use preview::{Item, Loaded, Preview};
pub use quicklook::QuickLook;
pub use results::{Results, Scope};
pub use thumbs::{drain as drain_thumbnails, thumbnail};

pub fn app() -> Application {
    Application::new(nd::manifest!())
}

struct Bound;

/// Registers the icons and key bindings, once per app.
pub fn init(cx: &mut App) {
    icons::init();
    if !cx.has_global::<Bound>() {
        actions::bind(cx);
        keys::bind(cx);
        app_menu::bind(cx);
        app_menu::set_menu_bar(cx, false, false);
        presses::init();
        cx.on_quit(|_| archives::clear());
        cx.set_global(Bound);
    }
}

fn minimum_width() -> f32 {
    if theme::adwaita() { 480. } else { 640. }
}

/// Opens a window. Under `TROVE_DEMO=1` it shows the demo fixture, wherever `start` points.
pub fn open(cx: &mut App, start: Start) -> WindowHandle<Root> {
    init(cx);
    let preview = if demo::enabled() { None } else { session::load(cx).preview };
    open_with_preview(cx, start, preview)
}

/// [`open`] with the preview button as the user left it in the window this one comes from.
pub(crate) fn open_with_preview(cx: &mut App, start: Start, preview: Option<bool>) -> WindowHandle<Root> {
    init(cx);
    let start = if demo::enabled() { demo_start(start) } else { start };
    let (start, (w, h)) = restore(start, cx);
    let options = WindowOptions::main("main")
        .title("Trove")
        .size(size(px(w), px(h)))
        .min_size(size(px(minimum_width()), px(400.)))
        .takes_file_moves();
    let window = cx.open_window(options, move |window, cx| {
        cx.new(|cx| {
            let mut root = Root::new(start, window, cx);
            root.set_preview_choice(preview, cx);
            root
        })
    });
    focus_listing(window.clone(), 30);
    window
}

/// A window picking files for another app; `done` gets the outcome once, when the user
/// accepts or cancels.
pub fn open_picker(
    cx: &mut App,
    request: picker::Request,
    done: impl FnOnce(picker::Outcome, &mut App) + 'static,
) -> WindowHandle<Root> {
    init(cx);
    let mut options = WindowOptions::main("picker")
        .title(request.window_title())
        .size(size(px(960.), px(620.)))
        .min_size(size(px(minimum_width()), px(400.)))
        .takes_file_moves();
    if let Some(parent) = request.parent() {
        options = options.child_of(parent);
        if request.modal {
            options = options.modal();
        }
    }
    let done: picker::Done = Box::new(done);
    let window = cx.open_window(options, move |window, cx| cx.new(|cx| Root::picking(request, done, window, cx)));
    focus_listing(window.clone(), 30);
    window
}

/// Gives the listing the keys once the window's first frames have mounted it: a focus asked
/// for while the window is being built finds nothing to land on yet.
fn focus_listing(window: WindowHandle<Root>, tries: u8) {
    if !pump::live() || tries == 0 {
        return;
    }
    nd::system::spawn(async {}, move |_, cx| {
        let target = window.root().read(cx).first_focus(cx);
        if !cx.focus_id(window.id(), target) {
            focus_listing(window, tries - 1);
        }
    });
}

/// A window on the demo fixture, for tests and the appearance audit, with the first listing
/// already applied.
pub fn open_demo(cx: &mut App) -> WindowHandle<Root> {
    let root = demo_root();
    let window = open(cx, Start::Path(root));
    window.root().clone().update(cx, |r, cx| r.drain(Duration::from_secs(5), cx));
    window
}

pub fn open_panes_demo(cx: &mut App) -> nd::core::WindowId {
    let home = demo_root();
    init(cx);
    let options = WindowOptions::main("main.panes").size(size(px(1100.), px(750.)));
    let window = cx.open_window(options, move |window, cx| {
        cx.new(|cx| {
            let mut r = Root::new(Start::Path(home.clone()), window, cx);
            r.toggle_split(window, cx);
            r.active_tab().update(cx, |t, cx| t.navigate(Location::Dir(home.join("Documents")), window, cx));
            r.toggle_terminal(window, cx);
            r
        })
    });
    window.root().update(cx, |r, cx| r.drain(Duration::from_secs(5), cx));
    window.id()
}

/// The conflict sheet over a demo window, for the appearance audit: a download meeting a
/// file of the same kind in Documents.
pub fn open_conflict_demo(cx: &mut App) -> nd::core::WindowId {
    let parent = open_demo(cx);
    let root = demo::root();
    let ask = ops::Ask {
        job: trove_ops::JobId(0),
        source: root.join("Downloads/trove-0.1.0.tar.gz"),
        existing: root.join("Documents/Roadmap.pptx"),
    };
    let sheet = conflict::open(cx, parent.id(), ask);
    ops::run_deferred(cx);
    sheet.id()
}

/// The preview window on a folder, with its information loaded for the appearance audit.
pub fn open_quicklook_demo(cx: &mut App) -> nd::core::WindowId {
    let parent = open_demo(cx);
    let tab = parent.root().read(cx).active_tab().clone();
    tab.update(cx, |t, cx| t.select_names(&["Documents"], cx));
    let preview = parent.root().read(cx).quicklook().clone();
    preview.update(cx, |q, cx| {
        q.show(&tab, cx);
        q.drain(Duration::from_secs(5), cx);
    });
    ops::run_deferred(cx);
    cx.flush_effects();
    preview.read(cx).window_id(cx).unwrap_or(parent.id())
}

/// Preferences over a demo window, for the appearance audit.
pub fn open_preferences_demo(cx: &mut App) -> nd::core::WindowId {
    let parent = open_demo(cx);
    app_menu::open_preferences(cx).map_or(parent.id(), |w| w.id())
}

/// The keyboard shortcuts sheet over a demo window, for the appearance audit.
pub fn open_shortcuts_demo(cx: &mut App) -> nd::core::WindowId {
    let parent = open_demo(cx);
    app_menu::open_shortcuts(cx, parent.id(), false).id()
}

/// A save picker over the demo fixture, for the appearance audit: the name field, the filter
/// and the buttons under the listing.
pub fn open_picker_demo(cx: &mut App) -> nd::core::WindowId {
    let root = demo_root();
    let mut folder = root.join("Documents").into_os_string().into_encoded_bytes();
    folder.push(0);
    let filter = |name: &str, glob: &str| picker::Filter { name: name.into(), patterns: vec![(0, glob.into())] };
    let request = picker::Request {
        mode: picker::Mode::Save,
        current_folder: Some(folder),
        current_name: Some("Notes.md".into()),
        filters: vec![filter("Markdown", "*.md"), filter("All files", "*")],
        ..picker::Request::default()
    };
    let window = open_picker(cx, request, |_, _| {});
    window.root().clone().update(cx, |r, cx| r.drain(Duration::from_secs(5), cx));
    window.id()
}

/// Writes the demo fixture and makes it the home, Recent and places for this process; returns
/// its root.
pub fn demo_root() -> PathBuf {
    let root = demo::ensure().unwrap_or_else(|e| {
        eprintln!("trove: writing the demo fixture: {e}");
        demo::root()
    });
    env::use_demo(&root);
    root
}

/// The demo fixture written under `dir` and made this process's home, for tests that change
/// files and so cannot share the fixture other tests read.
pub fn demo_root_in(dir: &std::path::Path) -> PathBuf {
    let root = dir.join("trove-demo");
    if let Err(e) = demo::ensure_at(root.clone()) {
        eprintln!("trove: writing the demo fixture: {e}");
    }
    env::use_demo(&root);
    root
}

/// A launch with no path reopens the last session's tabs and window size. The demo always
/// starts fresh.
fn restore(start: Start, cx: &mut App) -> (Start, (f32, f32)) {
    const SIZE: (f32, f32) = (1100., 700.);
    if start != Start::Home || env::get().demo {
        return (start, SIZE);
    }
    let session = session::load(cx);
    if session.tabs.is_empty() {
        return (start, SIZE);
    }
    let size =
        if session.width >= minimum_width() && session.height >= 400. { (session.width, session.height) } else { SIZE };
    (Start::Restore(session), size)
}

fn demo_start(start: Start) -> Start {
    let root = demo_root();
    match start {
        Start::Path(p) if p.starts_with(&root) => Start::Path(p),
        _ => Start::Path(root),
    }
}

/// A launcher passes `%U` as `file://` URIs; a shell passes plain paths.
fn arg_path(arg: std::ffi::OsString) -> PathBuf {
    let Some(rest) = arg.as_encoded_bytes().strip_prefix(b"file://") else { return PathBuf::from(arg) };
    let rest = rest.strip_prefix(b"localhost").unwrap_or(rest);
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        match (rest[i], rest.get(i + 1).copied().and_then(hex), rest.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push(hi << 4 | lo);
                i += 3;
            }
            (b, ..) => {
                out.push(b);
                i += 1;
            }
        }
    }
    PathBuf::from(trove_fs::os::os_string_from_bytes(out))
}

/// "Show in folder" for `items`: a tab for each folder they are in, in the order the first of
/// each comes, with that folder's items selected.
pub fn items_by_folder(items: Vec<PathBuf>) -> Vec<Place> {
    let mut places: Vec<Place> = Vec::new();
    for item in items {
        let Some(folder) = item.parent().filter(|_| item.file_name().is_some()) else {
            places.push(Place::Path(item));
            continue;
        };
        let found = places.iter_mut().find_map(|p| match p {
            Place::Items { folder: f, items } if f == folder => Some(items),
            _ => None,
        });
        match found {
            Some(items) => {
                if !items.contains(&item) {
                    items.push(item);
                }
            }
            None => places.push(Place::Items { folder: folder.to_path_buf(), items: vec![item] }),
        }
    }
    places
}

/// Where a launch starts, and the items to open the Properties sheet on over it (`trove
/// --usage <folder>` never gets here: it opens the Disk Usage window alone): `trove
/// --select <item>...` shows items in their folders, `trove --properties <item>...` too with
/// the sheet over them, `trove <path>...` opens a tab on each, nothing reopens the last session.
pub fn start_from(args: Vec<std::ffi::OsString>) -> (Start, Vec<PathBuf>) {
    let flag = args.first().and_then(|a| a.to_str()).filter(|a| matches!(*a, "--select" | "--properties"));
    let (items, properties) = (flag.is_some(), flag == Some("--properties"));
    let paths: Vec<PathBuf> = args
        .into_iter()
        .skip(usize::from(items))
        .map(|a| std::path::absolute(arg_path(a)).unwrap_or_default())
        .collect();
    let start = start_for(items, paths.clone());
    (start, if properties { paths } else { Vec::new() })
}

/// A window on `paths`: with `items`, each shown selected in its folder; otherwise a tab on
/// each. None starts at home.
pub(crate) fn start_for(items: bool, paths: Vec<PathBuf>) -> Start {
    match (items, paths.len()) {
        (_, 0) => Start::Home,
        (true, _) => Start::Places(items_by_folder(paths)),
        (false, 1) => paths.into_iter().next().map_or(Start::Home, Start::Path),
        (false, _) => Start::Places(paths.into_iter().map(Place::Path).collect()),
    }
}

const HELP: &str = "Usage: trove [path...]
       trove --select <item>...
       trove --properties <item>...
       trove --usage [folder]
       trove du [--help] [folder]";

/// What an option is answered with in the terminal, with no window: `Err` for one there is not.
/// A file whose name starts with a dash opens as `./--name`.
pub fn answer(option: &str) -> Option<Result<String, String>> {
    match option {
        "--version" | "-V" => Some(Ok(concat!("trove ", env!("CARGO_PKG_VERSION")).to_owned())),
        "--help" | "-h" => Some(Ok(HELP.to_owned())),
        "--select" | "--properties" => None,
        other => other.starts_with("--").then(|| Err(format!("unknown option {other}\n\n{HELP}"))),
    }
}

/// Before the app starts: a text already on screen keeps its language.
fn choose_language() {
    trove_i18n::init();
    nd::texts::translate_with(trove_i18n::framework);
}

pub fn run() -> nd::Result<()> {
    // In a helper process this does not return.
    let app = app();
    match std::env::args_os().nth(1).as_deref().and_then(|a| a.to_str()) {
        Some("--pick") => return run_picker(app),
        // nd-allow(cfg-target-os): see the portal module.
        #[cfg(target_os = "linux")]
        Some("--portal") => {
            choose_language();
            if let Err(e) = portal::run() {
                eprintln!("trove: portal: {e}");
                std::process::exit(1);
            }
            return Ok(());
        }
        Some("du") => std::process::exit(du_cli::run(std::env::args_os().skip(2).collect())),
        Some("--usage") => {
            choose_language();
            trace::init();
            pump::set_live();
            let mut args: Vec<_> = std::env::args_os().skip(2).collect();
            let dev = args.iter().any(|a| a == "--dev");
            args.retain(|a| a != "--dev");
            let root = args.into_iter().next().map_or_else(|| env::get().home.clone(), arg_path);
            let root = std::path::absolute(&root).unwrap_or(root);
            return app.run(move |cx| {
                let window = usage::open(cx, root.clone());
                if dev {
                    window.root().clone().update(cx, |v, cx| v.set_developer(true, cx));
                }
            });
        }
        // nd-allow(cfg-target-os): see the file_manager module.
        #[cfg(target_os = "linux")]
        Some("--file-manager") => {
            choose_language();
            trace::init();
            pump::set_live();
            return app.run(|cx| {
                init(cx);
                file_manager::start(cx, true);
            });
        }
        Some(option) => match answer(option) {
            Some(Ok(text)) => {
                let _ = writeln!(std::io::stdout(), "{text}");
                return Ok(());
            }
            Some(Err(why)) => {
                eprintln!("trove: {why}");
                std::process::exit(2);
            }
            None => {}
        },
        None => {}
    }
    choose_language();
    trace::init();
    pump::set_live();
    let (start, properties) = start_from(std::env::args_os().skip(1).collect());
    app.run(move |cx| {
        let window = open(cx, start.clone());
        if !properties.is_empty() {
            properties::open(cx, window.id(), properties.clone());
        }
        // nd-allow(cfg-target-os): see the file_manager module.
        #[cfg(target_os = "linux")]
        file_manager::start(cx, false);
    })
}

/// `trove --pick`: the request as JSON on stdin, the outcome as one JSON line on stdout.
fn run_picker(app: Application) -> nd::Result<()> {
    use std::io::Read;
    choose_language();
    let mut input = Vec::new();
    let request = std::io::stdin()
        .read_to_end(&mut input)
        .map_err(|e| e.to_string())
        .and_then(|_| serde_json::from_slice::<picker::Request>(&input).map_err(|e| e.to_string()));
    let request = match request {
        Ok(r) => r,
        Err(e) => {
            eprintln!("trove: reading the pick request: {e}");
            std::process::exit(2);
        }
    };
    trace::init();
    pump::set_live();
    app.run(move |cx| {
        let window = std::rc::Rc::new(std::cell::Cell::new(None));
        let id = window.clone();
        let handle = open_picker(cx, request, move |outcome, cx| {
            let mut out = std::io::stdout().lock();
            let written = serde_json::to_string(&outcome)
                .map_err(std::io::Error::other)
                .and_then(|line| writeln!(out, "{line}").and_then(|_| out.flush()));
            if let Err(e) = written {
                eprintln!("trove: answering the pick: {e}");
            }
            if let Some(id) = id.get() {
                cx.close_window(id);
            }
        });
        window.set(Some(handle.id()));
    })
}

#[cfg(test)]
mod arg_tests {
    use super::arg_path;
    use std::path::PathBuf;

    #[test]
    fn file_uris_decode_and_paths_pass_through() {
        assert_eq!(arg_path("file:///home/a%20b/%C3%A9".into()), PathBuf::from("/home/a b/é"));
        assert_eq!(arg_path("file://localhost/tmp/x".into()), PathBuf::from("/tmp/x"));
        assert_eq!(arg_path("/tmp/100%".into()), PathBuf::from("/tmp/100%"));
        assert_eq!(arg_path("file:///tmp/100%".into()), PathBuf::from("/tmp/100%"));
    }
}
