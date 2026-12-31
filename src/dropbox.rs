//! Sync state and share links from the Dropbox daemon, over the command socket in `~/.dropbox`
//! that nautilus-dropbox uses. Only rows being drawn are asked about, a batch at a time, and
//! without the socket nothing runs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nd::prelude::*;
use trove_fs::EntryId;

use crate::ops;
use crate::tab::Tab;

/// How long an answer about a file, and about a link, may take. A link is made by Dropbox's
/// server.
const STATUS_WAIT: Duration = Duration::from_secs(5);
const LINK_WAIT: Duration = Duration::from_secs(15);
const LINE: u64 = 64 * 1024;

#[derive(Clone, Debug)]
pub struct Config {
    /// The daemon's own directory, `None` to leave Dropbox out.
    pub dir: Option<PathBuf>,
    /// How long after a file was last seen syncing it is asked about again.
    pub recheck: Duration,
}

impl Default for Config {
    fn default() -> Self {
        let env = crate::env::get();
        Self { dir: (!env.demo).then(|| env.home.join(".dropbox")), recheck: Duration::from_secs(1) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Synced,
    Syncing,
    Failed,
}

struct Answers {
    roots: Vec<PathBuf>,
    statuses: Vec<(PathBuf, Option<Status>)>,
}

/// A path the drawn rows asked about.
struct Asked {
    mtime: Option<SystemTime>,
    /// The tabs that drew it since their last folder load.
    tabs: Vec<WeakEntity<Tab>>,
}

#[derive(Default)]
pub struct Dropbox {
    /// The synced folders: `None` until looked up, empty without a daemon.
    roots: Option<Vec<PathBuf>>,
    known: HashMap<PathBuf, Status>,
    asked: HashMap<PathBuf, Asked>,
    pending: Vec<PathBuf>,
    syncing: HashSet<PathBuf>,
    busy: bool,
    rechecking: bool,
    arrivals: VecDeque<(u64, PathBuf)>,
    seq: u64,
}

struct Shared(Entity<Dropbox>);

fn config(cx: &App) -> Config {
    cx.try_global::<Config>().cloned().unwrap_or_default()
}

/// The app's one view of Dropbox, made on first use. Making it looks at nothing.
pub fn get(cx: &mut App) -> Entity<Dropbox> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let entity = cx.new(|_| Dropbox::default());
    cx.set_global(Shared(entity.clone()));
    entity
}

/// The state of a listed file as last heard, asking for it if this folder load has not.
pub fn status(path: Option<PathBuf>, mtime: Option<SystemTime>, cx: &mut Context<Tab>) -> Option<Status> {
    let path = path?;
    let dir = config(cx).dir?;
    let tab = cx.weak_entity();
    get(cx).update(cx, |d, cx| d.lookup(dir, path, mtime, tab, cx))
}

/// Whether "Copy Dropbox link" can be offered for `path`.
pub fn linkable(cx: &App, path: &Path) -> bool {
    cx.try_global::<Shared>().is_some_and(|s| s.0.read(cx).within(path))
}

/// A tab moved on: the questions only it had are dropped, and the rows it draws are asked about
/// again. `keeps` tells the folders it still shows.
pub fn forget(keeps: impl Fn(&Path) -> bool, cx: &mut Context<Tab>) {
    let tab = cx.weak_entity().entity_id();
    if let Some(shared) = cx.try_global::<Shared>() {
        let entity = shared.0.clone();
        entity.update(cx, |d, _| {
            d.asked.retain(|path, asked| {
                let kept = path.parent().is_some_and(&keeps);
                asked.tabs.retain(|t| (kept || t.entity_id() != tab) && t.upgrade().is_some());
                !asked.tabs.is_empty()
            });
            d.pending.retain(|path| d.asked.contains_key(path));
            d.syncing.retain(|path| d.asked.contains_key(path));
            // A daemon started since the last look is found now.
            d.roots.take_if(|roots| roots.is_empty());
        });
    }
}

/// Puts the share link of `path` on the clipboard, or says in `window` why there is none.
pub fn copy_link(cx: &mut App, path: PathBuf, window: nd::core::WindowId) {
    let Some(dir) = config(cx).dir else { return };
    let entity = get(cx).downgrade();
    ops::background(
        entity,
        move || share_link(&dir, &path),
        move |_: &mut Dropbox, link, cx| match link {
            Ok(link) => nd::clipboard::write_text(cx, link),
            Err(e) => {
                let alert = Alert::new("Could not get a Dropbox link").message(e.to_string());
                nd::chrome::alert(cx, window, alert, |_, _| {});
            }
        },
    );
}

/// Bumps the rows of `tab` whose state changed.
pub fn arrived(tab: &mut Tab, dropbox: &Entity<Dropbox>, cx: &mut Context<Tab>) {
    let d = dropbox.read(cx);
    let paths: Vec<PathBuf> =
        d.arrivals.iter().filter(|(n, _)| *n > tab.extras.dropbox_seen).map(|(_, p)| p.clone()).collect();
    tab.extras.dropbox_seen = d.seq;
    tab.extras.columns.thumbnails_arrived(&paths, cx);
    let ids: Vec<EntryId> = paths.iter().filter_map(|p| tab.id_of_path(p)).collect();
    if !ids.is_empty() {
        tab.bump_ids(&ids, cx);
    }
}

/// The emblem a row or tile carries.
pub fn emblem(status: Status, name: &str, theme: &Theme) -> Div {
    let (mark, glyph, tint) = match status {
        Status::Synced => ("synced", Icon::CircleCheck, theme.text.success),
        Status::Syncing => ("syncing", Icon::RotateCw, theme.text.accent),
        Status::Failed => ("failed", Icon::CircleX, theme.text.danger),
    };
    div().flex_none().child(div().id(format!("dropbox-{mark}-{name}")).child(icon(glyph, 12.).text_color(tint)))
}

impl Dropbox {
    fn within(&self, path: &Path) -> bool {
        self.roots.iter().flatten().any(|root| path.starts_with(root))
    }

    fn lookup(
        &mut self,
        dir: PathBuf,
        path: PathBuf,
        mtime: Option<SystemTime>,
        tab: WeakEntity<Tab>,
        cx: &mut Context<Self>,
    ) -> Option<Status> {
        if self.roots.is_none() && !dir.join("command_socket").exists() {
            self.roots = Some(Vec::new());
        }
        if self.roots.is_some() && !self.within(&path) {
            return None;
        }
        let known = self.known.get(&path).copied();
        let asked = self.asked.entry(path.clone()).or_insert_with(|| Asked { mtime, tabs: Vec::new() });
        let drawn = asked.tabs.iter().any(|t| t.entity_id() == tab.entity_id());
        if !drawn {
            asked.tabs.push(tab);
        }
        if !drawn || asked.mtime != mtime {
            asked.mtime = mtime;
            self.pending.push(path);
            self.ask_next(dir, cx);
        }
        known
    }

    /// One batch is out at a time; what is drawn meanwhile makes the next.
    fn ask_next(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.busy || self.pending.is_empty() {
            return;
        }
        self.busy = true;
        let paths = std::mem::take(&mut self.pending);
        ops::background(
            cx.weak_entity(),
            {
                let dir = dir.clone();
                move || ask(&dir, paths)
            },
            move |d: &mut Dropbox, answers, cx| {
                d.busy = false;
                d.apply(answers, cx);
                d.ask_next(dir.clone(), cx);
                d.recheck(dir, cx);
            },
        );
    }

    /// Asks again about what is still syncing, so the emblem turns once it is done. Nothing
    /// syncing, nothing running.
    fn recheck(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        // A closed tab never says that it moved on.
        self.syncing
            .retain(|path| self.asked.get(path).is_some_and(|asked| asked.tabs.iter().any(|t| t.upgrade().is_some())));
        if self.rechecking || self.syncing.is_empty() {
            return;
        }
        self.rechecking = true;
        let paths: Vec<PathBuf> = self.syncing.iter().cloned().collect();
        let wait = config(cx).recheck;
        ops::background(
            cx.weak_entity(),
            {
                let dir = dir.clone();
                move || {
                    // nd-allow(clock-in-ui): a pause on a worker thread
                    std::thread::sleep(wait);
                    ask(&dir, paths)
                }
            },
            move |d: &mut Dropbox, answers, cx| {
                d.rechecking = false;
                d.apply(answers, cx);
                d.recheck(dir, cx);
            },
        );
    }

    fn apply(&mut self, answers: Answers, cx: &mut Context<Self>) {
        self.roots = Some(answers.roots);
        for (path, status) in answers.statuses {
            // Every tab that asked has moved on.
            if !self.asked.contains_key(&path) {
                continue;
            }
            match status {
                Some(Status::Syncing) => self.syncing.insert(path.clone()),
                _ => self.syncing.remove(&path),
            };
            let before = match status {
                Some(status) => self.known.insert(path.clone(), status),
                None => self.known.remove(&path),
            };
            if before != status {
                self.seq += 1;
                self.arrivals.push_back((self.seq, path));
            }
        }
        while self.arrivals.len() > 4096 {
            self.arrivals.pop_front();
        }
        cx.notify();
    }
}

/// The folders `info.json` names, one for each account.
fn roots(dir: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read(dir.join("info.json")) else { return Vec::new() };
    let Ok(info) = serde_json::from_slice::<serde_json::Value>(&text) else { return Vec::new() };
    let accounts = info.as_object().into_iter().flat_map(|o| o.values());
    accounts.filter_map(|a| a.get("path")?.as_str().map(PathBuf::from)).collect()
}

fn ask(dir: &Path, paths: Vec<PathBuf>) -> Answers {
    let roots = roots(dir);
    let mut daemon = None;
    let mut down = false;
    let statuses = paths
        .into_iter()
        .map(|path| {
            let mut status = None;
            if !down && roots.iter().any(|root| path.starts_with(root)) {
                if daemon.is_none() {
                    daemon = connect(dir, STATUS_WAIT).ok();
                }
                let reply = daemon.as_mut().map(|d| command(d, "icon_overlay_file_status", &path));
                match reply {
                    Some(Ok(reply)) => {
                        status = match first(&reply, "status") {
                            Some("up to date") => Some(Status::Synced),
                            Some("syncing") => Some(Status::Syncing),
                            Some("unsyncable") => Some(Status::Failed),
                            _ => None,
                        };
                    }
                    // A daemon that stopped answering is not waited for once per file.
                    _ => down = true,
                }
            }
            (path, status)
        })
        .collect();
    Answers { roots, statuses }
}

/// The share link of `path`, made if it has none yet. Waits on Dropbox: not for the main thread.
pub fn share_link(dir: &Path, path: &Path) -> io::Result<String> {
    let reply = command(&mut connect(dir, LINK_WAIT)?, "get_shared_link", path)?;
    match first(&reply, "link") {
        Some(link) if link.starts_with("https://") => Ok(link.to_owned()),
        _ => Err(io::Error::other("Dropbox has no link for this file.")),
    }
}

type Reply = HashMap<String, Vec<String>>;

fn first<'a>(reply: &'a Reply, key: &str) -> Option<&'a str> {
    reply.get(key)?.first().map(String::as_str)
}

#[cfg(unix)]
type Socket = std::os::unix::net::UnixStream;
// Windows Dropbox has no command socket, so `lookup` never gets as far as connecting.
#[cfg(not(unix))]
type Socket = std::net::TcpStream;

fn connect(dir: &Path, wait: Duration) -> io::Result<BufReader<Socket>> {
    #[cfg(unix)]
    {
        let socket = Socket::connect(dir.join("command_socket"))?;
        socket.set_read_timeout(Some(wait))?;
        socket.set_write_timeout(Some(wait))?;
        Ok(BufReader::new(socket))
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, wait);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// `name`, its `path` argument and `done`; the answer is `ok` or an error word, then lines of
/// tab separated key and values up to `done`.
fn command(daemon: &mut BufReader<Socket>, name: &str, path: &Path) -> io::Result<Reply> {
    let path = path.to_str().ok_or_else(|| io::Error::other("Its name is not text Dropbox can take."))?;
    let request = format!("{name}\npath\t{}\ndone\n", escape(path));
    daemon.get_mut().write_all(request.as_bytes())?;
    let mut line = || -> io::Result<String> {
        let mut line = String::new();
        daemon.by_ref().take(LINE).read_line(&mut line)?;
        match line.strip_suffix('\n') {
            Some(line) => Ok(line.to_owned()),
            None => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    };
    let ok = line()? == "ok";
    let mut reply = Reply::new();
    let mut why = Vec::new();
    loop {
        let line = line()?;
        if line == "done" {
            break;
        }
        let mut fields = line.split('\t').map(unescape);
        if ok {
            if let Some(key) = fields.next() {
                reply.insert(key, fields.collect());
            }
        } else {
            why.extend(fields);
        }
    }
    if ok { Ok(reply) } else { Err(io::Error::other(why.join(" "))) }
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n")
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next().map(|next| match next {
                't' => '\t',
                'n' => '\n',
                other => other,
            })),
            c => out.push(c),
        }
    }
    out
}
