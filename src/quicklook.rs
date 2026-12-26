//! Space shows the selection in the system's preview: macOS's Quick Look panel, and on Linux the
//! desktop's viewer. Elsewhere it opens a window here. The original tab still owns the selection,
//! so either window can move it while the preview is open. The viewer is `trove --preview`, which
//! opens the same window on the files of another app, Trove's own windows among them.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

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
    /// The desktop's viewer has them.
    Desktop {
        shown: Shown,
        _watch: Subscription,
        _told: Subscription,
    },
}

/// What the desktop's viewer was given of a tab.
#[derive(Clone)]
struct Shown {
    tab: WeakEntity<Tab>,
    files: Vec<PathBuf>,
    index: usize,
    /// Several were selected, and the arrows step through those alone.
    is_picked: bool,
}

/// The most files that the viewer is given of a folder, those around the current one.
const MOST: usize = 10_000;

thread_local! {
    /// Whose files the desktop's viewer has: it shows those of one window at a time.
    static SHOWS: Cell<Option<EntityId>> = const { Cell::new(None) };
}

/// What the user did in the window on another app's files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Told {
    Moved(usize),
    Arrow(Arrow),
    Opened,
    Closed,
    /// The file is no longer there.
    Gone,
}

/// What another app's file is, seen before anything of it is read.
#[derive(Clone, Copy, Debug)]
struct Seen {
    is_dir: bool,
    /// Shown only when the user asks, for its size and where it is.
    is_heavy: bool,
    /// The user asked.
    is_wanted: bool,
    /// What tells another state of the file from this one.
    stamp: Option<(SystemTime, u64)>,
}

impl Seen {
    fn is_held_back(&self) -> bool {
        self.is_heavy && !self.is_wanted
    }
}

/// Why a file is looked at again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Again {
    /// It is the current one now, and was read when it was not.
    Current,
    /// It changed on screen.
    Changed,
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
    me: EntityId,
    source: Option<Source>,
    on_told: Option<OnTold>,
    /// The other app's files as far as they were looked at.
    seen: HashMap<PathBuf, Seen>,
    /// [`Event::Close`]s still to come of windows closed here.
    closing: usize,
    /// Counts the previews, so that a file that took its time to open closes no later one.
    turn: u64,
    /// The file that is being opened.
    opening: Option<PathBuf>,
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
            me: cx.entity_id(),
            source: None,
            on_told: None,
            seen: HashMap::new(),
            closing: 0,
            turn: 0,
            opening: None,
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
        match &self.source {
            Some(Source::Desktop { .. }) => self.is_shown_there(),
            source => source.is_some(),
        }
    }

    /// Whether the desktop's viewer still has this one's files.
    fn is_shown_there(&self) -> bool {
        SHOWS.get() == Some(self.me)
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
            Source::App { .. } | Source::Desktop { .. } => None,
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
        if !in_panel(tab, window, cx) && !self.show_in_viewer(tab, cx) {
            self.show(tab, cx);
        }
    }

    /// Hands the selection to the desktop's viewer. False where there is none.
    fn show_in_viewer(&mut self, tab: &Entity<Tab>, cx: &mut Context<Self>) -> bool {
        // nd-allow(cfg-target-os): nd reaches a viewer on Linux alone; macOS has its panel.
        if !cfg!(target_os = "linux") || !crate::pump::live() {
            return false;
        }
        let Some(shown) = shown_of(tab, cx) else { return true };
        if !hand_to_viewer(&shown, cx) {
            return false;
        }
        SHOWS.set(Some(self.me));
        let watch = cx.observe(tab, |this, tab, cx| this.tab_changed(&tab, cx));
        let me = cx.weak_entity();
        let told = nd::system::on_quick_look(cx, move |event, cx| {
            let _ = me.update(cx, |this, cx| this.viewer_told(&event, cx));
        });
        self.source = Some(Source::Desktop { shown, _watch: watch, _told: told });
        true
    }

    /// The viewer goes along with the selection, and with the folder's files.
    fn tab_changed(&mut self, tab: &Entity<Tab>, cx: &mut Context<Self>) {
        let is_shown_there = self.is_shown_there();
        let Some(Source::Desktop { shown, .. }) = &mut self.source else { return };
        if !is_shown_there {
            self.source = None;
            return;
        }
        let Some(now) = shown_of(tab, cx) else { return self.close(cx) };
        // The place among several picked ones is the viewer's alone.
        let is_same = now.files == shown.files && (now.index == shown.index || now.is_picked && shown.is_picked);
        if !is_same {
            *shown = now.clone();
            hand_to_viewer(&now, cx);
        }
    }

    fn viewer_told(&mut self, event: &nd::system::QuickLookEvent, cx: &mut Context<Self>) {
        let is_shown_there = self.is_shown_there();
        let Some(Source::Desktop { shown, .. }) = &mut self.source else { return };
        if !is_shown_there {
            self.source = None;
            return;
        }
        match event {
            nd::system::QuickLookEvent::Moved { index } => {
                shown.index = *index;
                let path = shown.files.get(*index).filter(|_| !shown.is_picked).cloned();
                if let (Some(path), Some(tab)) = (path, shown.tab.upgrade()) {
                    tab.update(cx, |t, cx| t.select_path(&path, cx));
                }
            }
            nd::system::QuickLookEvent::Closed => {
                self.source = None;
                SHOWS.set(None);
            }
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
        self.source = Some(Source::App { over, token });
        self.view.update(cx, |v, _| v.set_arrows_ask(asks));
        let is_dir = |path: &Path| self.seen.get(path).is_some_and(|s| s.is_dir);
        let items: Vec<Item> = paths.into_iter().map(|p| Item::of(p.clone(), is_dir(&p), None)).collect();
        let is_same = self.item.as_ref() == items.get(index);
        self.follow(items, index, cx);
        if is_same {
            // Others are beside it now.
            self.refresh(cx);
        }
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
        if matches!(self.source, Some(Source::Desktop { .. })) {
            self.source = None;
            if self.is_shown_there() {
                SHOWS.set(None);
                nd::system::close_quick_look();
            }
        } else if self.is_open() {
            self.dismiss(cx);
            self.closing += 1;
            self.view.update(cx, |v, cx| v.close(cx));
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.turn += 1;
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
        if let Some(path) = self.item.as_ref().map(|i| i.path.clone()).filter(|p| self.seen.contains_key(p)) {
            self.look_again(path, Again::Current, cx);
        }
        cx.notify();
    }

    fn heard(&mut self, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::Current(id) => self.stepped(id, cx),
            Event::Action { action, .. } if action == OPEN => self.open_item(cx),
            Event::Action { item, action } if action == LOAD => {
                let path = self.around.iter().map(|i| &i.path).find(|p| preview::id_of(p) == **item);
                if let Some(seen) = path.and_then(|p| self.seen.get_mut(p)) {
                    seen.is_wanted = true;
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
            (self.item.as_ref().and_then(at), self.around.iter().position(|i| preview::id_of(&i.path) == id))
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
                        Some(seen) if seen.is_held_back() => out.content = Content::Absent,
                        Some(_) => {}
                    }
                }
                out
            })
            .collect();
        let app = self.loaded.app.clone().flatten().filter(|_| !item.is_dir);
        let is_held_back = self.seen.get(&item.path).is_some_and(Seen::is_held_back);
        let load = is_held_back.then(|| ItemAction::new(LOAD, "Load Preview").any_state());
        let actions: Vec<_> = load.into_iter().chain([ItemAction::open(app.as_deref()).any_state()]).collect();
        self.view.update(cx, |v, cx| {
            v.set_items(items, cx);
            v.show(&preview::id_of(&item.path), cx);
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

    /// As [`look_at_new`](Self::look_at_new), for a file that was seen before.
    fn look_again(&mut self, path: PathBuf, why: Again, cx: &mut Context<Self>) {
        let of = path.clone();
        crate::ops::background(
            cx.weak_entity(),
            move || look_at(&of),
            move |this, seen, cx| this.saw_again(path, seen, why, cx),
        );
    }

    /// Reads the file once more where it is not what it was, unless it is too large by now.
    fn saw_again(&mut self, path: PathBuf, seen: Seen, why: Again, cx: &mut Context<Self>) {
        let is_current = self.item.as_ref().is_some_and(|i| i.path == path);
        let Some(before) = self.seen.get(&path).copied().filter(|_| is_current) else { return };
        if before.stamp == seen.stamp {
            return;
        }
        if why == Again::Current {
            // What the view has is of another file, or of one that is gone.
            self.seen.remove(&path);
            self.refresh(cx);
        }
        self.seen.insert(path, Seen { is_wanted: before.is_wanted, ..seen });
        self.refresh(cx);
        if why == Again::Changed {
            self.view.update(cx, |v, cx| v.reload(cx));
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
            let path = item.path.clone();
            self.loader.request(Job::One { path: path.clone(), app: self.loaded.app.is_none(), watch: false });
            if matches!(self.source, Some(Source::App { .. })) {
                self.look_again(path, Again::Changed, cx);
            } else {
                self.view.update(cx, |v, cx| v.reload(cx));
            }
        }
        // A tab's list loses the file by itself.
        if matches!(self.source, Some(Source::App { .. })) && self.loaded.removed(&parts) {
            self.tell(Told::Gone, cx);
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
            if self.opening.as_ref() == Some(&item.path) {
                return;
            }
            self.opening = Some(item.path.clone());
            // The file, and what says which app opens it, can be on a mount that does not answer.
            let (turn, path) = (self.turn, item.path.clone());
            crate::ops::background(
                cx.weak_entity(),
                move || trove_ops::open(&[path]),
                move |this, opened, cx| this.has_opened(&item, turn, opened, cx),
            );
            return;
        }
        let main = self.main_window(cx);
        self.close(cx);
        if let Some(main) = main {
            cx.dispatch_action(main, &GoTo(item.path));
        }
    }

    fn has_opened(&mut self, item: &Item, turn: u64, opened: Result<(), String>, cx: &mut Context<Self>) {
        self.opening.take_if(|path| *path == item.path);
        let is_shown = self.turn == turn && self.item.as_ref().is_some_and(|i| i.path == item.path);
        if let Some(window) = self.window_id(cx)
            && crate::keys::has_opened(opened, &item.path, window, cx)
            && is_shown
        {
            self.tell(Told::Opened, cx);
        }
    }
}

/// What the desktop's viewer is to have of `tab`: what is selected, and the rows around a single one.
/// `None` where nothing is selected.
fn shown_of(tab: &Entity<Tab>, cx: &App) -> Option<Shown> {
    let weak = tab.downgrade();
    let tab = tab.read(cx);
    let picked = tab.selected();
    let is_picked = picked.len() > 1;
    let ids = if is_picked { &picked[..] } else { tab.rows() };
    let target = tab.target().filter(|_| !picked.is_empty())?;
    let at = if is_picked { 0 } else { ids.iter().position(|id| *id == target)? };
    let first = at.saturating_sub(MOST / 2).min(ids.len().saturating_sub(MOST));
    let files: Vec<PathBuf> = ids.iter().skip(first).take(MOST).filter_map(|id| tab.path_of(id)).collect();
    let path = tab.path_of(&ids[at])?;
    let index = files.iter().position(|p| *p == path)?;
    Some(Shown { tab: weak, files, index, is_picked })
}

fn hand_to_viewer(shown: &Shown, cx: &mut App) -> bool {
    let Some(window) = shown.tab.upgrade().and_then(|t| t.read(cx).window_id()) else { return false };
    let items = shown.files.iter().map(|path| nd::system::PreviewItem { path: path.clone(), source: None }).collect();
    nd::system::quick_look(window, items, shown.index, cx)
}

/// The system's panel on the selection of `tab`, where the platform has one.
// nd-allow(cfg-target-os): a panel over the app is macOS's.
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
    let Ok(found) = std::fs::metadata(path) else {
        return Seen { is_dir: false, is_heavy: false, is_wanted: false, stamp: None };
    };
    let is_played = matches!(kind_of(&path.to_string_lossy(), "", &[]), Kind::Video | Kind::Audio);
    let is_heavy = found.is_file()
        && !is_played
        && (found.len() > HEAVY
            || found.len() > HEAVY_REMOTE && trove_fs::is_network_path(path, &crate::env::volumes()));
    let stamp = found.modified().ok().map(|time| (time, found.len()));
    Seen { is_dir: found.is_dir(), is_heavy, is_wanted: false, stamp }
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
