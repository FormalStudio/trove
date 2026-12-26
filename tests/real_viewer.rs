//! Tier 3: `trove --preview` as D-Bus starts it, on a bus of the test's own and in nd's private
//! headless labwc. The callers are other processes: this test over raw D-Bus, and itself again as
//! an app that calls `nd::system::quick_look`.
//!
//! Needs dbus-daemon, labwc and a render node. It opens real windows, so it runs only under
//! nextest or with `ND_REAL=1`.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use async_io::block_on;
use futures_lite::{FutureExt, StreamExt};
use nd::prelude::*;
use nd::system::{PreviewItem, on_quick_look, quick_look, quick_look_open};
use ndshell::labwc::Labwc;
use ndshell::wayland::{VirtualInput, keys, window_parents};
use trove::viewer::{NAME, NAUTILUS_NAME, NAUTILUS_PATH, PATH};
use zbus::fdo::DBusProxy;
use zbus::zvariant::Value;
use zbus::{Connection, MatchRule, Message, MessageStream};

const DWERG: &str = "org.dwerg.FilePreview1";
const NAUTILUS: &str = "org.gnome.NautilusPreviewer2";
/// The variable that turns this test into an app that shows the files it lists.
const CALLER: &str = "TROVE_TEST_CALLER";

const RIGHT: u32 = 106;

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
        for (key, sub) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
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

    fn picture(&self, name: &str, (w, h): (u32, u32)) -> PathBuf {
        let path = self.dir.path().join("home").join(name);
        image::RgbImage::from_pixel(w, h, image::Rgb([200, 40, 40])).save(&path).unwrap();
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

    /// Whether the viewer drew red, as every picture here is.
    fn shows_red(&self) -> bool {
        let frame = ndshell::wayland::screenshot_socket(&self.labwc.wayland_socket()).unwrap();
        let red = |x, y| {
            let [r, g, b] = frame.rgb(x, y);
            r > 150 && g < 90 && b < 90
        };
        (0..frame.height).step_by(16).any(|y| (0..frame.width).step_by(16).any(|x| red(x, y)))
    }
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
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
    let large = desktop.picture("large.png", (12_000, 9_000));
    let text = desktop.write("text.txt", b"one");
    let mut app = desktop.caller();
    app.show(&[&large], 0);
    app.show(&[&text], 0);
    desktop.wait_title("text.txt");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(desktop.titles(), ["text.txt"], "the first file came back");
    assert!(!desktop.shows_red(), "the first file's picture came under the second's name");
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
        let visible = |app: &Caller| -> bool {
            let of = "org.freedesktop.DBus.Properties";
            let body = (NAUTILUS, "Visible");
            let got = block_on(app.conn.call_method(Some(NAUTILUS_NAME), NAUTILUS_PATH, Some(of), "Get", &body));
            got.unwrap().body().deserialize::<Value>().unwrap().downcast::<bool>().unwrap()
        };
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
        })
        .unwrap();
}

impl Desktop {
    /// Another app, that shows `files` with nd's call once its window is there.
    fn app(&self, files: &[&Path]) -> (Running, std::sync::mpsc::Receiver<String>) {
        let mut app = self.labwc.command(std::env::current_exe().unwrap());
        app.args(["--exact", "caller_app", "--nocapture"])
            .env(CALLER, std::env::join_paths(files).unwrap())
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let mut app = Running(app.spawn().unwrap());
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
    let windows = window_parents(&desktop.labwc.wayland_socket()).unwrap();
    let preview = windows.iter().find(|(title, _)| title == "a.txt").unwrap();
    assert_eq!(preview.1.as_deref(), Some("Caller"), "the preview is not over the app's window");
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
    let picture = desktop.picture("picture.png", (4_000, 3_000));
    let app = desktop.caller();
    assert_eq!(desktop.viewer(), None, "it runs before it is asked for");
    for state in ["cold", "warm"] {
        let start = Instant::now();
        app.show(&[&picture], 0);
        let answered = start.elapsed();
        desktop.wait_title("picture.png");
        let there = start.elapsed();
        until("the picture", || desktop.shows_red());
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
