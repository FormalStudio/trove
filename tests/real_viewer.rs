//! Tier 3: `trove --preview` as D-Bus starts it, on a bus of the test's own and in nd's private
//! headless labwc. The callers are other processes: this test over raw D-Bus, and itself again as
//! an app that calls `nd::system::quick_look`.
//!
//! Needs dbus-daemon, labwc and a render node. It opens real windows, so it runs only under
//! nextest or with `ND_REAL=1`.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use async_io::block_on;
use futures_lite::{FutureExt, StreamExt};
use nd::prelude::*;
use nd::system::{PreviewItem, on_quick_look, quick_look, quick_look_open};
use ndshell::labwc::Labwc;
use ndshell::wayland::{Modifier, VirtualInput, keys, window_parents};
use trove::viewer::{NAME, NAUTILUS_NAME, NAUTILUS_PATH, PATH};
use zbus::fdo::DBusProxy;
use zbus::zvariant::Value;
use zbus::{Connection, MatchRule, Message, MessageStream};

const DWERG: &str = "org.dwerg.FilePreview1";
const NAUTILUS: &str = "org.gnome.NautilusPreviewer2";
/// The variable that turns this test into an app that shows the files it lists.
const CALLER: &str = "TROVE_TEST_CALLER";

/// Set where that app has a second window and shows them over that one too.
const SECOND: &str = "TROVE_TEST_SECOND";

const LEFT: u32 = 105;
const RIGHT: u32 = 106;
const ENTER: u32 = 28;
/// Where Trove's window shows beside the preview over it, and the preview's own title bar.
const TROVE_BAR: (f64, f64) = (640., 20.);
const VIEWER_BAR: (f64, f64) = (640., 120.);
const RED: [u8; 3] = [200, 40, 40];
const BLUE: [u8; 3] = [40, 40, 200];

const DIRS: [(&str, &str); 5] = [
    ("HOME", "home"),
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_CACHE_HOME", "cache"),
];

fn real_allowed() -> bool {
    let allowed = std::env::var_os("NEXTEST").is_some() || std::env::var_os("ND_REAL").is_some_and(|v| v == "1");
    if !allowed {
        println!("skipped: opens real windows; run with ND_REAL=1");
    }
    allowed
}

fn bin() -> String {
    std::env::var("TROVE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_trove").to_owned())
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A child stopped by its pid when the test ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The compositor, and a bus that starts the viewer in it.
struct Desktop {
    // Before the compositor, so that the viewer the bus started has nobody left to serve.
    _bus: Running,
    address: String,
    labwc: Labwc,
    dir: tempfile::TempDir,
}

impl Desktop {
    /// `session` is the XDG_CURRENT_DESKTOP; `installed` is whether there is a viewer.
    fn start(session: &str, installed: bool) -> Self {
        let labwc = Labwc::start().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let at = |sub: &str| dir.path().join(sub);
        for sub in ["home", "config", "data", "state", "cache", "services"] {
            std::fs::create_dir_all(at(sub)).unwrap();
        }
        if installed {
            for name in [NAME, NAUTILUS_NAME] {
                let service = format!("[D-BUS Service]\nName={name}\nExec={} --preview\n", bin());
                std::fs::write(at("services").join(format!("{name}.service")), service).unwrap();
            }
        }
        let (socket, config) = (at("bus"), at("bus.conf"));
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <servicedir>{}</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                socket.display(),
                at("services").display(),
            ),
        )
        .unwrap();
        let address = format!("unix:path={}", socket.display());
        // The bus hands its environment to what it starts.
        let mut daemon = labwc.command("dbus-daemon");
        daemon.arg(format!("--config-file={}", config.display())).args(["--nofork", "--nopidfile"]);
        daemon.env("XDG_CURRENT_DESKTOP", session);
        for (key, sub) in DIRS {
            daemon.env(key, at(sub));
        }
        let bus = Running(daemon.stdin(Stdio::null()).spawn().expect("dbus-daemon runs"));
        until("the private bus listens", || std::os::unix::net::UnixStream::connect(&socket).is_ok());
        Self { _bus: bus, address, labwc, dir }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.path().join("home").join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn picture(&self, name: impl AsRef<Path>, (w, h): (u32, u32), color: [u8; 3]) -> PathBuf {
        let path = self.dir.path().join("home").join(name);
        image::RgbImage::from_pixel(w, h, image::Rgb(color)).save(&path).unwrap();
        path
    }

    fn caller(&self) -> Caller {
        let conn = block_on(zbus::connection::Builder::address(self.address.as_str()).unwrap().build()).unwrap();
        let rule = |interface: &'static str| {
            let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(interface).unwrap();
            block_on(MessageStream::for_match_rule(rule.build(), &conn, None)).unwrap()
        };
        Caller { signals: rule(DWERG), nautilus: rule(NAUTILUS), conn }
    }

    /// A mouse and keyboard. Made before the window: the first key of a new one can come before the
    /// window knows that there is a keyboard.
    fn input(&self) -> VirtualInput {
        VirtualInput::connect_socket(&self.labwc.wayland_socket(), (1280, 720)).unwrap()
    }

    fn titles(&self) -> Vec<String> {
        window_parents(&self.labwc.wayland_socket()).unwrap().into_iter().map(|(title, _)| title).collect()
    }

    fn wait_title(&self, title: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        while !self.titles().iter().any(|t| t == title) {
            assert!(Instant::now() < end, "no window {title:?}, but {:?}\n{}", self.titles(), self.labwc.log_tail());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_no_window(&self) {
        until("the preview closes", || self.titles().is_empty());
    }

    /// The viewer's pid while it has its name.
    fn viewer(&self) -> Option<u32> {
        let caller = self.caller();
        let bus = block_on(DBusProxy::new(&caller.conn)).unwrap();
        block_on(bus.get_connection_unix_process_id(NAME.try_into().unwrap())).ok()
    }

    /// Whether the viewer `pid` watches `folder`, by the kernel's list of its inotify watches.
    fn watches(&self, pid: u32, folder: &Path) -> bool {
        let inode = format!(" ino:{:x} ", std::fs::metadata(folder).unwrap().ino());
        let Ok(files) = std::fs::read_dir(format!("/proc/{pid}/fdinfo")) else { return false };
        files
            .flatten()
            .filter_map(|file| std::fs::read_to_string(file.path()).ok())
            .any(|about| about.lines().any(|line| line.starts_with("inotify") && line.contains(&inode)))
    }

    /// Whether the viewer `pid` still looks at a file or reads about one, by its threads.
    fn is_looking(&self, pid: u32) -> bool {
        let threads = std::fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten();
        let mut names = threads.filter_map(|thread| std::fs::read_to_string(thread.path().join("comm")).ok());
        names.any(|name| ["trove-work", "trove-preview"].contains(&name.trim()))
    }

    /// Waits until the file on screen, in `folder`, was looked at after its watch stood. False where
    /// no watch came.
    fn follows(&self, pid: u32, folder: &Path) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while !self.watches(pid, folder) {
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        until("it has looked at the file", || !self.is_looking(pid));
        true
    }

    fn folder(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join("home").join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// Whether a picture of that colour is on the screen.
    fn shows(&self, color: [u8; 3]) -> bool {
        let frame = ndshell::wayland::screenshot_socket(&self.labwc.wayland_socket()).unwrap();
        let is_it = |x, y| frame.rgb(x, y).iter().zip(color).all(|(is, was)| is.abs_diff(was) < 50);
        (0..frame.height).step_by(16).any(|y| (0..frame.width).step_by(16).any(|x| is_it(x, y)))
    }

    /// The title of the window that the one called `title` is over.
    fn parent(&self, title: &str) -> Option<String> {
        let windows = window_parents(&self.labwc.wayland_socket()).unwrap();
        windows.into_iter().find(|(t, _)| t == title)?.1
    }

    /// `program` in this session, as the bus would start it.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = self.labwc.command(program);
        command.env("DBUS_SESSION_BUS_ADDRESS", &self.address).stdin(Stdio::null());
        for (key, sub) in DIRS {
            command.env(key, self.dir.path().join(sub));
        }
        command
    }
}

fn uri(path: &Path) -> String {
    let escaped = |byte: &u8| match byte {
        b'/' | b'.' | b'-' | b'_' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => char::from(*byte).to_string(),
        _ => format!("%{byte:02X}"),
    };
    format!("file://{}", path.as_os_str().as_bytes().iter().map(escaped).collect::<String>())
}

/// Tells each time a program opens the file at `path`.
fn opens(path: &Path) -> (notify::RecommendedWatcher, std::sync::mpsc::Receiver<()>) {
    use notify::Watcher as _;
    use notify::event::{AccessKind, EventKind};
    let (tx, opened) = std::sync::mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if matches!(event.unwrap().kind, EventKind::Access(AccessKind::Open(_))) {
            let _ = tx.send(());
        }
    })
    .unwrap();
    watcher.watch(path, notify::RecursiveMode::NonRecursive).unwrap();
    (watcher, opened)
}

/// Makes the files as long as the longest and as old as the first, so that neither tells them apart.
fn make_alike(files: &[&Path]) {
    let about: Vec<_> = files.iter().map(|path| std::fs::metadata(path).unwrap()).collect();
    let long = about.iter().map(std::fs::Metadata::len).max().unwrap();
    for path in files {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_len(long).unwrap();
        file.set_modified(about[0].modified().unwrap()).unwrap();
    }
}

/// An app on the bus that speaks both interfaces.
struct Caller {
    conn: Connection,
    signals: MessageStream,
    nautilus: MessageStream,
}

impl Caller {
    fn try_show(&self, uris: &[String], index: u32, keep_open: bool) -> zbus::Result<Message> {
        let options = HashMap::from([("keep-open", Value::from(keep_open))]);
        block_on(self.conn.call_method(Some(NAME), PATH, Some(DWERG), "Show", &(uris, index, "", options)))
    }

    fn show(&self, files: &[&Path], index: u32) {
        let uris: Vec<String> = files.iter().map(|f| uri(f)).collect();
        self.try_show(&uris, index, true).unwrap();
    }

    /// What GNOME's interface says of the preview.
    async fn is_visible(&self) -> bool {
        let (of, body) = ("org.freedesktop.DBus.Properties", (NAUTILUS, "Visible"));
        let got = self.conn.call_method(Some(NAUTILUS_NAME), NAUTILUS_PATH, Some(of), "Get", &body).await;
        got.unwrap().body().deserialize::<Value>().unwrap().downcast::<bool>().unwrap()
    }

    fn close(&self) {
        block_on(self.conn.call_method(Some(NAME), PATH, Some(DWERG), "Close", &())).unwrap();
    }

    fn next(stream: &mut MessageStream, within: Duration) -> Option<Message> {
        block_on(async { stream.next().await.map(Result::unwrap) }.or(async {
            async_io::Timer::after(within).await;
            None
        }))
    }

    /// The next signal, as its name and what it holds.
    fn hears(&mut self) -> String {
        let message = Self::next(&mut self.signals, Duration::from_secs(10)).expect("a signal");
        let member = message.header().member().unwrap().to_string();
        let body = message.body();
        match member.as_str() {
            "Moved" => format!("Moved {}", body.deserialize::<u32>().unwrap()),
            _ => format!("{member} {}", body.deserialize::<String>().unwrap()),
        }
    }

    fn hears_nothing(&mut self) {
        let heard = Self::next(&mut self.signals, Duration::from_millis(400));
        assert!(heard.is_none(), "{heard:?}");
    }
}

#[test]
fn real_viewer_shows_steps_and_closes() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let (a, b) = (desktop.write("a.txt", b"one"), desktop.write("b c.txt", b"two"));
    let mut app = desktop.caller();
    app.show(&[&a, &b], 0);
    desktop.wait_title("a.txt");
    input.key(RIGHT, &[]).unwrap();
    assert_eq!(app.hears(), "Moved 1");
    desktop.wait_title("b c.txt");

    // The app's own selection moved along and it says so: nothing changes and nothing is told.
    app.show(&[&a, &b], 1);
    app.hears_nothing();
    desktop.wait_title("b c.txt");

    input.key(keys::SPACE, &[]).unwrap();
    assert_eq!(app.hears(), "Closed user");
    desktop.wait_no_window();

    // For an app that does not say that it follows, Space is a switch.
    for closes in [false, true] {
        app.try_show(&[uri(&a)], 0, false).unwrap();
        if closes {
            assert_eq!(app.hears(), "Closed user");
            desktop.wait_no_window();
        } else {
            desktop.wait_title("a.txt");
        }
    }
}

#[test]
fn real_viewer_belongs_to_one_app_at_a_time() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let (a, b) = (desktop.write("a.txt", b"one"), desktop.write("b.txt", b"two"));
    let (mut first, mut second) = (desktop.caller(), desktop.caller());
    first.show(&[&a], 0);
    desktop.wait_title("a.txt");
    second.close();
    first.hears_nothing();
    assert_eq!(desktop.titles(), ["a.txt"], "an app's Close closed another's");

    second.show(&[&b], 0);
    assert_eq!(first.hears(), "Closed replaced");
    desktop.wait_title("b.txt");
    first.close();
    second.hears_nothing();
    assert_eq!(desktop.titles(), ["b.txt"]);

    // The app goes, and what it showed with it. The other one is told nothing of it.
    drop(second);
    desktop.wait_no_window();
    first.hears_nothing();
}

#[test]
fn real_viewer_killed_starts_again() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let a = desktop.write("a.txt", b"one");
    let app = desktop.caller();
    app.show(&[&a], 0);
    desktop.wait_title("a.txt");
    let pid = desktop.viewer().expect("it has its name");
    assert!(Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap().success());
    desktop.wait_no_window();
    until("the bus sees it go", || desktop.viewer().is_none());
    app.show(&[&a], 0);
    desktop.wait_title("a.txt");
    assert_ne!(desktop.viewer().unwrap(), pid);
}

#[test]
fn real_viewer_takes_paths_of_every_kind() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let home = desktop.dir.path().join("home");
    let text = desktop.write("text.txt", b"one");
    let link = home.join("link.txt");
    std::os::unix::fs::symlink(&text, &link).unwrap();
    let broken = home.join("broken.txt");
    std::os::unix::fs::symlink(home.join("nowhere"), &broken).unwrap();
    let endless = home.join("endless.png");
    std::os::unix::fs::symlink("/dev/zero", &endless).unwrap();
    let pipe = home.join("pipe.png");
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let gone = home.join("gone.png");
    let folder = home.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let huge = desktop.write("huge.txt", b"one");
    std::fs::File::options().write(true).open(&huge).unwrap().set_len(1 << 30).unwrap();

    let mut app = desktop.caller();
    for path in [&link, &broken, &endless, &pipe, &gone, &folder, &huge] {
        app.show(&[path], 0);
        desktop.wait_title(path.file_name().unwrap().to_str().unwrap());
        std::thread::sleep(Duration::from_millis(300));
    }
    // After the one that ends nowhere it still answers, and holds none of them in memory.
    app.show(&[&text, &pipe], 0);
    desktop.wait_title("text.txt");
    app.hears_nothing();
    let resident = resident_mb(desktop.viewer().unwrap());
    assert!(resident < 700, "{resident} MB");

    let refused = [
        vec![],
        vec!["http://example.com/a.png".to_owned()],
        vec!["file://elsewhere/a.png".to_owned()],
        vec!["file:///a%00b".to_owned()],
        vec![uri(&text), "/etc/passwd".to_owned()],
    ];
    for uris in refused {
        let error = app.try_show(&uris, 0, true).unwrap_err();
        assert!(error.to_string().contains("InvalidArgs"), "{uris:?}: {error}");
    }
    assert!(app.try_show(&[uri(&text)], 1, true).is_err(), "no file at 1");
    app.hears_nothing();
    assert_eq!(desktop.titles(), ["text.txt"], "a refused call changed the preview");
}

#[test]
fn real_viewer_shows_the_second_file_while_the_first_loads() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let large = desktop.picture("large.png", (12_000, 9_000), RED);
    let text = desktop.write("text.txt", b"one");
    let mut app = desktop.caller();
    app.show(&[&large], 0);
    app.show(&[&text], 0);
    desktop.wait_title("text.txt");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(desktop.titles(), ["text.txt"], "the first file came back");
    assert!(!desktop.shows(RED), "the first file's picture came under the second's name");
    app.hears_nothing();
}

#[test]
fn real_viewer_speaks_nautilus_in_dwerg_alone() {
    if !real_allowed() {
        return;
    }
    {
        let desktop = Desktop::start("Dwerg", true);
        let mut input = desktop.input();
        let (a, b) = (desktop.write("a.txt", b"one"), desktop.write("b.txt", b"two"));
        let mut app = desktop.caller();
        let show = |app: &Caller, path: &Path, switch: bool| {
            let body = (uri(path), "", switch, "");
            let at = (Some(NAUTILUS_NAME), NAUTILUS_PATH, Some(NAUTILUS));
            block_on(app.conn.call_method(at.0, at.1, at.2, "ShowFile", &body)).unwrap();
        };
        let visible = |app: &Caller| block_on(app.is_visible());
        show(&app, &a, false);
        desktop.wait_title("a.txt");
        until("it says that it is there", || visible(&app));
        input.key(RIGHT, &[]).unwrap();
        let step = Caller::next(&mut app.nautilus, Duration::from_secs(10)).expect("the arrow");
        assert_eq!(step.header().member().unwrap().as_str(), "SelectionEvent");
        assert_eq!(step.body().deserialize::<u32>().unwrap(), 5, "GTK_DIR_RIGHT");
        show(&app, &b, false);
        desktop.wait_title("b.txt");
        show(&app, &b, true);
        desktop.wait_no_window();
        until("it says that it is gone", || !visible(&app));
    }
    let desktop = Desktop::start("GNOME", true);
    let a = desktop.write("a.txt", b"one");
    let app = desktop.caller();
    app.show(&[&a], 0);
    let bus = block_on(DBusProxy::new(&app.conn)).unwrap();
    let has = block_on(bus.name_has_owner(NAUTILUS_NAME.try_into().unwrap())).unwrap();
    assert!(!has, "it took the name of GNOME's previewer in GNOME");
}

/// Not a test: the app that [`Desktop::app`] starts.
#[test]
fn caller_app() {
    let Some(files) = std::env::var_os(CALLER) else { return };
    struct Main;
    impl Render for Main {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full()
        }
    }
    let files: Vec<PathBuf> = std::env::split_paths(&files).collect();
    trove::app()
        .run(move |cx| {
            let options = WindowOptions::main("caller").title("Caller").size(size(px(700.), px(500.)));
            let window = cx.open_window(options, |_, cx| cx.new(|_| Main)).id();
            std::mem::forget(on_quick_look(cx, |event, _| println!("event {event:?}")));
            let items = files.iter().map(|path| PreviewItem { path: path.clone(), source: None }).collect();
            // Once the window is there: a preview goes over it.
            nd::system::spawn(async_io::Timer::after(Duration::from_secs(1)), move |_, cx| {
                println!("shown {} {}", quick_look(window, items, 0, cx), quick_look_open());
            });
            if std::env::var_os(SECOND).is_none() {
                return;
            }
            let options = WindowOptions::main("second").title("Second").size(size(px(500.), px(400.)));
            let second = cx.open_window(options, |_, cx| cx.new(|_| Main)).id();
            let (tx, asked) = flume::bounded(1);
            std::thread::spawn(move || tx.send(std::io::stdin().read_line(&mut String::new()).unwrap()));
            nd::system::spawn(async move { asked.recv_async().await }, move |_, cx| {
                let items = files.iter().map(|path| PreviewItem { path: path.clone(), source: None }).collect();
                println!("again {}", quick_look(second, items, 0, cx));
            });
        })
        .unwrap();
}

impl Desktop {
    /// Another app, that shows `files` with nd's call once its window is there.
    fn app(&self, files: &[&Path]) -> (Running, std::sync::mpsc::Receiver<String>) {
        let mut app = self.command(std::env::current_exe().unwrap());
        app.args(["--exact", "caller_app", "--nocapture"]).env(CALLER, std::env::join_paths(files).unwrap());
        Self::listen(app)
    }

    fn listen(mut app: Command) -> (Running, std::sync::mpsc::Receiver<String>) {
        let mut app = Running(app.stdout(Stdio::piped()).spawn().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        let out = BufReader::new(app.0.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        (app, lines)
    }
}

fn says(lines: &std::sync::mpsc::Receiver<String>, what: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    while let Ok(line) = lines.recv_timeout(end.saturating_duration_since(Instant::now())) {
        if line.contains(what) {
            return;
        }
    }
    panic!("the app never said {what:?}");
}

#[test]
fn real_app_and_viewer_are_two_processes() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let (a, b) = (desktop.write("a.txt", b"one"), desktop.write("b.txt", b"two"));
    let (app, lines) = desktop.app(&[&a, &b]);
    says(&lines, "shown true true");
    desktop.wait_title("a.txt");
    assert_eq!(desktop.parent("a.txt").as_deref(), Some("Caller"), "the preview is not over the app's window");
    assert_ne!(desktop.viewer(), Some(app.0.id()));

    // The keys go to the preview: the focus came with the call.
    input.key(RIGHT, &[]).unwrap();
    says(&lines, "event Moved");
    desktop.wait_title("b.txt");
    drop(app);
    desktop.wait_no_window();
}

#[test]
fn real_app_shows_files_itself_without_a_viewer() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", false);
    let a = desktop.write("a.txt", b"one");
    let (_app, lines) = desktop.app(&[&a]);
    says(&lines, "shown true true");
    desktop.wait_title("a.txt");
    assert_eq!(desktop.viewer(), None);
}

#[test]
fn real_viewer_goes_to_the_other_window_of_an_app() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let (a, b) = (desktop.write("a.txt", b"one"), desktop.write("b.txt", b"two"));
    let mut app = desktop.command(std::env::current_exe().unwrap());
    app.args(["--exact", "caller_app", "--nocapture"]).env(SECOND, "1").stdin(Stdio::piped());
    app.env(CALLER, std::env::join_paths([&a, &b]).unwrap());
    let (mut app, lines) = Desktop::listen(app);
    says(&lines, "shown true");
    until("it is over the first", || desktop.parent("a.txt").as_deref() == Some("Caller"));
    writeln!(app.0.stdin.take().unwrap()).unwrap();
    says(&lines, "again true");
    until("it is over the second", || desktop.parent("a.txt").as_deref() == Some("Second"));
    assert_eq!(desktop.titles().iter().filter(|t| *t == "a.txt").count(), 1);
    input.key(RIGHT, &[]).unwrap();
    says(&lines, "event Moved");
    desktop.wait_title("b.txt");
}

#[test]
fn real_trove_shows_its_files_in_the_viewer() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let a = desktop.write("a.txt", b"one");
    std::thread::sleep(Duration::from_millis(20));
    desktop.write("b.txt", b"two");
    let trove = Running(desktop.command(bin()).arg("--select").arg(&a).spawn().unwrap());
    until("Trove's window", || desktop.titles().len() == 1);
    let own = desktop.titles().remove(0);
    let is_there = |title: &str| desktop.titles().iter().any(|t| t == title);
    // Until the listing is there, Space has no file to show.
    until("the preview of a.txt", || {
        input.key(keys::SPACE, &[]).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !is_there("a.txt") && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        is_there("a.txt")
    });
    let viewer = desktop.viewer().expect("Trove asked for no viewer");
    assert_ne!(viewer, trove.0.id());
    assert_eq!(desktop.parent("a.txt"), Some(own.clone()));

    // Its selection goes along: the next Space is on the file that the preview was left at.
    // The newest file is the first.
    input.key(LEFT, &[]).unwrap();
    desktop.wait_title("b.txt");
    input.key(keys::SPACE, &[]).unwrap();
    until("Space closes it", || desktop.titles() == [own.as_str()]);
    std::thread::sleep(Duration::from_millis(500));
    input.key(keys::SPACE, &[]).unwrap();
    desktop.wait_title("b.txt");

    // The window is the viewer's: it goes with that, and Trove's stays.
    assert!(Command::new("kill").args(["-9", &viewer.to_string()]).status().unwrap().success());
    until("the preview goes with the viewer", || desktop.titles() == [own.as_str()]);
}

#[test]
fn real_viewer_takes_files_that_come_at_once() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let files = ["a.txt", "b.txt", "c.txt", "d.txt"].map(|name| desktop.write(name, b"text"));
    let app = desktop.caller();
    for path in &files {
        let call = Message::method_call(NAUTILUS_PATH, "ShowFile").unwrap().destination(NAUTILUS_NAME).unwrap();
        let call = call.interface(NAUTILUS).unwrap().build(&(uri(path), "", false, "")).unwrap();
        block_on(app.conn.send(&call)).unwrap();
    }
    desktop.wait_title("d.txt");
    let answers = async {
        app.is_visible().await;
        app.conn.call_method(Some(NAME), PATH, Some(DWERG), "Close", &()).await.unwrap();
        true
    };
    let late = async {
        async_io::Timer::after(Duration::from_secs(10)).await;
        false
    };
    assert!(block_on(answers.or(late)), "it answers no more");
}

#[test]
fn real_viewer_tells_names_apart_that_are_no_text() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let name = |byte| std::ffi::OsString::from_vec(vec![b'x', byte, b'.', b'p', b'n', b'g']);
    let (red, blue) = (desktop.picture(name(0xff), (300, 300), RED), desktop.picture(name(0xfe), (300, 300), BLUE));
    let mut app = desktop.caller();
    app.show(&[&red, &blue], 0);
    until("the first", || desktop.shows(RED));
    std::thread::sleep(Duration::from_secs(1));
    assert!(desktop.shows(RED) && !desktop.shows(BLUE), "the second came under the first's name");
    input.key(RIGHT, &[]).unwrap();
    assert_eq!(app.hears(), "Moved 1");
    until("the second", || desktop.shows(BLUE));
}

#[test]
fn real_viewer_shows_a_file_as_it_is_now() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let first = desktop.write("a.txt", b"one");
    let folder = desktop.folder("beside");
    let next = desktop.picture("beside/b.png", (300, 300), RED);
    let mut app = desktop.caller();
    // It has what it showed of the second for as long as that is a step away.
    app.show(&[&first, &next], 1);
    until("the picture", || desktop.shows(RED));
    input.key(LEFT, &[]).unwrap();
    assert_eq!(app.hears(), "Moved 0");
    desktop.wait_title("a.txt");
    desktop.picture("beside/b.png", (320, 300), BLUE);
    input.key(RIGHT, &[]).unwrap();
    assert_eq!(app.hears(), "Moved 1");
    until("the new picture", || desktop.shows(BLUE));
    assert!(!desktop.shows(RED));

    assert!(desktop.follows(desktop.viewer().unwrap(), &folder));
    desktop.picture("beside/b.png", (300, 320), RED);
    until("the one after it", || desktop.shows(RED));
    std::fs::remove_file(&next).unwrap();
    assert_eq!(app.hears(), "Closed failed");
    desktop.wait_no_window();
}

/// A text and, beside it, a picture that the preview has read and that is still at hand.
struct Beside {
    input: VirtualInput,
    app: Caller,
    folder: PathBuf,
    next: PathBuf,
    pid: u32,
    desktop: Desktop,
}

impl Beside {
    fn start() -> Self {
        let desktop = Desktop::start("Dwerg", true);
        let input = desktop.input();
        let first = desktop.write("a.txt", b"one");
        let folder = desktop.folder("beside");
        let next = desktop.picture("beside/b.png", (300, 300), RED);
        let app = desktop.caller();
        app.show(&[&first, &next], 1);
        until("the picture", || desktop.shows(RED));
        let pid = desktop.viewer().unwrap();
        let mut it = Self { input, app, folder, next, pid, desktop };
        it.leave();
        it
    }

    fn step(&mut self, key: u32) {
        self.input.key(key, &[]).unwrap();
    }

    /// Back to the text, until nothing goes on about the picture.
    fn leave(&mut self) {
        self.step(LEFT);
        assert_eq!(self.app.hears(), "Moved 0");
        let is_let_go = || !self.desktop.watches(self.pid, &self.folder) && !self.desktop.is_looking(self.pid);
        until("it lets the second go", is_let_go);
    }

    /// To the picture and at once back, so that the look at it comes back while it is beside the
    /// screen, and then to it again.
    fn step_past(&mut self) {
        self.step(RIGHT);
        self.step(LEFT);
        assert_eq!([self.app.hears(), self.app.hears()], ["Moved 1", "Moved 0"]);
        until("the look at the second is over", || !self.desktop.is_looking(self.pid));
        self.step(RIGHT);
        assert_eq!(self.app.hears(), "Moved 1");
    }
}

/// The look is taken away from the UI, so it can be back before the step back as well. The order is
/// held in `a_look_that_is_back_after_a_step_past_the_file_counts`. This shows that the picture on
/// the screen is the new one either way.
#[test]
fn real_viewer_shows_a_file_as_it_is_after_a_step_past_it() {
    if !real_allowed() {
        return;
    }
    let mut it = Beside::start();
    std::fs::rename(it.desktop.picture("new.png", (300, 300), BLUE), &it.next).unwrap();
    it.step_past();
    until("the new picture", || it.desktop.shows(BLUE));
    assert!(!it.desktop.shows(RED));
}

#[test]
fn real_viewer_closes_on_a_file_deleted_before_a_step_past_it() {
    if !real_allowed() {
        return;
    }
    let mut it = Beside::start();
    std::fs::remove_file(&it.next).unwrap();
    it.step_past();
    assert_eq!(it.app.hears(), "Closed failed");
    it.desktop.wait_no_window();
}

#[test]
fn real_viewer_follows_a_file_that_was_away_as_it_came_up() {
    if !real_allowed() {
        return;
    }
    let mut it = Beside::start();
    let blue = it.desktop.picture("blue.png", (300, 300), BLUE);
    let away = it.desktop.dir.path().join("home/away.png");
    std::fs::rename(&it.next, &away).unwrap();
    it.step(RIGHT);
    assert_eq!(it.app.hears(), "Moved 1");
    // It waits a second for the file, and this is what it does meanwhile.
    let end = Instant::now() + Duration::from_millis(500);
    while !it.desktop.watches(it.pid, &it.folder) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::rename(&blue, &it.next).unwrap();
    until("the file that is back", || it.desktop.shows(BLUE));
    until("it has looked at the file", || !it.desktop.is_looking(it.pid));
    std::fs::rename(&away, &it.next).unwrap();
    until("the one put in its place", || it.desktop.shows(RED));
}

impl Desktop {
    /// Shows `path`, takes it away once the preview follows it by a watch on `watched`, and waits for
    /// the preview to close.
    fn closes_on(&self, path: &Path, watched: &Path, goes: impl FnOnce()) {
        let mut app = self.caller();
        app.show(&[path], 0);
        self.wait_title(path.file_name().unwrap().to_str().unwrap());
        let is_followed = self.follows(self.viewer().unwrap(), watched);
        goes();
        let heard = Caller::next(&mut app.signals, Duration::from_secs(10));
        let heard = heard.unwrap_or_else(|| panic!("{} is gone, and it stays; watched: {is_followed}", path.display()));
        assert_eq!(heard.body().deserialize::<String>().unwrap(), "failed");
        self.wait_no_window();
    }
}

#[test]
fn real_viewer_closes_on_a_folder_that_goes() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let folder = desktop.folder("in/folder");
    desktop.closes_on(&folder, &desktop.folder("in"), || std::fs::remove_dir(&folder).unwrap());
}

#[test]
fn real_viewer_closes_on_a_file_whose_folder_goes() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let (outer, inner) = (desktop.folder("outer"), desktop.folder("outer/inner"));
    let file = desktop.write("outer/inner/a.txt", b"one");
    let elsewhere = desktop.dir.path().join("home/elsewhere");
    for renamed in [&outer, &inner] {
        desktop.closes_on(&file, &inner, || std::fs::rename(renamed, &elsewhere).unwrap());
        std::fs::rename(&elsewhere, renamed).unwrap();
    }
}

/// The watch can see the file between the write and the time put back, and then the time alone tells
/// the two apart. That a stamp does without is nd's to test. This shows that the picture on the
/// screen is the new one either way.
#[test]
fn real_viewer_sees_a_file_rewritten_with_its_length_and_time_kept() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let folder = desktop.folder("beside");
    let shown = desktop.picture("beside/a.png", (300, 300), RED);
    let other = desktop.picture("other.png", (300, 300), BLUE);
    make_alike(&[&shown, &other]);
    let blue = std::fs::read(&other).unwrap();
    let written = std::fs::metadata(&shown).unwrap().modified().unwrap();
    let app = desktop.caller();
    app.show(&[&shown], 0);
    until("the picture", || desktop.shows(RED));
    let pid = desktop.viewer().unwrap();
    let file = std::fs::File::options().write(true).open(&shown).unwrap();
    assert!(desktop.follows(pid, &folder));
    file.write_all_at(&blue, 0).unwrap();
    file.set_modified(written).unwrap();
    until("the new picture", || desktop.shows(BLUE));
}

#[test]
fn real_viewer_shows_a_picture_that_changes_faster_than_it_is_read() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let folder = desktop.folder("beside");
    let shown = desktop.picture("beside/a.png", (300, 300), RED);
    let large = desktop.picture("large.png", (4000, 3000), BLUE);
    let app = desktop.caller();
    app.show(&[&shown], 0);
    until("the picture", || desktop.shows(RED));
    assert!(desktop.follows(desktop.viewer().unwrap(), &folder));
    let is_over = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let new = folder.join("new.png");
            while !is_over.load(std::sync::atomic::Ordering::Relaxed) {
                std::fs::copy(&large, &new).unwrap();
                std::fs::rename(&new, &shown).unwrap();
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        let end = Instant::now() + Duration::from_secs(40);
        let mut comes = false;
        while !comes && Instant::now() < end {
            comes = desktop.shows(BLUE);
        }
        is_over.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(comes, "it never shows what is written all the time");
    });
}

#[test]
fn real_viewer_asks_before_it_reads_a_file_that_grew() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let picture = desktop.picture("a.png", (300, 300), RED);
    let app = desktop.caller();
    app.show(&[&picture], 0);
    until("the picture", || desktop.shows(RED));
    let new = desktop.picture("new.png", (300, 300), BLUE);
    std::fs::File::options().write(true).open(&new).unwrap().set_len(250 << 20).unwrap();
    std::fs::rename(&new, &picture).unwrap();
    until("what it read goes", || !desktop.shows(RED));
    std::thread::sleep(Duration::from_secs(4));
    assert!(!desktop.shows(BLUE), "it read 250 MB unasked");
}

/// It is deleted after the viewer has looked at it again and before its watch stands.
#[test]
fn real_viewer_closes_on_a_file_deleted_as_it_comes_up() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let first = desktop.write("a.txt", b"one");
    let folder = desktop.folder("beside");
    let mut app = desktop.caller();
    let mut were_between = 0;
    for _ in 0..12 {
        let next = desktop.picture("beside/b.png", (300, 300), RED);
        let (_watcher, opened) = opens(&next);
        app.show(&[&first, &next], 0);
        desktop.wait_title("a.txt");
        opened.recv_timeout(Duration::from_secs(20)).expect("it reads the next file ahead");
        let pid = desktop.viewer().unwrap();
        input.key(RIGHT, &[]).unwrap();
        assert_eq!(app.hears(), "Moved 1");
        until("it has looked at the file", || !desktop.is_looking(pid));
        std::fs::remove_file(&next).unwrap();
        were_between += usize::from(!desktop.watches(pid, &folder));
        let heard = Caller::next(&mut app.signals, Duration::from_secs(10));
        let heard = heard.expect("the file is deleted, and it stays");
        assert_eq!(heard.body().deserialize::<String>().unwrap(), "failed");
        desktop.wait_no_window();
        if were_between == 3 {
            return;
        }
    }
    panic!("its watch stood too soon in all but {were_between}");
}

#[test]
fn real_viewer_reads_no_neighbour_that_grew_while_it_was_away() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let (a, c) = (desktop.write("a.txt", b"one"), desktop.write("c.txt", b"three"));
    let folder = desktop.dir.path().join("home/watched");
    std::fs::create_dir(&folder).unwrap();
    let b = desktop.picture("watched/b.png", (300, 300), RED);
    let (_watcher, opened) = opens(&b);
    let app = desktop.caller();
    app.show(&[&a, &b], 0);
    desktop.wait_title("a.txt");
    opened.recv_timeout(Duration::from_secs(20)).expect("it reads the next file ahead");
    std::thread::sleep(Duration::from_secs(1));
    app.show(&[&a, &c], 0);
    std::thread::sleep(Duration::from_secs(1));
    std::fs::File::options().write(true).open(&b).unwrap().set_len(210 << 20).unwrap();
    while opened.recv_timeout(Duration::from_millis(500)).is_ok() {}
    app.show(&[&a, &b], 0);
    assert!(opened.recv_timeout(Duration::from_secs(4)).is_err(), "it read 210 MB unasked");
}

#[test]
fn real_viewer_tells_a_file_from_one_put_in_its_place() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let first = desktop.write("a.txt", b"one");
    let (red, blue) = (desktop.picture("b.png", (300, 300), RED), desktop.picture("new.png", (300, 300), BLUE));
    make_alike(&[&red, &blue]);
    let mut app = desktop.caller();
    app.show(&[&first, &red], 1);
    until("the picture", || desktop.shows(RED));
    input.key(LEFT, &[]).unwrap();
    assert_eq!(app.hears(), "Moved 0");
    desktop.wait_title("a.txt");
    std::fs::rename(&blue, &red).unwrap();
    input.key(RIGHT, &[]).unwrap();
    assert_eq!(app.hears(), "Moved 1");
    until("the new picture", || desktop.shows(BLUE));
    assert!(!desktop.shows(RED));
}

#[test]
fn real_viewer_tells_nautilus_nothing_of_another_apps_window() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let (a, b) = (desktop.write("a.txt", b"one"), desktop.write("b.txt", b"two"));
    let (files, other) = (desktop.caller(), desktop.caller());
    let of = "org.freedesktop.DBus.Properties";
    let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(of).unwrap();
    let rule = rule.path(NAUTILUS_PATH).unwrap().build();
    let mut changes = block_on(MessageStream::for_match_rule(rule, &files.conn, None)).unwrap();
    let says = || {
        let got = files.conn.call_method(Some(NAUTILUS_NAME), NAUTILUS_PATH, Some(of), "GetAll", &NAUTILUS);
        let got = block_on(got).unwrap();
        let mut all = got.body().deserialize::<HashMap<String, zbus::zvariant::OwnedValue>>().unwrap();
        let visible: bool = all.remove("Visible").unwrap().try_into().unwrap();
        let parent: String = all.remove("ParentHandle").unwrap().try_into().unwrap();
        (visible, parent)
    };
    let show = (uri(&a), "wayland:caller1", false, "");
    block_on(files.conn.call_method(Some(NAUTILUS_NAME), NAUTILUS_PATH, Some(NAUTILUS), "ShowFile", &show)).unwrap();
    desktop.wait_title("a.txt");
    assert_eq!(says(), (true, "wayland:caller1".into()));
    while Caller::next(&mut changes, Duration::from_millis(300)).is_some() {}

    let options = HashMap::from([("keep-open", Value::from(true))]);
    let show = (vec![uri(&b)], 0u32, "wayland:other", options);
    block_on(other.conn.call_method(Some(NAME), PATH, Some(DWERG), "Show", &show)).unwrap();
    desktop.wait_title("b.txt");
    assert_eq!(says(), (false, String::new()));
    let mut told = Vec::new();
    while let Some(change) = Caller::next(&mut changes, Duration::from_millis(500)) {
        let body = change.body();
        let (_, now, gone) = body.deserialize::<(String, HashMap<String, Value<'_>>, Vec<String>)>().unwrap();
        told.extend(now.into_keys().chain(gone));
    }
    told.sort();
    assert_eq!(told, ["ParentHandle", "Visible"]);
}

impl Desktop {
    /// Trove's window with the newest file selected and in the viewer, and that window's title.
    fn trove(&self, input: &mut VirtualInput, newest: &Path) -> (Running, String) {
        let trove = Running(self.command(bin()).arg("--select").arg(newest).spawn().unwrap());
        until("Trove's window", || self.titles().len() == 1);
        let own = self.titles().remove(0);
        let title = newest.file_name().unwrap().to_str().unwrap();
        let is_there = || self.titles().iter().any(|t| t == title);
        // Until the listing is there, Space has no file to show. One pressed again while the viewer is on
        // its way would close it.
        until("the preview", || {
            input.key(keys::SPACE, &[]).unwrap();
            let end = Instant::now() + Duration::from_secs(12);
            while !is_there() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            is_there()
        });
        (trove, own)
    }
}

#[test]
fn real_trove_goes_round_a_folder_with_more_files_than_a_call_holds() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let at = |days: u64| std::time::SystemTime::now() - Duration::from_secs(days * 86_400);
    let write = |name: &str, days: u64| {
        let path = desktop.write(name, b"");
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(at(days)).unwrap();
        path
    };
    for i in 0..10_000 {
        write(&format!("{i}.txt"), 10);
    }
    write("oldest.txt", 20);
    let newest = write("newest.txt", 0);
    let _trove = desktop.trove(&mut input, &newest);
    input.key(LEFT, &[]).unwrap();
    desktop.wait_title("oldest.txt");
    input.key(RIGHT, &[]).unwrap();
    desktop.wait_title("newest.txt");
}

#[test]
fn real_trove_keeps_a_selection_that_grew_under_the_viewer() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let newest = ["a.txt", "b.txt", "c.txt"].map(|name| {
        std::thread::sleep(Duration::from_millis(20));
        desktop.write(name, b"text")
    });
    let (_trove, own) = desktop.trove(&mut input, &newest[2]);
    // What shows of the second file's row.
    let row = || {
        let frame = ndshell::wayland::screenshot_socket(&desktop.labwc.wayland_socket()).unwrap();
        frame.rgb(1150, 171)
    };
    let plain = row();
    input.click(TROVE_BAR.0, TROVE_BAR.1).unwrap();
    input.key(keys::A, &[Modifier::Control]).unwrap();
    until("all files are selected", || row() != plain);
    input.click(VIEWER_BAR.0, VIEWER_BAR.1).unwrap();
    input.key(RIGHT, &[]).unwrap();
    desktop.wait_title("b.txt");
    input.key(keys::SPACE, &[]).unwrap();
    until("Space closes it", || desktop.titles() == [own.as_str()]);
    std::thread::sleep(Duration::from_millis(500));
    // Of one file alone, the next preview is of that file; of all, it starts at the first.
    input.key(keys::SPACE, &[]).unwrap();
    desktop.wait_title("c.txt");
}

#[test]
fn real_viewer_ends_when_its_last_caller_leaves_too() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let a = desktop.write("a.txt", b"one");
    let app = desktop.caller();
    app.show(&[&a], 0);
    desktop.wait_title("a.txt");
    let pid = desktop.viewer().unwrap();
    app.close();
    desktop.wait_no_window();
    drop(app);
    std::thread::sleep(Duration::from_secs(25));
    until("it ends", || !is_running(pid));
}

/// So many apps are there that it takes a while to find the one for a file, as on a mount that
/// answers slowly.
#[test]
fn real_viewer_goes_on_while_a_file_opens() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let mut input = desktop.input();
    let (a, b) = (desktop.write("a.txt", b"one"), desktop.write("b.txt", b"two"));
    let mut app = desktop.caller();
    app.show(&[&a, &b], 0);
    desktop.wait_title("a.txt");
    let apps = desktop.dir.path().join("data/applications");
    std::fs::create_dir_all(&apps).unwrap();
    for i in 0..20_000 {
        let entry = format!("[Desktop Entry]\nType=Application\nName=App {i}\nExec=true %f\nMimeType=text/plain;\n");
        std::fs::write(apps.join(format!("app-{i}.desktop")), entry).unwrap();
    }
    input.key(ENTER, &[]).unwrap();
    input.key(RIGHT, &[]).unwrap();
    assert_eq!(app.hears(), "Moved 1");
    desktop.wait_title("b.txt");
    // The file that opened is not the one on the screen, which stays.
    assert!(Caller::next(&mut app.signals, Duration::from_secs(5)).is_none());
}

fn resident_mb(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() / 1024
}

/// Of all its threads. Says more than the clock on a busy machine.
fn processor_time(pid: u32) -> Duration {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, fields) = stat.rsplit_once(')').unwrap();
    let ticks: u64 = fields.split_whitespace().skip(11).take(2).map(|t| t.parse::<u64>().unwrap()).sum();
    Duration::from_millis(ticks * 10)
}

/// An ended one that nobody waited for is still listed.
fn is_running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|s| !s.contains("State:\tZ"))
}

/// Prints the time from the call to the picture on screen with the viewer to be started and with it
/// there, and its memory. Waits out the 30 s after which nothing of it runs.
#[test]
fn real_viewer_time_and_memory() {
    if !real_allowed() {
        return;
    }
    let desktop = Desktop::start("Dwerg", true);
    let picture = desktop.picture("picture.png", (4_000, 3_000), RED);
    let app = desktop.caller();
    assert_eq!(desktop.viewer(), None, "it runs before it is asked for");
    for state in ["cold", "warm"] {
        let start = Instant::now();
        app.show(&[&picture], 0);
        let answered = start.elapsed();
        desktop.wait_title("picture.png");
        let there = start.elapsed();
        until("the picture", || desktop.shows(RED));
        println!("{state}: answered after {answered:?}, window after {there:?}, picture after {:?}", start.elapsed());
        let pid = desktop.viewer().unwrap();
        println!("{state}: {:?} of processor time so far, {} MB resident", processor_time(pid), resident_mb(pid));
        app.close();
        desktop.wait_no_window();
    }
    let pid = desktop.viewer().unwrap();
    println!("closed: {} MB resident", resident_mb(pid));
    let closed = Instant::now();
    std::thread::sleep(Duration::from_secs(25));
    assert_eq!(desktop.viewer(), Some(pid), "it left early");
    until("it ends", || !is_running(pid));
    println!("ended {:?} after it was closed", closed.elapsed());
    assert_eq!(desktop.viewer(), None);
    app.show(&[&picture], 0);
    desktop.wait_title("picture.png");
}
