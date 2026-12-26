//! Space opens a window on the selection, or macOS's Quick Look panel. The original tab still owns
//! the selection, so either window can move it while the preview is open. `trove --preview` opens
//! the same window on the files of another app.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nd::core::WindowId;
use nd::prelude::*;
use nd::preview::{Arrow, Content, Event, Form, ItemAction, Kind, OPEN, Preview as View, kind_of};
use trove_fs::EntryId;

use crate::actions::GoTo;
use crate::format::Today;
use crate::preview::{self, Item, Job, Loaded, Loader};
use crate::pump::pump;
use crate::sysicons::Look;
use crate::tab::Tab;

/// Whose files are shown.
enum Source {
    Tab {
        tab: WeakEntity<Tab>,
        _watch: Subscription,
    },
    /// Another app, whose window the preview opens over.
    App {
        over: Option<ForeignParent>,
        token: Option<String>,
    },
}

/// What the user did in the window on another app's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Told {
    Moved(usize),
    Arrow(Arrow),
    Opened,
    Closed,
}

/// What another app's file is, seen before anything of it is read.
#[derive(Clone, Copy, Debug)]
struct Seen {
    is_dir: bool,
    /// Shown only when the user asks, for its size and where it is.
    is_heavy: bool,
}

/// The most of a file that is read unasked, here and from another machine.
const HEAVY: u64 = 200 << 20;
const HEAVY_REMOTE: u64 = 16 << 20;

/// How long the window waits for the size of what it opens on.
const FIRST_LOOK: Duration = Duration::from_millis(150);

/// The action on a heavy file.
const LOAD: &str = "load";

type OnTold = Rc<dyn Fn(Told, &mut App)>;

pub struct QuickLook {
    source: Option<Source>,
    on_told: Option<OnTold>,
    /// The other app's files as far as they were looked at.
    seen: HashMap<PathBuf, Seen>,
    /// [`Event::Close`]s still to come of windows closed here.
    closing: usize,
    walk: Option<Arc<AtomicBool>>,
    /// The items stepped through when several were selected; empty to step through the folder.
    picked: Vec<Item>,
    index: usize,
    /// What the view has: the current item between the ones a step away.
    around: Vec<Item>,
    item: Option<Item>,
    loader: Loader,
    loaded: Loaded,
    view: Entity<View>,
    _icons: Option<Subscription>,
}

impl QuickLook {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let loader = Loader::new();
        pump(loader.rx.clone(), cx.weak_entity(), |this: &mut QuickLook, parts, cx| {
            this.receive(parts, cx);
            true
        });
        let icons = crate::sysicons::get(cx).map(|icons| cx.observe(&icons, |this, _, cx| this.refresh(cx)));
        let me = cx.weak_entity();
        let view = cx.new(|cx| View::new(Form::Window, cx));
        view.update(cx, |v, _| {
            v.on_event(move |event, cx| {
                let _ = me.update(cx, |this, cx| this.heard(event, cx));
            });
        });
        Self {
            source: None,
            on_told: None,
            seen: HashMap::new(),
            closing: 0,
            walk: None,
            picked: Vec::new(),
            index: 0,
            around: Vec::new(),
            item: None,
            loader,
            loaded: Loaded::default(),
            view,
            _icons: icons,
        }
    }

    pub fn is_open(&self) -> bool {
        self.source.is_some()
    }

    pub fn on_told(&mut self, handler: impl Fn(Told, &mut App) + 'static) {
        self.on_told = Some(Rc::new(handler));
    }

    fn tell(&self, told: Told, cx: &mut Context<Self>) {
        if let (Some(Source::App { .. }), Some(handler)) = (&self.source, self.on_told.clone()) {
            cx.defer(move |cx| handler(told, cx));
        }
    }

    fn tab(&self) -> Option<Entity<Tab>> {
        match self.source.as_ref()? {
            Source::Tab { tab, .. } => tab.upgrade(),
            Source::App { .. } => None,
        }
    }

    pub fn window_id(&self, cx: &App) -> Option<WindowId> {
        self.view.read(cx).window_id()
    }

    pub fn view(&self) -> &Entity<View> {
        &self.view
    }

    pub fn item(&self) -> Option<&Item> {
        self.item.as_ref()
    }

    pub fn loaded(&self) -> &Loaded {
        &self.loaded
    }

    pub fn toggle(&mut self, tab: &Entity<Tab>, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_open() {
            self.close(cx);
            return;
        }
        if !in_panel(tab, window, cx) {
            self.show(tab, cx);
        }
    }

    pub(crate) fn show(&mut self, tab: &Entity<Tab>, cx: &mut Context<Self>) {
        let items = preview::selection(tab.read(cx));
        if items.is_empty() {
            return;
        }
        let watch = cx.observe(tab, |this, tab, cx| {
            let items = preview::selection(tab.read(cx));
            if items.is_empty() {
                this.close(cx);
            } else if items != this.picked {
                this.follow(items, 0, cx);
            }
        });
        self.source = Some(Source::Tab { tab: tab.downgrade(), _watch: watch });
        self.follow(items, 0, cx);
        // A picture's size, which its header has yet to give, is what its window opens at.
        if self.item.as_ref().is_some_and(|i| i.kind != trove_fs::FileKind::Image) {
            self.present(cx);
        }
    }

    /// Shows another app's `paths` from `index` on. With `asks` the app has the next file, and the
    /// arrows are told instead of followed.
    pub fn show_files(
        &mut self,
        paths: Vec<PathBuf>,
        index: usize,
        over: Option<ForeignParent>,
        token: Option<String>,
        asks: bool,
        cx: &mut Context<Self>,
    ) {
        self.seen.clear();
        self.source = Some(Source::App { over, token });
        self.view.update(cx, |v, _| v.set_arrows_ask(asks));
        self.follow(paths.into_iter().map(|path| Item::of(path, false, None)).collect(), index, cx);
        // Later than this it opens without the size: a file on a dead mount never tells.
        if crate::pump::live() {
            let wait = || std::thread::sleep(FIRST_LOOK);
            crate::ops::background(cx.weak_entity(), wait, |this, (), cx| this.present(cx));
        }
    }

    fn follow(&mut self, items: Vec<Item>, index: usize, cx: &mut Context<Self>) {
        self.index = index;
        let item = items.get(index).cloned();
        self.picked = if items.len() > 1 { items } else { Vec::new() };
        self.load(item, cx);
    }

    fn main_window(&self, cx: &App) -> Option<WindowId> {
        self.tab()?.read(cx).window_id()
    }

    fn present(&mut self, cx: &mut Context<Self>) {
        if let Some(Source::App { over, token }) = &mut self.source {
            // The token is spent on the first window.
            let (over, token) = (over.clone(), token.take());
            nd::preview::open_for(&self.view, over, token, cx);
            // The icons are the window's.
            let me = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = me.update(cx, |this, cx| this.refresh(cx));
            });
        } else if let Some(parent) = self.main_window(cx) {
            nd::preview::open(&self.view, parent, cx);
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.is_open() {
            self.dismiss(cx);
            self.closing += 1;
            self.view.update(cx, |v, cx| v.close(cx));
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.source = None;
        self.seen.clear();
        self.picked.clear();
        self.load(None, cx);
    }

    fn load(&mut self, item: Option<Item>, cx: &mut Context<Self>) {
        if self.item == item {
            return;
        }
        if let Some(stop) = self.walk.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.loaded = Loaded::default();
        match &item {
            Some(i) => {
                let job = Job::One { path: i.path.clone(), app: true, watch: !i.is_dir };
                // The first one is waited for; there is no stepping yet to let come to rest.
                if self.item.is_none() {
                    self.loader.request_now(job)
                } else {
                    self.loader.request(job)
                };
            }
            None => {
                self.loader.forget();
            }
        }
        self.item = item;
        self.refresh(cx);
        cx.notify();
    }

    fn heard(&mut self, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::Current(id) => self.stepped(id, cx),
            Event::Action { action, .. } if action == OPEN => self.open_item(cx),
            Event::Action { item, action } if action == LOAD => {
                let path = Path::new(item.as_ref());
                if let Some(seen) = self.seen.get_mut(path) {
                    seen.is_heavy = false;
                }
                self.refresh(cx);
            }
            Event::Arrow(arrow) => self.tell(Told::Arrow(*arrow), cx),
            Event::Close if self.closing > 0 => self.closing -= 1,
            Event::Close => {
                self.tell(Told::Closed, cx);
                self.dismiss(cx);
            }
            _ => {}
        }
    }

    /// The view went to the item `id`: the selection goes with it.
    fn stepped(&mut self, id: &str, cx: &mut Context<Self>) {
        let at = |item: &Item| self.around.iter().position(|i| i.path == item.path);
        if self.view.read(cx).current().is_none_or(|i| i.id != id) {
            return;
        }
        let (Some(was), Some(now)) =
            (self.item.as_ref().and_then(at), self.around.iter().position(|i| i.path.to_string_lossy() == id))
        else {
            return;
        };
        if was == now {
            return;
        }
        let by = now as isize - was as isize;
        if !self.picked.is_empty() {
            self.index = (self.index as isize + by).rem_euclid(self.picked.len() as isize) as usize;
            let item = self.picked.get(self.index).cloned();
            self.load(item, cx);
            self.tell(Told::Moved(self.index), cx);
        } else if let Some(tab) = self.tab() {
            tab.update(cx, |t, cx| t.select_step(by, cx));
        }
    }

    /// The items a step away, and the place of the current one among all.
    fn neighbours(&self, cx: &App) -> (Vec<Item>, Option<(usize, usize)>) {
        let Some(item) = self.item.clone() else { return (Vec::new(), None) };
        if !self.picked.is_empty() {
            let around = beside(self.index, self.picked.len()).filter_map(|i| self.picked.get(i).cloned()).collect();
            return (around, Some((self.index + 1, self.picked.len())));
        }
        let Some(tab) = self.tab() else { return (vec![item], None) };
        let tab = tab.read(cx);
        let rows = tab.rows();
        let Some(at) = tab.target().and_then(|id| rows.iter().position(|r| *r == id)) else {
            return (vec![item], None);
        };
        let of = |id: &EntryId| Some(Item::of(tab.path_of(id)?, tab.is_folder(id), None));
        let around: Vec<Item> = beside(at, rows.len())
            .filter_map(|i| if i == at { Some(item.clone()) } else { of(rows.get(i)?) })
            .collect();
        // The results come in by rank, where a place says nothing.
        (around, (!tab.showing_results()).then_some((at + 1, rows.len())))
    }

    /// Gives the view its items as far as they are known.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.item.clone() else { return };
        let (around, place) = self.neighbours(cx);
        self.around = around;
        self.look_at_new(cx);
        let window = self.window_id(cx).or_else(|| self.main_window(cx));
        let look = window.and_then(|w| cx.window(w)).map(Look::of);
        let today = Today::now();
        let items: Vec<_> = self
            .around
            .iter()
            .map(|i| {
                let picture = look
                    .as_ref()
                    .and_then(|look| crate::sysicons::icon_in(&i.path, i.is_dir, i.kind, 128., look, cx))
                    .map(|p| p.source());
                let loaded = if *i == item { &self.loaded } else { &Loaded::default() };
                let mut out = preview::view_item(i, loaded, picture).facts(preview::facts(i, loaded, &today));
                if matches!(self.source, Some(Source::App { .. })) {
                    match self.seen.get(&i.path) {
                        None => out.content = Content::Loading(None),
                        Some(seen) if seen.is_heavy => out.content = Content::Absent,
                        Some(_) => {}
                    }
                }
                out
            })
            .collect();
        let app = self.loaded.app.clone().flatten().filter(|_| !item.is_dir);
        let is_heavy = self.seen.get(&item.path).is_some_and(|s| s.is_heavy);
        let load = is_heavy.then(|| ItemAction::new(LOAD, "Load Preview").any_state());
        let actions: Vec<_> = load.into_iter().chain([ItemAction::open(app.as_deref()).any_state()]).collect();
        self.view.update(cx, |v, cx| {
            v.set_items(items, cx);
            v.show(&item.path.to_string_lossy(), cx);
            v.set_place(place, cx);
            v.set_actions(actions, cx);
        });
    }

    /// Finds out what the files of another app are that come on screen now, away from the UI: they
    /// may be anywhere.
    fn look_at_new(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.source, Some(Source::App { .. })) {
            return;
        }
        let new: Vec<PathBuf> =
            self.around.iter().filter(|i| !self.seen.contains_key(&i.path)).map(|i| i.path.clone()).collect();
        for path in new {
            let of = path.clone();
            crate::ops::background(
                cx.weak_entity(),
                move || look_at(&of),
                move |this, seen, cx| this.saw(path, seen, cx),
            );
        }
    }

    fn saw(&mut self, path: PathBuf, seen: Seen, cx: &mut Context<Self>) {
        let is_near = self.around.iter().any(|i| i.path == path);
        if !is_near || self.seen.contains_key(&path) {
            return;
        }
        if seen.is_dir {
            let folders = self.picked.iter_mut().chain(&mut self.item).filter(|i| i.path == path);
            folders.for_each(|i| *i = Item::of(path.clone(), true, None));
        }
        let is_current = self.item.as_ref().is_some_and(|i| i.path == path);
        self.seen.insert(path, seen);
        self.refresh(cx);
        // The size of a picture comes with its information.
        if is_current && self.item.as_ref().is_some_and(|i| i.kind != trove_fs::FileKind::Image) {
            self.present(cx);
        }
    }

    fn receive(&mut self, parts: Vec<preview::Part>, cx: &mut Context<Self>) {
        if let Some(item) = &self.item
            && self.loaded.changed(&parts)
        {
            self.loader.request(Job::One { path: item.path.clone(), app: self.loaded.app.is_none(), watch: false });
            self.view.update(cx, |v, cx| v.reload(cx));
        }
        let current = self.loader.current();
        let mut changed = false;
        for part in parts {
            changed |= self.loaded.take(part, current);
        }
        if !changed {
            return;
        }
        self.refresh(cx);
        if self.loaded.info.is_some() || self.loaded.gone {
            self.present(cx);
        }
        if self.walk.is_none() && self.loaded.info.as_ref().is_some_and(|i| i.is_dir) {
            self.measure_folder(current, cx);
        }
        cx.notify();
    }

    fn measure_folder(&mut self, generation: u64, cx: &mut Context<Self>) {
        let Some(item) = &self.item else { return };
        let path = item.path.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.walk = Some(stop.clone());
        crate::ops::background(
            cx.weak_entity(),
            move || trove_ops::props::usage(&[path], &stop),
            move |this, usage, cx| {
                if this.loader.current() == generation {
                    this.loaded.total = Some(usage.bytes);
                    this.refresh(cx);
                }
            },
        );
    }

    /// Waits up to `timeout` for the shown item to load: the host's pump, for tests.
    pub fn drain(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        // nd-allow(clock-in-ui): a test drain's deadline, run with no executor
        let deadline = std::time::Instant::now() + timeout;
        let waiting = self.loader.rx.try_iter().collect();
        self.receive(waiting, cx);
        while self.item.is_some() && !(self.loaded.is_known() && (self.loaded.gone || self.loaded.app.is_some())) {
            // nd-allow(clock-in-ui): as above
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(part) = self.loader.rx.recv_timeout(left) else { return };
            let mut parts = vec![part];
            parts.extend(self.loader.rx.try_iter());
            self.receive(parts, cx);
        }
        self.view.update(cx, |v, cx| v.read_now(cx));
    }

    fn open_item(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.item.clone() else { return };
        if !item.is_dir || matches!(self.source, Some(Source::App { .. })) {
            if let Some(window) = self.window_id(cx)
                && crate::keys::open_file(&item.path, window, cx)
            {
                self.tell(Told::Opened, cx);
            }
            return;
        }
        let main = self.main_window(cx);
        self.close(cx);
        if let Some(main) = main {
            cx.dispatch_action(main, &GoTo(item.path));
        }
    }
}

/// The system's panel on the selection of `tab`, where the platform has one.
// nd-allow(cfg-target-os): a panel over the app is macOS's; the desktop's viewer on Linux knows no selection.
#[cfg(target_os = "macos")]
fn in_panel(tab: &Entity<Tab>, window: &mut Window, cx: &mut App) -> bool {
    let of = |i: Item| nd::system::PreviewItem { path: i.path, source: None };
    let items: Vec<_> = preview::selection(tab.read(cx)).into_iter().map(of).collect();
    !items.is_empty() && nd::system::quick_look(window.id(), items, 0, cx)
}

// nd-allow(cfg-target-os): as above.
#[cfg(not(target_os = "macos"))]
fn in_panel(_: &Entity<Tab>, _: &mut Window, _: &mut App) -> bool {
    false
}

fn look_at(path: &Path) -> Seen {
    let Ok(found) = std::fs::metadata(path) else { return Seen { is_dir: false, is_heavy: false } };
    let is_played = matches!(kind_of(&path.to_string_lossy(), "", &[]), Kind::Video | Kind::Audio);
    let is_heavy = found.is_file()
        && !is_played
        && (found.len() > HEAVY
            || found.len() > HEAVY_REMOTE && trove_fs::is_network_path(path, &crate::env::volumes()));
    Seen { is_dir: found.is_dir(), is_heavy }
}

/// The places from the one before `at` to the one after it in a ring of `n`, each once.
fn beside(at: usize, n: usize) -> impl Iterator<Item = usize> {
    let ring = [(at + n).saturating_sub(1), at, at + 1];
    let line = [at.wrapping_sub(1), at, at + 1];
    ring.into_iter()
        .zip(line)
        .filter_map(move |(ring, line)| if n > 2 { Some(ring % n) } else { (line < n).then_some(line) })
}

#[cfg(test)]
mod tests {
    use super::beside;

    #[test]
    fn a_step_wraps_round_and_no_item_is_there_twice() {
        let places = |at, n| beside(at, n).collect::<Vec<_>>();
        assert_eq!(places(0, 1), [0]);
        assert_eq!(places(0, 2), [0, 1]);
        assert_eq!(places(1, 2), [0, 1]);
        assert_eq!(places(0, 5), [4, 0, 1]);
        assert_eq!(places(4, 5), [3, 4, 0]);
    }
}
