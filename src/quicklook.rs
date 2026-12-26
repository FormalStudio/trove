//! Space shows the selection in the system's preview: macOS's Quick Look panel, and on Linux the
//! desktop's viewer. Elsewhere it opens a window here. The original tab still owns the selection,
//! so either window can move it while the preview is open. The viewer is `trove --preview`, which
//! opens the same window on the files of another app, Trove's own windows among them.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nd::core::WindowId;
use nd::prelude::*;
use nd::preview::{Arrow, Content, Data, Event, Form, ItemAction, OPEN, Preview as View};
use trove_fs::EntryId;

use crate::actions::GoTo;
use crate::format::Today;
use crate::preview::{self, Item, Job, Loaded, Loader};
use crate::pump::pump;
use crate::seen::{Files, Look as FileLook, Seen, Verdict};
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

/// How long the window waits for the size of what it opens on.
const FIRST_LOOK: Duration = Duration::from_millis(150);

/// The action on a heavy file.
const LOAD: &str = "load";

type OnTold = Rc<dyn Fn(Told, &mut App)>;

pub struct QuickLook {
    me: EntityId,
    source: Option<Source>,
    on_told: Option<OnTold>,
    /// What is known of the other app's files.
    files: Files,
    /// [`Event::Close`]s still to come of windows closed here.
    closing: usize,
    /// Counts the previews, so that a file that took its time to open closes no later one.
    turn: u64,
    /// The file that is being opened.
    opening: Option<PathBuf>,
    /// Stops what measures the folder on screen, in the state it was in when that began.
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
            files: Files::default(),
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
        let Some(shown) = shown_of(tab, None, cx) else { return true };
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
        let Some(now) = shown_of(tab, shown.files.get(shown.index).map(PathBuf::as_path), cx) else {
            return self.close(cx);
        };
        let is_same = now.files == shown.files && now.index == shown.index;
        *shown = now.clone();
        if !is_same {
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
                let (Some(path), Some(tab)) = (shown.files.get(*index).cloned(), shown.tab.upgrade()) else { return };
                if shown.is_picked {
                    // It can be at the end of what the viewer has of a long selection.
                    self.tab_changed(&tab, cx);
                } else {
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
        let items: Vec<Item> = paths
            .into_iter()
            .map(|p| {
                let is_dir = self.files.is_dir(&p);
                Item::of(p, is_dir, None)
            })
            .collect();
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
        self.files.clear();
        self.picked.clear();
        self.load(None, cx);
    }

    fn load(&mut self, item: Option<Item>, cx: &mut Context<Self>) {
        if self.item == item {
            return;
        }
        self.forget_size();
        self.loaded = Loaded::default();
        match &item {
            Some(i) => {
                let job = Job::One { path: i.path.clone(), app: true, watch: true };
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
        // What was read ahead can be old by now. The loader's answer brings another look.
        if let Some(path) = self.item.as_ref().map(|i| i.path.clone()).filter(|p| self.files.state(p).is_some()) {
            let look = self.files.look(path, true);
            self.take_look(look, cx);
        }
        cx.notify();
    }

    fn heard(&mut self, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::Current(id) => self.stepped(id, cx),
            Event::Action { action, .. } if action == OPEN => self.open_item(cx),
            Event::Action { item, action } if action == LOAD => {
                if let Some(path) = self.around.iter().map(|i| &i.path).find(|p| preview::id_of(p) == **item) {
                    self.files.want(path);
                }
                self.refresh(cx);
            }
            // It was in another state than the look found by the time it was read.
            Event::Changed(id) => {
                if let Some(path) = self.around.iter().map(|i| &i.path).find(|p| preview::id_of(p) == **id) {
                    let look = self.files.look(path.clone(), true);
                    self.take_look(look, cx);
                }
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
                    out.content = match self.files.state(&i.path) {
                        _ if self.files.is_held_back(&i.path) => Content::Absent,
                        Some(state) => Content::Ready(Data::File { path: i.path.clone(), state }),
                        None => Content::Loading(None),
                    };
                }
                out
            })
            .collect();
        let app = self.loaded.app.clone().flatten().filter(|_| !item.is_dir);
        let load = self.files.is_held_back(&item.path).then(|| ItemAction::new(LOAD, "Load Preview").any_state());
        let actions: Vec<_> = load.into_iter().chain([ItemAction::open(app.as_deref()).any_state()]).collect();
        self.view.update(cx, |v, cx| {
            v.set_items(items, cx);
            v.show(&preview::id_of(&item.path), cx);
            v.set_place(place, cx);
            v.set_actions(actions, cx);
        });
    }

    /// Finds out what the files of another app are that come on screen now.
    fn look_at_new(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.source, Some(Source::App { .. })) {
            return;
        }
        let near: Vec<&Path> = self.around.iter().map(|i| i.path.as_path()).collect();
        for look in self.files.stay(&near) {
            self.take_look(look, cx);
        }
    }

    fn take_look(&mut self, look: FileLook, cx: &mut Context<Self>) {
        crate::ops::background(
            cx.weak_entity(),
            move || {
                let seen = look.take();
                (look, seen)
            },
            |this, (look, seen), cx| this.saw(&look, seen, cx),
        );
    }

    fn saw(&mut self, look: &FileLook, seen: Seen, cx: &mut Context<Self>) {
        let verdict = self.files.saw(look, seen);
        let is_current = self.item.as_ref().is_some_and(|i| i.path == look.path);
        if is_current && seen.is_there() {
            self.loaded.found();
        }
        match verdict {
            // The view may have given up what it was to read, and tries again now.
            Verdict::Holds => return self.refresh(cx),
            Verdict::Gone if is_current => return self.tell(Told::Gone, cx),
            Verdict::First | Verdict::Other | Verdict::Gone => {}
        }
        if verdict != Verdict::Gone {
            let changed = |i: &&mut Item| i.path == look.path && i.is_dir != seen.is_dir;
            let changed = self.picked.iter_mut().chain(&mut self.item).filter(changed);
            changed.for_each(|i| *i = Item::of(look.path.clone(), seen.is_dir, None));
        }
        if is_current && verdict == Verdict::Other {
            self.forget_size();
            if seen.is_dir && self.loaded.info.is_some() {
                self.measure_folder(cx);
            }
        }
        self.refresh(cx);
        // The size of a picture comes with its information.
        if is_current
            && verdict == Verdict::First
            && self.item.as_ref().is_some_and(|i| i.kind != trove_fs::FileKind::Image)
        {
            self.present(cx);
        }
    }

    fn receive(&mut self, parts: Vec<preview::Part>, cx: &mut Context<Self>) {
        let is_apps = matches!(self.source, Some(Source::App { .. }));
        let current = self.loader.current();
        // The watch stands by now, or there is none.
        let mut is_told = parts.iter().any(|p| p.is_first_answer(current));
        let path = self.item.as_ref().map(|i| i.path.clone());
        if let Some(path) = path.clone()
            && self.loaded.changed(&parts)
        {
            self.loader.request(Job::One { path, app: self.loaded.app.is_none(), watch: false });
            is_told = true;
            // The look says it of another app's file.
            if !is_apps {
                self.forget_size();
                self.view.update(cx, |v, cx| v.reload(cx));
            }
        }
        // A tab's list loses the file by itself.
        let is_removed = self.loaded.removed(&parts);
        if let Some(path) = path.filter(|_| is_apps && (is_told || is_removed)) {
            let look = self.files.look(path, !is_removed);
            self.take_look(look, cx);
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
            self.measure_folder(cx);
        }
        cx.notify();
    }

    fn forget_size(&mut self) {
        if let Some(stop) = self.walk.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.loaded.total = None;
    }

    fn measure_folder(&mut self, cx: &mut Context<Self>) {
        let Some(item) = &self.item else { return };
        let path = item.path.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.walk = Some(stop.clone());
        let walk = stop.clone();
        crate::ops::background(
            cx.weak_entity(),
            move || trove_ops::props::usage(&[path], &stop),
            move |this, usage, cx| {
                if this.walk.as_ref().is_some_and(|w| Arc::ptr_eq(w, &walk)) {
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

/// What the desktop's viewer is to have of `tab`: what is selected, from the file at `current` on if
/// that is part of it, and the rows around a single one. `None` where nothing is selected.
fn shown_of(tab: &Entity<Tab>, current: Option<&Path>, cx: &App) -> Option<Shown> {
    let weak = tab.downgrade();
    let tab = tab.read(cx);
    let picked = tab.selected();
    let is_picked = picked.len() > 1;
    let ids = if is_picked { &picked[..] } else { tab.rows() };
    let target = tab.target().filter(|_| !picked.is_empty())?;
    let at = if is_picked {
        ids.iter().position(|id| current.is_some() && tab.path_of(id).as_deref() == current).unwrap_or(0)
    } else {
        ids.iter().position(|id| *id == target)?
    };
    let files: Vec<PathBuf> = part_of(at, ids.len()).filter_map(|i| tab.path_of(&ids[i])).collect();
    let path = tab.path_of(&ids[at])?;
    let index = files.iter().position(|p| *p == path)?;
    Some(Shown { tab: weak, files, index, is_picked })
}

/// The places among `n` files that the viewer is given where `at` is on screen: all of them, or
/// [`MOST`] in a row with the last before the first. It has thousands on either side, and stays as
/// it is for thousands of steps.
fn part_of(at: usize, n: usize) -> impl Iterator<Item = usize> {
    const STEPS: usize = MOST / 2;
    let first = if n > MOST { at / STEPS * STEPS + n - MOST / 4 } else { 0 };
    (first..first + n.min(MOST)).map(move |i| i % n)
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

/// The places from the one before `at` to the one after it in a ring of `n`, each once.
fn beside(at: usize, n: usize) -> impl Iterator<Item = usize> {
    let ring = [(at + n).saturating_sub(1), at, at + 1];
    let line = [at.wrapping_sub(1), at, at + 1];
    ring.into_iter()
        .zip(line)
        .filter_map(move |(ring, line)| if n > 2 { Some(ring % n) } else { (line < n).then_some(line) })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{MOST, beside, part_of};

    #[test]
    fn a_step_wraps_round_and_no_item_is_there_twice() {
        let places = |at, n| beside(at, n).collect::<Vec<_>>();
        assert_eq!(places(0, 1), [0]);
        assert_eq!(places(0, 2), [0, 1]);
        assert_eq!(places(1, 2), [0, 1]);
        assert_eq!(places(0, 5), [4, 0, 1]);
        assert_eq!(places(4, 5), [3, 4, 0]);
    }

    #[test]
    fn a_part_of_a_long_list_has_the_files_beside_the_one_on_screen() {
        assert_eq!(part_of(2, 3).collect::<Vec<_>>(), [0, 1, 2]);
        assert!(part_of(0, MOST).eq(0..MOST));
        for n in [MOST + 1, MOST * 2 + 7] {
            for at in [0, 1, MOST / 2 - 1, MOST / 2, MOST - 1, n - 2, n - 1] {
                let part: Vec<usize> = part_of(at, n).collect();
                let i = part.iter().position(|p| *p == at).unwrap();
                assert_eq!([part[i - 1], part[i + 1]], [(at + n - 1) % n, (at + 1) % n], "{at} of {n}");
                assert_eq!(part.iter().collect::<std::collections::HashSet<_>>().len(), MOST);
            }
        }
    }
}
