//! `trove --preview`: Quick Look for the whole desktop. D-Bus starts it with the first Space in
//! any app; it shows that app's files in one window and ends some time after the last was closed.
//! It serves `org.dwerg.FilePreview1`, and in a Dwerg session GNOME's `NautilusPreviewer2`, which
//! Nautilus calls, as well.
//!
//! Whatever a call holds comes from another program: it is checked in [`Files`] and [`Over`]
//! before the window hears of it. A caller learns which of its files is shown and that the preview
//! closed, and nothing about the files themselves.

use std::cell::RefCell;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_io::Timer;
use nd::prelude::*;
use nd::preview::Arrow;
use zbus::fdo::{self, DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::names::{BusName, UniqueName};
use zbus::object_server::{ResponseDispatchNotifier, SignalEmitter};
use zbus::zvariant::{DeserializeDict, Type};
use zbus::{Connection, connection, interface};

use crate::quicklook::{QuickLook, Told};

pub const NAME: &str = "org.dwerg.FilePreview";
pub const PATH: &str = "/org/dwerg/FilePreview";
pub const NAUTILUS_NAME: &str = "org.gnome.NautilusPreviewer";
pub const NAUTILUS_PATH: &str = "/org/gnome/NautilusPreviewer";

/// How long it stays after the last preview closed, and after a start that no call follows.
const IDLE: Duration = Duration::from_secs(30);
/// How long it still listens after it gave its names back, for calls sent before that.
const LEAVING: Duration = Duration::from_millis(200);

/// The most files in one call.
const MOST_FILES: usize = 10_000;
/// The longest window handle and activation token, which are the compositor's own short strings.
const LONGEST_HANDLE: usize = 512;

// What a call holds.

/// Files of another app, whole paths.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Files {
    paths: Vec<PathBuf>,
    index: usize,
}

impl Files {
    fn new(uris: &[String], index: u32) -> fdo::Result<Self> {
        let refuse = |why: &str| Err(fdo::Error::InvalidArgs(why.into()));
        if uris.is_empty() || uris.len() > MOST_FILES {
            return refuse("one to 10,000 files");
        }
        let index = index as usize;
        if index >= uris.len() {
            return refuse("no file at that index");
        }
        let paths: Option<Vec<PathBuf>> = uris.iter().map(|uri| local_file(uri)).collect();
        match paths {
            Some(paths) => Ok(Self { paths, index }),
            None => refuse("only file: URIs"),
        }
    }
}

fn local_file(uri: &str) -> Option<PathBuf> {
    let path = trove_fs::uri_path(uri)?;
    let is_path = path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0);
    is_path.then_some(path)
}

/// Where the window opens: over the caller's, with the focus the caller may give away.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Over {
    parent: Option<ForeignParent>,
    token: Option<String>,
}

impl Over {
    /// What cannot be a handle or a token is left out, and the window opens as any other.
    fn new(parent: &str, token: Option<String>) -> Self {
        let sound =
            |text: &str| !text.is_empty() && text.len() <= LONGEST_HANDLE && text.bytes().all(|b| b.is_ascii_graphic());
        Self {
            parent: Some(parent).filter(|p| sound(p)).and_then(ForeignParent::from_portal),
            token: token.filter(|t| sound(t)),
        }
    }
}

#[derive(DeserializeDict, Type, Debug, Default)]
#[zvariant(signature = "a{sv}")]
struct Options {
    #[zvariant(rename = "activation-token")]
    activation_token: Option<String>,
    #[zvariant(rename = "keep-open")]
    keep_open: Option<bool>,
}

// The two interfaces.

/// Which interface a caller speaks, and so which signals it gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Speaks {
    Dwerg,
    Nautilus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Caller {
    name: UniqueName<'static>,
    speaks: Speaks,
}

/// A call as the window takes it. The answer to a `Show` waits for `taken`, and what the caller is
/// told of the new files waits for `answered`: so a caller can tell the signals about its earlier
/// files, which come before the answer, from those about these.
enum Call {
    Show {
        caller: Caller,
        files: Files,
        over: Over,
        /// The same file again closes the preview.
        switch: bool,
        taken: flume::Sender<()>,
        answered: Answered,
    },
    Close(Caller),
    /// The caller left the bus.
    Left(UniqueName<'static>),
}

type Answer = ResponseDispatchNotifier<()>;
/// Over once the answer is on its way.
type Answered = Pin<Box<dyn Future<Output = ()> + Send>>;

fn caller(header: &Header<'_>, speaks: Speaks) -> fdo::Result<Caller> {
    let name = header.sender().ok_or_else(|| fdo::Error::Failed("no sender".into()))?;
    Ok(Caller { name: name.to_owned(), speaks })
}

async fn hand_over(
    calls: &flume::Sender<Call>,
    caller: Caller,
    files: Files,
    over: Over,
    switch: bool,
) -> fdo::Result<Answer> {
    let (taken, heard) = flume::bounded(1);
    let (answer, answered) = ResponseDispatchNotifier::new(());
    let _ = calls.send(Call::Show { caller, files, over, switch, taken, answered: Box::pin(answered) });
    heard.recv_async().await.map_err(|_| fdo::Error::Failed("the preview is closing".into()))?;
    Ok(answer)
}

struct FilePreview(flume::Sender<Call>);

// One call after the other, so that a `Close` never overtakes the `Show` before it.
#[interface(name = "org.dwerg.FilePreview1", spawn = false)]
impl FilePreview {
    async fn show(
        &self,
        uris: Vec<String>,
        index: u32,
        parent: String,
        options: Options,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<Answer> {
        let files = Files::new(&uris, index)?;
        let over = Over::new(&parent, options.activation_token);
        let switch = !options.keep_open.unwrap_or(false);
        hand_over(&self.0, caller(&header, Speaks::Dwerg)?, files, over, switch).await
    }

    fn close(&self, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        let _ = self.0.send(Call::Close(caller(&header, Speaks::Dwerg)?));
        Ok(())
    }

    #[zbus(signal)]
    async fn moved(emitter: &SignalEmitter<'_>, index: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>, reason: &str) -> zbus::Result<()>;
}

/// The properties of GNOME's previewer: of a preview that was asked for through it. Another app's
/// is none of its, and that app's window none of its callers' business.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Shown {
    visible: bool,
    parent: String,
}

/// GNOME's previewer, as Nautilus calls it: one file at a time.
///
/// A `ShowFile` holds zbus's lock on it until the call before is dealt with, and `Visible` changes
/// in that time. So nothing may want that lock for writing.
struct NautilusPreviewer {
    calls: flume::Sender<Call>,
    shown: Arc<Mutex<Shown>>,
}

impl NautilusPreviewer {
    fn shown<T>(&self, with: impl FnOnce(&mut Shown) -> T) -> T {
        with(&mut self.shown.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[interface(name = "org.gnome.NautilusPreviewer2", spawn = false)]
impl NautilusPreviewer {
    async fn show_file(
        &self,
        uri: String,
        window_handle: String,
        close_if_already_shown: bool,
        activation_token: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<Answer> {
        let files = Files::new(&[uri], 0)?;
        let over = Over::new(&window_handle, Some(activation_token));
        let caller = caller(&header, Speaks::Nautilus)?;
        hand_over(&self.calls, caller, files, over, close_if_already_shown).await
    }

    fn close(&self, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        let _ = self.calls.send(Call::Close(caller(&header, Speaks::Nautilus)?));
        Ok(())
    }

    #[zbus(property)]
    fn visible(&self) -> bool {
        self.shown(|s| s.visible)
    }

    #[zbus(property)]
    fn parent_handle(&self) -> String {
        self.shown(|s| s.parent.clone())
    }

    #[zbus(signal)]
    async fn selection_event(emitter: &SignalEmitter<'_>, direction: u32) -> zbus::Result<()>;
}

/// `GtkDirectionType`.
fn direction(arrow: Arrow) -> u32 {
    match arrow {
        Arrow::Up => 2,
        Arrow::Down => 3,
        Arrow::Left => 4,
        Arrow::Right => 5,
    }
}

// What callers are told, all by one task and in order.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Moved(u32),
    Arrow(Arrow),
    Closed(&'static str),
}

enum Out {
    Tell(Caller, Signal),
    /// Nothing more of the files before: the call for the next may be answered.
    Taken(flume::Sender<()>),
    Answered(Answered),
    /// GNOME's properties.
    Shown(Shown),
}

async fn tell(conn: Connection, out: flume::Receiver<Out>) {
    while let Ok(next) = out.recv_async().await {
        let told = match next {
            Out::Taken(taken) => {
                let _ = taken.send(());
                Ok(())
            }
            Out::Answered(answered) => {
                answered.await;
                Ok(())
            }
            Out::Tell(to, signal) => tell_one(&conn, to, signal).await,
            Out::Shown(shown) => show_properties(&conn, shown).await,
        };
        if let Err(e) = told {
            eprintln!("trove: answering the preview's caller: {e}");
        }
    }
}

async fn tell_one(conn: &Connection, to: Caller, signal: Signal) -> zbus::Result<()> {
    let path = match to.speaks {
        Speaks::Dwerg => PATH,
        Speaks::Nautilus => NAUTILUS_PATH,
    };
    let emitter = SignalEmitter::new(conn, path)?.set_destination(BusName::Unique(to.name)).to_owned();
    match (to.speaks, signal) {
        (Speaks::Dwerg, Signal::Moved(index)) => FilePreview::moved(&emitter, index).await,
        (Speaks::Dwerg, Signal::Closed(reason)) => FilePreview::closed(&emitter, reason).await,
        (Speaks::Nautilus, Signal::Arrow(arrow)) => {
            NautilusPreviewer::selection_event(&emitter, direction(arrow)).await
        }
        _ => Ok(()),
    }
}

async fn show_properties(conn: &Connection, now: Shown) -> zbus::Result<()> {
    let Ok(previewer) = conn.object_server().interface::<_, NautilusPreviewer>(NAUTILUS_PATH).await else {
        return Ok(());
    };
    let state = previewer.get().await;
    let was = state.shown(|s| std::mem::replace(s, now.clone()));
    if was.visible != now.visible {
        state.visible_changed(previewer.signal_emitter()).await?;
    }
    if was.parent != now.parent {
        state.parent_handle_changed(previewer.signal_emitter()).await?;
    }
    Ok(())
}

// The service.

/// Serves on `builder`'s bus and takes the names. `NameTaken` when another viewer runs.
async fn serve(
    builder: connection::Builder<'_>,
    calls: flume::Sender<Call>,
    for_nautilus: bool,
) -> zbus::Result<Connection> {
    let mut builder = builder.serve_at(PATH, FilePreview(calls.clone()))?;
    if for_nautilus {
        let previewer = NautilusPreviewer { calls, shown: Arc::default() };
        builder = builder.serve_at(NAUTILUS_PATH, previewer)?;
    }
    let conn = builder.build().await?;
    take_names(&conn, for_nautilus).await?;
    Ok(conn)
}

async fn take_names(conn: &Connection, for_nautilus: bool) -> zbus::Result<()> {
    let mut took = false;
    for name in [Some(NAME), for_nautilus.then_some(NAUTILUS_NAME)].into_iter().flatten() {
        let reply = conn.request_name_with_flags(name, RequestNameFlags::DoNotQueue.into()).await;
        took |= matches!(reply, Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner));
    }
    // GNOME's own previewer can hold the second name; the first is enough.
    if took { Ok(()) } else { Err(zbus::Error::NameTaken) }
}

/// Whether this session is Dwerg's. Elsewhere the name of GNOME's previewer stays with GNOME's.
fn in_dwerg(desktop: Option<&str>) -> bool {
    desktop.is_some_and(|d| d.split(':').any(|name| name.eq_ignore_ascii_case("dwerg")))
}

/// Returns once `name` is no longer on the bus.
async fn left(conn: &Connection, name: &UniqueName<'static>) -> zbus::Result<()> {
    let bus = DBusProxy::new(conn).await?;
    let mut changes = bus.receive_name_owner_changed_with_args(&[(0, name.as_str())]).await?;
    if !bus.name_has_owner(name.clone().into()).await? {
        return Ok(());
    }
    while let Some(change) = futures_lite::StreamExt::next(&mut changes).await {
        if change.args()?.new_owner().is_none() {
            return Ok(());
        }
    }
    Ok(())
}

// The window's side.

struct Viewer {
    conn: Connection,
    calls: flume::Sender<Call>,
    out: flume::Sender<Out>,
    look: Entity<QuickLook>,
    /// Whose files are shown.
    caller: Option<Caller>,
    /// The window it is over, as the caller named it.
    over: Option<ForeignParent>,
    /// The callers whose leaving is waited for.
    watched: Vec<UniqueName<'static>>,
    /// Counts what happens, to see that nothing did while it was idle.
    turn: u64,
    for_nautilus: bool,
}

type Shared = Rc<RefCell<Viewer>>;

/// Runs the service in this app until it is idle.
pub fn start(cx: &mut App) {
    cx.set_quit_when_windows_close(false);
    let for_nautilus = in_dwerg(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref());
    let (calls, received) = flume::unbounded();
    let to_window = calls.clone();
    nd::system::spawn(
        async move { serve(connection::Builder::session()?, calls, for_nautilus).await },
        move |served, cx| match served {
            Ok(conn) => {
                let (out, told) = flume::unbounded();
                nd::system::spawn(tell(conn.clone(), told), |(), _| {});
                let look = cx.new(QuickLook::new);
                let viewer = Viewer {
                    conn,
                    calls: to_window,
                    out,
                    look: look.clone(),
                    caller: None,
                    over: None,
                    watched: Vec::new(),
                    turn: 0,
                    for_nautilus,
                };
                let viewer = Rc::new(RefCell::new(viewer));
                let me = viewer.clone();
                look.update(cx, |look, _| look.on_told(move |told, cx| heard(&me, told, cx)));
                rest(&viewer);
                next(viewer, received);
            }
            Err(e) => {
                eprintln!("trove: serving {NAME}: {e}");
                cx.quit();
            }
        },
    );
}

fn next(viewer: Shared, calls: flume::Receiver<Call>) {
    nd::system::spawn(async move { calls.recv_async().await.ok().map(|call| (call, calls)) }, move |call, cx| {
        let Some((call, calls)) = call else { return };
        take(&viewer, call, cx);
        next(viewer, calls);
    });
}

fn take(viewer: &Shared, call: Call, cx: &mut App) {
    // A caller that leaves after its preview closed keeps nothing awake.
    if !matches!(call, Call::Left(_)) {
        viewer.borrow_mut().turn += 1;
    }
    let (look, showing) = {
        let v = viewer.borrow();
        (v.look.clone(), v.caller.clone())
    };
    match call {
        Call::Show { caller, files, over, switch, taken, answered } => {
            let is_same = showing.as_ref() == Some(&caller);
            let is_shown = look.read(cx).item().is_some_and(|i| Some(&i.path) == files.paths.get(files.index));
            let closes = is_same && is_shown && switch;
            let v = viewer.borrow();
            if let Some(before) = showing.filter(|_| !is_same) {
                let _ = v.out.send(Out::Tell(before, Signal::Closed("replaced")));
            }
            if !closes {
                let shown = match caller.speaks {
                    Speaks::Nautilus => Shown {
                        visible: true,
                        parent: over.parent.as_ref().map(ForeignParent::to_portal).unwrap_or_default(),
                    },
                    Speaks::Dwerg => Shown::default(),
                };
                let _ = v.out.send(Out::Shown(shown));
            }
            let _ = v.out.send(Out::Taken(taken));
            let _ = v.out.send(Out::Answered(answered));
            drop(v);
            if closes {
                finish(viewer, "user", cx);
                return;
            }
            // A caller can have several windows, and leave out which one it is.
            let is_over_another = over.parent.is_some() && viewer.borrow().over != over.parent;
            if !is_same || is_over_another {
                look.update(cx, |look, cx| look.close(cx));
                viewer.borrow_mut().over = over.parent.clone();
            }
            viewer.borrow_mut().caller = Some(caller.clone());
            watch(viewer, caller.name);
            look.update(cx, |look, cx| {
                look.show_files(
                    files.paths,
                    files.index,
                    over.parent,
                    over.token,
                    caller.speaks == Speaks::Nautilus,
                    cx,
                );
            });
        }
        // Another app's preview is not the caller's to close.
        Call::Close(caller) => {
            if showing.as_ref() == Some(&caller) {
                finish(viewer, "user", cx);
            } else {
                rest(viewer);
            }
        }
        Call::Left(name) => {
            viewer.borrow_mut().watched.retain(|n| *n != name);
            if showing.is_some_and(|c| c.name == name) {
                finish(viewer, "caller-gone", cx);
            }
        }
    }
}

fn watch(viewer: &Shared, name: UniqueName<'static>) {
    let mut v = viewer.borrow_mut();
    if v.watched.contains(&name) {
        return;
    }
    v.watched.push(name.clone());
    let (conn, calls) = (v.conn.clone(), v.calls.clone());
    nd::system::spawn(
        async move {
            if let Err(e) = left(&conn, &name).await {
                eprintln!("trove: watching the preview's caller: {e}");
            }
            let _ = calls.send(Call::Left(name));
        },
        |(), _| {},
    );
}

/// The user did something in the window.
fn heard(viewer: &Shared, told: Told, cx: &mut App) {
    let caller = viewer.borrow().caller.clone();
    let Some(caller) = caller else { return };
    let signal = match told {
        Told::Moved(index) => Signal::Moved(index as u32),
        Told::Arrow(arrow) => Signal::Arrow(arrow),
        Told::Opened => return finish(viewer, "opened", cx),
        Told::Closed => return finish(viewer, "user", cx),
        Told::Gone => return finish(viewer, "failed", cx),
    };
    let _ = viewer.borrow().out.send(Out::Tell(caller, signal));
}

/// Closes the preview and tells its caller why.
fn finish(viewer: &Shared, reason: &'static str, cx: &mut App) {
    let caller = viewer.borrow_mut().caller.take();
    let Some(caller) = caller else { return };
    let look = {
        let v = viewer.borrow();
        let _ = v.out.send(Out::Tell(caller, Signal::Closed(reason)));
        let _ = v.out.send(Out::Shown(Shown::default()));
        v.look.clone()
    };
    look.update(cx, |look, cx| look.close(cx));
    rest(viewer);
}

/// Ends the program if nothing is shown and nothing happens for [`IDLE`].
fn rest(viewer: &Shared) {
    let turn = {
        let mut v = viewer.borrow_mut();
        v.turn += 1;
        v.turn
    };
    let viewer = viewer.clone();
    let is_idle = move |viewer: &Shared| viewer.borrow().turn == turn && viewer.borrow().caller.is_none();
    nd::system::spawn(Timer::after(IDLE), move |_, _| {
        if !is_idle(&viewer) {
            return;
        }
        // From here on D-Bus starts another one. What was sent to this one before still counts.
        let (conn, for_nautilus) = (viewer.borrow().conn.clone(), viewer.borrow().for_nautilus);
        let leaving = conn.clone();
        let left = async move {
            for name in [NAME, NAUTILUS_NAME] {
                let _ = leaving.release_name(name).await;
            }
            Timer::after(LEAVING).await;
        };
        nd::system::spawn(left, move |(), cx| {
            if is_idle(&viewer) {
                cx.quit();
                return;
            }
            nd::system::spawn(async move { take_names(&conn, for_nautilus).await }, |took, _| {
                if let Err(e) = took {
                    eprintln!("trove: taking {NAME} again: {e}");
                }
            });
        });
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn files(uris: &[&str], index: u32) -> fdo::Result<Files> {
        Files::new(&uris.iter().map(|u| (*u).to_owned()).collect::<Vec<_>>(), index)
    }

    #[test]
    fn only_a_list_of_local_files_is_taken() {
        let taken = files(&["file:///tmp/a%20b", "file://localhost/c"], 1).unwrap();
        assert_eq!((taken.paths, taken.index), (vec!["/tmp/a b".into(), "/c".into()], 1));
        assert!(files(&[], 0).is_err());
        assert!(files(&["file:///a"], 1).is_err(), "no such place");
        for uri in ["", "/tmp/a", "http://example.com/a", "file:a", "file://elsewhere/a", "file:///a%00b", "trash:///a"]
        {
            assert!(files(&["file:///a", uri], 0).is_err(), "{uri:?} spoils the call");
        }
        let many = vec!["file:///a".to_owned(); MOST_FILES + 1];
        assert!(Files::new(&many, 0).is_err());
        assert!(Files::new(&many[1..], 9_999).is_ok());
    }

    #[test]
    fn a_handle_that_is_none_is_left_out() {
        let over = Over::new("wayland:5f1e-aa", Some("token-1".into()));
        assert_eq!(over.parent, Some(ForeignParent::Wayland("5f1e-aa".into())));
        assert_eq!(over.token.as_deref(), Some("token-1"));
        let long = "a".repeat(LONGEST_HANDLE + 1);
        for (parent, token) in
            [("", ""), ("5f1e", "a b"), ("wayland:a\nb", "a\0b"), (&format!("wayland:{long}"), &long)]
        {
            assert_eq!(Over::new(parent, Some(token.into())), Over::default(), "{parent:?} {token:?}");
        }
    }

    #[test]
    fn gnomes_name_is_taken_in_dwerg_alone() {
        assert!(in_dwerg(Some("Dwerg")) && in_dwerg(Some("dwerg:GNOME")));
        for other in [None, Some(""), Some("GNOME"), Some("ubuntu:GNOME"), Some("KDE")] {
            assert!(!in_dwerg(other), "{other:?}");
        }
    }
}
