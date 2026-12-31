//! Space opens a window on the selection, or the system's Quick Look panel where there is one.
//! The original tab still owns the selection, so either window can move it while the preview is
//! open.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nd::core::WindowId;
use nd::platform::Target;
use nd::prelude::*;
use nd::preview::{Event, Form, ItemAction, OPEN, Preview as View};
use nd::system::PreviewItem;
use trove_fs::EntryId;

use crate::actions::GoTo;
use crate::format::Today;
use crate::preview::{self, Item, Job, Loaded, Loader};
use crate::pump::pump;
use crate::sysicons::Look;
use crate::tab::Tab;

pub struct QuickLook {
    tab: Option<WeakEntity<Tab>>,
    watch: Option<Subscription>,
    walk: Option<Arc<AtomicBool>>,
    /// The items stepped through when several were selected; empty to step through the folder.
    picked: Vec<Item>,
    index: usize,
    /// What the view has: the current item between the ones a step away.
    around: Vec<Item>,
    item: Option<Item>,
    loader: Loader,
    loaded: Loaded,
    #[cfg(target_os = "linux")]
    html: crate::html::Mode,
    render_id: u64,
    view: Entity<View>,
    /// This window opened the system's panel, which says nothing when it closes.
    panel: bool,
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
            tab: None,
            watch: None,
            walk: None,
            picked: Vec::new(),
            index: 0,
            around: Vec::new(),
            item: None,
            loader,
            loaded: Loaded::default(),
            #[cfg(target_os = "linux")]
            html: Default::default(),
            render_id: 0,
            view,
            panel: false,
            _icons: icons,
        }
    }

    pub fn is_open(&self) -> bool {
        self.tab.is_some()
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
        let items: Vec<PreviewItem> =
            preview::selection(tab.read(cx)).into_iter().map(|i| PreviewItem { path: i.path, source: None }).collect();
        // On Linux `quick_look` takes only a list of files, and could not follow the selection.
        // Without a host nothing runs the system's panel.
        // The system's panel reads files, and an archive's entries are none.
        let entries = items.iter().any(|i| trove_ops::browse::is_inside(&i.path));
        let has_panel = nd::platform::target() == Target::MacOs && crate::pump::live() && !entries;
        if items.is_empty() {
            return;
        }
        if has_panel && nd::system::quick_look(window.id(), items, 0, cx) {
            self.panel = true;
            return;
        }
        self.show(tab, cx);
    }

    pub(crate) fn show(&mut self, tab: &Entity<Tab>, cx: &mut Context<Self>) {
        let items = preview::selection(tab.read(cx));
        if items.is_empty() {
            return;
        }
        self.tab = Some(tab.downgrade());
        self.watch = Some(cx.observe(tab, |this, tab, cx| {
            let items = preview::selection(tab.read(cx));
            if items.is_empty() {
                this.close(cx);
            } else if items != this.picked {
                this.follow(items, cx);
            }
        }));
        self.follow(items, cx);
        // A picture's size, which its header has yet to give, is what its window opens at.
        if self.item.as_ref().is_some_and(|i| i.kind != trove_fs::FileKind::Image) {
            self.present(cx);
        }
    }

    fn follow(&mut self, items: Vec<Item>, cx: &mut Context<Self>) {
        self.index = 0;
        let item = items.first().cloned();
        self.picked = if items.len() > 1 { items } else { Vec::new() };
        self.load(item, cx);
    }

    fn main_window(&self, cx: &App) -> Option<WindowId> {
        self.tab.as_ref()?.upgrade()?.read(cx).window_id()
    }

    fn present(&mut self, cx: &mut Context<Self>) {
        if let Some(parent) = self.main_window(cx) {
            nd::preview::open(&self.view, parent, cx);
        }
    }

    /// Pauses what plays, which keeps its place. The system's panel can only close.
    pub(crate) fn pause(&mut self, cx: &mut App) {
        self.close_panel();
        self.view.update(cx, |v, cx| v.pause(cx));
    }

    fn close_panel(&mut self) {
        if std::mem::take(&mut self.panel) {
            nd::system::close_quick_look();
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.close_panel();
        if self.is_open() {
            self.dismiss(cx);
            self.view.update(cx, |v, cx| v.close(cx));
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.tab = None;
        self.watch = None;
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
        self.reset_render();
        self.loaded = Loaded::default();
        match &item {
            Some(i) => {
                self.loader.request(Job::One { path: i.path.clone(), is_dir: i.is_dir, app: true, watch: !i.is_dir });
            }
            None => {
                self.loader.forget();
            }
        }
        self.item = item;
        self.refresh(cx);
        cx.notify();
    }

    fn reset_render(&mut self) {
        self.render_id = self.render_id.wrapping_add(1);
        #[cfg(target_os = "linux")]
        {
            self.html = Default::default();
        }
    }

    #[cfg(target_os = "linux")]
    fn toggle_html(&mut self, id: &str, cx: &mut Context<Self>) {
        use crate::html::Mode;
        let Some(item) = self.item.as_ref().filter(|i| !i.is_dir && renders(&i.path) && i.path.to_string_lossy() == id)
        else {
            return;
        };
        let path = item.path.clone();
        if matches!(self.html, Mode::Unavailable) {
            return;
        }
        let start = matches!(self.html, Mode::Source | Mode::Failed);
        self.reset_render();
        if start {
            self.html = Mode::Loading(Arc::new(()));
            let Mode::Loading(token) = &self.html else { return };
            let active = Arc::downgrade(token);
            let request = self.render_id;
            crate::ops::background(
                cx.weak_entity(),
                move || crate::html::render(&path, active),
                move |this, result, cx| {
                    if request == this.render_id {
                        if matches!(result, Mode::Rendered(_)) {
                            this.view.update(cx, |v, cx| v.confirm(crate::html::TOGGLE, trove_i18n::tr!("Source"), cx));
                        }
                        this.html = result;
                        if let Some(message) = match this.html {
                            Mode::Unavailable => {
                                Some(trove_i18n::tr!("Install WebKitGTK 4.1 and Python GObject to render HTML."))
                            }
                            Mode::Failed => {
                                Some(trove_i18n::tr!("Couldn’t render this page. Source is still available."))
                            }
                            _ => None,
                        } {
                            this.view.update(cx, |v, cx| v.fail(crate::html::TOGGLE, message, cx));
                        }
                        this.refresh(cx);
                    }
                },
            );
        }
        self.refresh(cx);
    }

    fn heard(&mut self, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::Current(id) => self.stepped(id, cx),
            Event::Action { action, .. } if action == OPEN => self.open_item(cx),
            #[cfg(target_os = "linux")]
            Event::Action { item, action } if action == crate::html::TOGGLE => self.toggle_html(item, cx),
            Event::Retry(_) => {
                let item = self.item.take();
                self.load(item, cx);
            }
            Event::Close => self.dismiss(cx),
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
        } else if let Some(tab) = self.tab.as_ref().and_then(|t| t.upgrade()) {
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
        let Some(tab) = self.tab.as_ref().and_then(|t| t.upgrade()) else { return (vec![item], None) };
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
                let entry = preview::view_item(i, loaded, picture).facts(preview::facts(i, loaded, &today));
                #[cfg(target_os = "linux")]
                if *i == item {
                    let mut entry = entry;
                    self.html.apply(&mut entry);
                    return entry;
                }
                entry
            })
            .collect();
        let app = self.loaded.app.clone().flatten().filter(|_| !item.is_dir && !crate::archives::opens(&item.path));
        self.view.update(cx, |v, cx| {
            v.set_items(items, cx);
            v.show(&item.path.to_string_lossy(), cx);
            v.set_place(place, cx);
            let open = ItemAction::open(app.as_deref());
            #[cfg(target_os = "linux")]
            if !item.is_dir && renders(&item.path) && !matches!(self.html, crate::html::Mode::Unavailable) {
                v.set_actions([self.html.action(), open], cx);
                return;
            }
            v.set_actions([open], cx);
        });
    }

    fn receive(&mut self, parts: Vec<preview::Part>, cx: &mut Context<Self>) {
        if let Some(item) = &self.item
            && self.loaded.changed(&parts)
        {
            self.loader.request(Job::One {
                path: item.path.clone(),
                is_dir: item.is_dir,
                app: self.loaded.app.is_none(),
                watch: false,
            });
            self.reset_render();
            self.refresh(cx);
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
        if self.walk.is_none() && self.loaded.info.as_ref().is_some_and(|i| i.is_dir) && self.loaded.total.is_none() {
            self.measure_folder(current, cx);
        }
        cx.notify();
    }

    fn measure_folder(&mut self, generation: u64, cx: &mut Context<Self>) {
        // A walk finds nothing in an archive, which gave the size if it is known.
        let Some(item) = self.item.as_ref().filter(|i| !trove_ops::browse::is_inside(&i.path)) else { return };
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
        let archive = !item.is_dir && crate::archives::opens(&item.path);
        if !item.is_dir && !archive {
            self.pause(cx);
            if let Some(window) = self.window_id(cx) {
                crate::keys::open_file(&item.path, window, cx);
            }
            return;
        }
        let main = self.main_window(cx);
        self.close(cx);
        let Some(main) = main else { return };
        if archive {
            crate::archives::enter(&item.path, main, cx);
        } else {
            cx.dispatch_action(main, &GoTo(item.path));
        }
    }
}

/// Whether the page at `path` can be drawn. One in an archive has no files beside it.
#[cfg(target_os = "linux")]
fn renders(path: &std::path::Path) -> bool {
    crate::html::supports(path) && !trove_ops::browse::is_inside(path)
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
