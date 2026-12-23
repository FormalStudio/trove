//! Space opens a window on the selection, or the system's Quick Look panel where there is one.
//! The original tab still owns the selection, so either window can move it while the preview is
//! open.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nd::components::{VideoFailed, video};
use nd::core::{Point, Size, WindowId};
use nd::prelude::*;
use nd::system::PreviewItem;
use trove_fs::FileKind;
use trove_preview::Preview as Content;

use crate::actions::GoTo;
use crate::format::{self, Today};
use crate::keys::{CloseQuickLook, QUICKLOOK, QuickLookNext, QuickLookOpen, QuickLookPrevious};
use crate::preview::{self, Item, Job, Loaded, Loader, Scale, TextView};
use crate::pump::pump;
use crate::sound::{self, Sound};
use crate::tab::Tab;

/// Text Quick Look reads: more than the pane, still bounded.
const TEXT: usize = 256 * 1024;
const LINES: usize = 5000;
const FOOTER: f32 = 38.;
const MINIMUM: (f32, f32) = (420., 360.);

fn options(item: &Item, dimensions: Option<(u32, u32)>, parent: Size, origin: Option<Point>) -> WindowOptions {
    let max_w = (parent.width - 64.).clamp(MINIMUM.0, 1280.);
    let max_h = (parent.height - 64.).clamp(MINIMUM.1, 900.);
    let (w, h) = match item.kind {
        FileKind::Image => match dimensions.filter(|(w, h)| *w > 0 && *h > 0) {
            Some(dims) => {
                let (w, h) = preview::fitted(dims, (max_w - 32., max_h - 128.));
                (w + 32., h + 128.)
            }
            None => (900., 680.),
        },
        FileKind::Video => (960., 660.),
        FileKind::Audio => (680., 520.),
        FileKind::Pdf => (620., 860.),
        FileKind::Text | FileKind::Code | FileKind::Archive => (760., 600.),
        _ => (500., 420.),
    };
    let (w, h) = (w.clamp(MINIMUM.0, max_w), h.clamp(MINIMUM.1, max_h));
    let mut options = WindowOptions::main("quicklook")
        .title(item.name.clone())
        .size(size(px(w), px(h)))
        .min_size(size(px(MINIMUM.0), px(MINIMUM.1)));
    if let Some(at) = origin {
        options = options.origin(Point { x: at.x + (parent.width - w) / 2., y: at.y + (parent.height - h) / 2. });
    }
    options
}

/// Closes the preview's window, then opens the folder it showed, once the update that asked for
/// it is over: `close_window` and `dispatch_action` run every pending observer at once, and the
/// preview observes the sound it just stopped.
struct Closer {
    _watch: Subscription,
}

pub struct QuickLook {
    tab: Option<WeakEntity<Tab>>,
    window: Option<WindowId>,
    closing: Option<WindowId>,
    /// The folder to open in the main window.
    going: Option<(WindowId, GoTo)>,
    watch: Option<Subscription>,
    walk: Option<Arc<AtomicBool>>,
    /// The items stepped through when several were selected; empty to step through the folder.
    picked: Vec<Item>,
    index: usize,
    item: Option<Item>,
    loader: Loader,
    loaded: Loaded,
    text: Entity<TextView>,
    sound: Entity<Sound>,
    video_failed: bool,
    _sound: Subscription,
    _closer: Entity<Closer>,
    _icons: Option<Subscription>,
}

impl QuickLook {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let loader = Loader::new();
        pump(loader.rx.clone(), cx.weak_entity(), |this: &mut QuickLook, parts, cx| {
            this.receive(parts, cx);
            true
        });
        let sound = sound::get(cx);
        let watch = cx.observe(&sound, |_, _, cx| cx.notify());
        let icons = crate::sysicons::get(cx).map(|icons| cx.observe(&icons, |_, _, cx| cx.notify()));
        let me = cx.entity();
        let closer = cx.new(|cx| Closer {
            _watch: cx.observe(&me, |_, preview, cx| {
                let (closing, going) = preview.update(cx, |this, _| (this.closing.take(), this.going.take()));
                if let Some(id) = closing {
                    cx.close_window(id);
                }
                if let Some((main, folder)) = going {
                    cx.dispatch_action(main, &folder);
                }
            }),
        });
        Self {
            _icons: icons,
            _closer: closer,
            closing: None,
            going: None,
            tab: None,
            window: None,
            watch: None,
            walk: None,
            picked: Vec::new(),
            index: 0,
            item: None,
            loader,
            loaded: Loaded::default(),
            text: cx.new(TextView::new),
            sound,
            video_failed: false,
            _sound: watch,
        }
    }

    pub fn is_open(&self) -> bool {
        self.tab.is_some()
    }

    pub fn window_id(&self) -> Option<WindowId> {
        self.window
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
        if items.is_empty() || nd::system::quick_look(window.id(), items, 0, cx) {
            return;
        }
        self.show(tab, window.viewport_size(), window.origin(), cx);
    }

    pub(crate) fn show(&mut self, tab: &Entity<Tab>, size: Size, origin: Option<Point>, cx: &mut Context<Self>) {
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
        // Only images need the asynchronous header read to choose their initial size.
        if self.item.as_ref().is_some_and(|i| i.kind != FileKind::Image) {
            self.present(size, origin, cx);
        }
    }

    fn follow(&mut self, items: Vec<Item>, cx: &mut Context<Self>) {
        self.index = 0;
        let item = items.first().cloned();
        self.picked = if items.len() > 1 { items } else { Vec::new() };
        self.load(item, cx);
    }

    fn present(&mut self, parent: Size, origin: Option<Point>, cx: &mut Context<Self>) {
        let Some(item) = &self.item else { return };
        let options = options(item, self.loaded.info.as_ref().and_then(|i| i.dimensions), parent, origin);
        let root = cx.entity();
        let me = cx.weak_entity();
        let handle = cx.open_window(options, move |window, _| {
            window.focus("quicklook");
            window.on_should_close(move |_, cx| {
                let _ = me.update(cx, |this, cx| this.dismiss(cx));
                true
            });
            root
        });
        self.window = Some(handle.id());
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.is_open() {
            self.closing = self.window;
            self.dismiss(cx);
            cx.notify();
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.window = None;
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
        sound::stop_unless(None, cx);
        self.loaded = Loaded::default();
        self.video_failed = false;
        match &item {
            Some(i) => {
                if let Some(id) = self.window {
                    cx.set_window_title(id, i.name.clone());
                }
                self.loader.request(Job::One { path: i.path.clone(), max_text: TEXT, quick_look: true });
            }
            None => {
                self.loader.forget();
            }
        }
        self.text.update(cx, |t, cx| t.clear(cx));
        self.item = item;
        cx.notify();
    }

    /// One item on: through the picked items, or the folder's next row.
    pub fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        if !self.picked.is_empty() {
            let n = self.picked.len() as isize;
            self.index = (self.index as isize + by).rem_euclid(n) as usize;
            let item = self.picked.get(self.index).cloned();
            self.load(item, cx);
            return;
        }
        let Some(tab) = self.tab.as_ref().and_then(|t| t.upgrade()) else { return };
        tab.update(cx, |t, cx| t.select_step(by, cx));
    }

    fn receive(&mut self, parts: Vec<preview::Part>, cx: &mut Context<Self>) {
        let current = self.loader.current();
        let mut changed = false;
        for part in parts {
            if let preview::Part::Content(g, c) = &part
                && *g == current
            {
                match c {
                    Content::Text { text, truncated, .. } => {
                        let (text, truncated) = (text.clone(), *truncated);
                        self.text.update(cx, |t, cx| t.set_text(&text, truncated, LINES, cx));
                    }
                    Content::Archive { entries, total } => {
                        let (entries, total) = (entries.clone(), *total);
                        self.text.update(cx, |t, cx| t.set_names(&entries, total, cx));
                    }
                    Content::Folder { .. } => self.measure_folder(current, cx),
                    _ => {}
                }
                if self.item.as_ref().is_some_and(|i| i.kind == FileKind::Audio) {
                    let path = self.item.as_ref().map(|i| i.path.clone());
                    if let Some(path) = path
                        && matches!(c, Content::Audio { .. })
                    {
                        self.sound.update(cx, |s, cx| {
                            if s.state_of(&path).is_none() {
                                s.toggle(&path, cx);
                            }
                        });
                    }
                }
            }
            changed |= self.loaded.take(part, current);
        }
        if changed {
            if self.window.is_none() && (self.loaded.info.is_some() || self.loaded.gone) {
                let parent = self.tab.as_ref().and_then(|t| t.upgrade()).and_then(|t| t.read(cx).window_id());
                if let Some(parent) = parent.and_then(|id| cx.window(id)) {
                    self.present(parent.viewport_size(), parent.origin(), cx);
                } else {
                    self.dismiss(cx);
                }
            }
            cx.notify();
        }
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
                if this.loader.current() == generation
                    && let Some(Content::Folder { size, .. }) = &mut this.loaded.content
                {
                    *size = Some(usage.bytes);
                    cx.notify();
                }
            },
        );
    }

    /// Waits up to `timeout` for the shown item to load: the host's pump, for tests.
    pub fn drain(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        // nd-allow(clock-in-ui): a test drain's deadline, run with no executor
        let deadline = std::time::Instant::now() + timeout;
        while self.item.is_some() && !self.loaded.gone && (self.loaded.content.is_none() || self.loaded.app.is_none()) {
            // nd-allow(clock-in-ui): as above
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(part) = self.loader.rx.recv_timeout(left) else { return };
            let mut parts = vec![part];
            parts.extend(self.loader.rx.try_iter());
            self.receive(parts, cx);
        }
    }

    fn open_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.item.clone() else { return };
        if !item.is_dir {
            crate::keys::open_file(&item.path, window, cx);
            return;
        }
        let main = self.tab.as_ref().and_then(|t| t.upgrade()).and_then(|t| t.read(cx).window_id());
        self.going = main.map(|id| (id, GoTo(item.path)));
        self.close(cx);
    }

    fn position(&self, cx: &App) -> Option<String> {
        if !self.picked.is_empty() {
            return Some(format!("{} of {}", self.index + 1, self.picked.len()));
        }
        let tab = self.tab.as_ref()?.upgrade()?;
        let tab = tab.read(cx);
        if tab.extras.results.shown() {
            return None;
        }
        let at = tab.target()?;
        let i = tab.visible().iter().position(|id| *id == at)?;
        Some(format!("{} of {}", format::group(i + 1), format::group(tab.visible().len())))
    }

    fn body(&mut self, item: &Item, room: (f32, f32), window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let system = crate::sysicons::icon(&item.path, item.is_dir, item.kind, 256., window, cx);
        let theme = cx.theme();
        if item.kind == FileKind::Video && !self.video_failed && self.loaded.info.is_some() {
            let me = cx.weak_entity();
            return video(item.path.to_string_lossy().into_owned())
                .id("quicklook-video")
                .playing(true)
                .alt(item.name.clone())
                .on_error(move |_: &VideoFailed, _, cx| {
                    let _ = me.update(cx, |q, cx| {
                        q.video_failed = true;
                        cx.notify();
                    });
                })
                .size_full()
                .rounded(theme.radius.md)
                .into_any_element();
        }
        if matches!(self.loaded.content, Some(Content::Folder { .. } | Content::None)) || self.loaded.gone {
            let glyph = crate::icons::for_kind(item.kind);
            let art = match system {
                Some(picture) => picture.draw(120., 120., &item.name),
                None => icon(glyph, 120.).text_color(crate::icons::tint(item.kind, theme)).into_any_element(),
            };
            let mut labels = vec![preview::subtitle(item, &self.loaded)];
            if let Some(Content::Folder { size: Some(bytes), .. }) = self.loaded.content {
                labels[0].push_str(&format!(" · {}", format::size(bytes)));
            }
            labels.extend(
                preview::info_rows(item, &self.loaded, &Today::now())
                    .into_iter()
                    .filter(|(label, _)| matches!(*label, "Created" | "Modified"))
                    .map(|(label, value)| format!("{label} {value}")),
            );
            return v_flex()
                .id("quicklook-summary")
                .size_full()
                .items_center()
                .justify_center()
                .gap(theme.spacing.sm)
                .child(art)
                .child(preview::title_text(item.name.clone()).text_size(theme.type_scale.title))
                .children(labels.into_iter().map(|line| {
                    text(line)
                        .text_color(theme.text.secondary)
                        .text_size(theme.type_scale.footnote)
                        .tabular_nums()
                        .into_any_element()
                }))
                .into_any_element();
        }
        let sound = self.sound.read(cx).state_of(&item.path);
        let scale = Scale::Large { width: room.0, height: room.1 };
        let art = preview::art(item, system, &self.loaded, &self.text, sound, scale, theme);
        match &self.loaded.content {
            Some(Content::Audio { title, artist, album, .. }) => {
                let title = title.clone().unwrap_or_else(|| item.name.clone());
                let by: Vec<String> = [artist.clone(), album.clone()].into_iter().flatten().collect();
                h_flex()
                    .size_full()
                    .justify_center()
                    .items_center()
                    .gap(theme.spacing.xl)
                    .child(art)
                    .child(
                        v_flex()
                            .gap(theme.spacing.xs)
                            .max_w(px(360.))
                            .child(text(title).text_size(theme.type_scale.title).font_weight(FontWeight::SEMIBOLD))
                            .children(
                                by.into_iter().map(|l| text(l).text_color(theme.text.secondary).into_any_element()),
                            ),
                    )
                    .into_any_element()
            }
            _ => art,
        }
    }
}

/// One line of facts under the content.
fn facts(item: &Item, loaded: &Loaded) -> String {
    let today = Today::now();
    let mut parts = vec![item.kind.label().to_owned()];
    if let Some(info) = &loaded.info {
        if !info.is_dir {
            parts.push(format::size(info.size));
        }
        if let Some((w, h)) = info.dimensions {
            parts.push(format!("{w} \u{d7} {h}"));
        }
        if let Some(Content::Audio { duration: Some(d), .. }) = &loaded.content {
            parts.push(preview::duration_text(*d));
        }
        if let Some(t) = info.modified {
            parts.push(format!("Modified {}", today.long(t)));
        }
    }
    parts.join(" \u{b7} ")
}

impl Render for QuickLook {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(item) = self.item.clone() else { return div().into_any_element() };
        let viewport = window.viewport_size();
        let inset = 2. * f32::from(cx.theme().spacing.lg);
        let room =
            (viewport.width - inset, viewport.height - window.titlebar_insets().height.max(48.) - FOOTER - inset);
        let body = self.body(&item, room, window, cx);
        let theme = cx.theme();
        let open_label = match &self.loaded.app {
            Some(Some(app)) if !item.is_dir => format!("Open with {app}"),
            _ => "Open".to_owned(),
        };
        let position = self.position(cx);
        let header = toolbar()
            .title(item.name.clone())
            .flexible_space()
            .item(button("quicklook-open", open_label).dispatch(QuickLookOpen));
        let footer = h_flex()
            .w_full()
            .px(theme.spacing.md)
            .py(theme.spacing.sm)
            .gap(theme.spacing.md)
            .items_center()
            .child(
                div().flex_1().min_w_0().child(
                    text(facts(&item, &self.loaded))
                        .id("quicklook-facts")
                        .text_size(theme.type_scale.footnote)
                        .text_color(theme.text.secondary)
                        .tabular_nums()
                        .truncate(),
                ),
            )
            .children(position.map(|p| {
                text(p)
                    .id("quicklook-position")
                    .text_size(theme.type_scale.footnote)
                    .text_color(theme.text.secondary)
                    .tabular_nums()
                    .into_any_element()
            }));
        let summary = matches!(self.loaded.content, Some(Content::Folder { .. } | Content::None)) || self.loaded.gone;
        let content = v_flex()
            .id("quicklook")
            .focusable()
            .size_full()
            .child(div().flex_1().min_h_0().w_full().p(theme.spacing.lg).child(body))
            .when(!summary, |d| d.child(footer));
        scaffold()
            .key_context(QUICKLOOK)
            .toolbar(header)
            .content(content)
            .on_action(cx.listener(|this, _: &CloseQuickLook, _, cx| this.close(cx)))
            .on_action(cx.listener(|this, _: &QuickLookNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &QuickLookPrevious, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &QuickLookOpen, window, cx| this.open_item(window, cx)))
            .into_any_element()
    }
}
