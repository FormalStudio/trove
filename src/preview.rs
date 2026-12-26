//! The preview pane: the selection's contents (nd's own preview) over Finder's information rows.
//! The information loads on a worker after the selection rests for a moment, so arrowing through a
//! folder starts no work at all; a newer selection makes every older answer stale. Quick Look has
//! the same loader, and the columns view's last column is this pane.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nd::prelude::*;
use nd::preview::{Form, ItemIcon, Kind, Preview as View, kind_of};
use nd::theme::Ground;
use trove_fs::FileKind;
use trove_preview::Info;

use crate::filewatch::FileWatch;
use crate::format::{self, Today};
use crate::icons;
use crate::pump::pump;
use crate::tab::Tab;

/// How long the selection has to rest before its preview loads.
pub const DEBOUNCE: Duration = Duration::from_millis(60);

// The worker.

#[derive(Clone, Debug)]
pub enum Job {
    One {
        path: PathBuf,
        /// Whether to find the default app's name too.
        app: bool,
        /// Whether to tell of changes to the file from here on.
        watch: bool,
    },
    /// The total apparent size of files picked together (folders count nothing).
    Total(Vec<PathBuf>),
}

#[derive(Debug)]
pub enum Part {
    /// The information, and whether the file is a film or a song by its name and does not start like
    /// one, so that nothing plays it.
    Info(u64, Box<Info>, bool),
    /// The default app's name, for Quick Look's "Open with".
    App(u64, Option<String>),
    Total(u64, u64),
    /// The path could not be stat'd.
    Gone(u64),
    Watch(u64, FileWatch),
    /// The file changed, by the watch of this generation.
    Changed(u64),
    /// The file is no longer there, by the same.
    Removed(u64),
}

impl Part {
    fn generation(&self) -> u64 {
        match self {
            Part::Info(g, ..)
            | Part::App(g, _)
            | Part::Total(g, _)
            | Part::Watch(g, _)
            | Part::Gone(g)
            | Part::Changed(g)
            | Part::Removed(g) => *g,
        }
    }
}

impl Part {
    /// Whether it is what the loader of `generation` found of the file, there or not.
    pub fn is_first_answer(&self, generation: u64) -> bool {
        matches!(self, Part::Info(g, ..) | Part::Gone(g) if *g == generation)
    }
}

struct Asked {
    generation: u64,
    job: Job,
    /// Whether to wait for a newer one first.
    rests: bool,
}

/// A debounced preview worker: only the newest request that rests for [`DEBOUNCE`] runs, each
/// on a thread of its own, so a slow thumbnailer never holds up the next file.
pub struct Loader {
    tx: flume::Sender<Asked>,
    pub rx: flume::Receiver<Part>,
    generation: Arc<AtomicU64>,
}

impl Loader {
    pub fn new() -> Self {
        let (tx, jobs) = flume::unbounded::<Asked>();
        let (out, rx) = flume::unbounded();
        let generation = Arc::new(AtomicU64::new(0));
        let current = generation.clone();
        let _ = std::thread::Builder::new().name("trove-preview-debounce".into()).spawn(move || {
            while let Ok(mut job) = jobs.recv() {
                while job.rests {
                    match jobs.recv_timeout(DEBOUNCE) {
                        Ok(newer) => job = newer,
                        Err(flume::RecvTimeoutError::Timeout) => break,
                        Err(flume::RecvTimeoutError::Disconnected) => return,
                    }
                }
                if job.generation != current.load(Ordering::Relaxed) {
                    continue;
                }
                let (out, current) = (out.clone(), current.clone());
                let _ = std::thread::Builder::new()
                    .name("trove-preview".into())
                    .spawn(move || run(job.generation, job.job, &out, &current));
            }
        });
        Self { tx, rx, generation }
    }

    /// Asks for `job`, making every earlier answer stale; returns its generation.
    pub fn request(&self, job: Job) -> u64 {
        self.ask(job, true)
    }

    /// As [`request`](Self::request), at once.
    pub fn request_now(&self, job: Job) -> u64 {
        self.ask(job, false)
    }

    fn ask(&self, job: Job, rests: bool) -> u64 {
        let generation = self.forget();
        let _ = self.tx.send(Asked { generation, job, rests });
        generation
    }

    /// Makes every answer in flight stale without asking for anything.
    pub fn forget(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn current(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }
}

impl Default for Loader {
    fn default() -> Self {
        Self::new()
    }
}

fn run(g: u64, job: Job, out: &flume::Sender<Part>, current: &AtomicU64) {
    let stale = || current.load(Ordering::Relaxed) != g;
    match job {
        Job::One { path, app, watch } => {
            // Before the file is read, so no change falls between the two.
            if watch {
                let changes = out.clone();
                let told =
                    move |is_there| drop(changes.send(if is_there { Part::Changed(g) } else { Part::Removed(g) }));
                if let Some(watch) = FileWatch::new(&path, told) {
                    let _ = out.send(Part::Watch(g, watch));
                }
            }
            let Some(info) = trove_preview::info_blocking(&path) else {
                let _ = out.send(Part::Gone(g));
                return;
            };
            let mime = info.mime.clone();
            let cannot_play = !info.is_dir && is_no_recording(&path, &mime);
            let _ = out.send(Part::Info(g, Box::new(info), cannot_play));
            if app && !stale() {
                let name = trove_ops::apps_for(&mime).split().0.map(|a| a.name.clone());
                let _ = out.send(Part::App(g, name));
            }
        }
        Job::Total(paths) => {
            let total =
                paths.iter().filter_map(|p| std::fs::metadata(p).ok()).filter(|m| !m.is_dir()).map(|m| m.len()).sum();
            let _ = out.send(Part::Total(g, total));
        }
    }
}

/// How much of a file tells what it is.
const HEAD: u64 = 8192;

/// Whether the name and type of the file at `path` say film or song, and its first bytes nothing.
/// nd shows such a file by its icon alone and tells of no trouble.
fn is_no_recording(path: &Path, mime: &str) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if !matches!(kind_of(&name, mime, &[]), Kind::Video | Kind::Audio) {
        return false;
    }
    // Opening a pipe waits for its writer, and opening a device can set it going.
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut head = Vec::new();
    let read = std::fs::File::open(path).and_then(|file| file.take(HEAD).read_to_end(&mut head));
    read.is_ok() && kind_of(&name, mime, &head) == Kind::Other
}

// What is shown.

/// The item a preview is about, from what the listing already knows: enough to draw the title
/// and the icon before anything loads.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub path: PathBuf,
    pub name: String,
    pub kind: FileKind,
    pub is_dir: bool,
    /// The folder it sits in, shown for search results and Recent, where it is not the tab's.
    pub place: Option<String>,
}

impl Item {
    pub fn of(path: PathBuf, is_dir: bool, place: Option<String>) -> Self {
        let name =
            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        let kind = if is_dir { FileKind::Folder } else { FileKind::from_name(&name) };
        Self { path, name, kind, is_dir, place }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Subject {
    /// Nothing selected: the folder itself.
    Folder {
        title: String,
        items: usize,
        path: Option<PathBuf>,
    },
    One(Item),
    Many(Vec<PathBuf>),
}

/// What loaded for the subject so far.
#[derive(Default)]
pub struct Loaded {
    pub info: Option<Info>,
    pub app: Option<Option<String>>,
    /// The bytes of files picked together, or in a folder.
    pub total: Option<u64>,
    pub gone: bool,
    /// See [`Part::Info`].
    cannot_play: bool,
    /// The watch on the file, by the generation it reports as.
    watch: Option<(u64, FileWatch)>,
    /// The file changed, and its information is on the way again.
    again: bool,
}

impl Loaded {
    /// Whether one of `parts` says that the file changed. What loaded stays until it is replaced.
    pub fn changed(&mut self, parts: &[Part]) -> bool {
        let told = |w: &(u64, FileWatch)| parts.iter().any(|p| matches!(p, Part::Changed(g) if *g == w.0));
        let changed = self.watch.as_ref().is_some_and(told);
        self.again |= changed;
        changed
    }

    /// Whether one of `parts` says that the file is no longer there.
    pub fn removed(&self, parts: &[Part]) -> bool {
        self.watch.as_ref().is_some_and(|w| parts.iter().any(|p| matches!(p, Part::Removed(g) if *g == w.0)))
    }

    /// Somebody found the file, there and now.
    pub fn found(&self) {
        if let Some((_, watch)) = &self.watch {
            watch.found();
        }
    }

    /// Why the file does not play, where nd says nothing of it: in the words nd has for a film that
    /// its player gave up on.
    fn trouble(&self) -> Option<&'static str> {
        self.cannot_play.then_some("This kind of file isn\u{2019}t supported")
    }

    /// Whether the information is there and up to date.
    pub fn is_known(&self) -> bool {
        self.gone || self.info.is_some() && !self.again
    }

    /// Takes one part in; false when it belongs to an older request.
    pub fn take(&mut self, part: Part, current: u64) -> bool {
        if part.generation() != current {
            return false;
        }
        match part {
            Part::Info(_, i, cannot_play) => {
                self.info = Some(*i);
                self.cannot_play = cannot_play;
                (self.gone, self.again) = (false, false);
            }
            Part::Watch(g, watch) => {
                self.watch = Some((g, watch));
                return false;
            }
            Part::Changed(_) | Part::Removed(_) => return false,
            Part::App(_, a) => self.app = Some(a),
            Part::Total(_, t) => self.total = Some(t),
            Part::Gone(_) => self.gone = true,
        }
        true
    }
}

/// Where `path`'s folder is, the way the results list says it: relative to Home.
pub fn place_of(path: &Path, home: &Path) -> String {
    let Some(dir) = path.parent() else { return String::new() };
    match dir.strip_prefix(home) {
        Ok(rel) if rel.as_os_str().is_empty() => "Home".to_owned(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => dir.display().to_string(),
    }
}

/// The selection of `tab` as preview items, in order.
pub fn selection(tab: &Tab) -> Vec<Item> {
    let place = tab.extras.results.shown() || tab.location() == &crate::location::Location::Recent;
    let home = &crate::env::get().home;
    tab.selected()
        .iter()
        .filter_map(|id| {
            let path = tab.path_of(id)?;
            let place = place.then(|| place_of(&path, home));
            Some(Item::of(path, tab.is_folder(id), place))
        })
        .collect()
}

// The pane.

pub struct Preview {
    tab: Option<WeakEntity<Tab>>,
    subject: Option<Subject>,
    loader: Loader,
    loaded: Loaded,
    view: Entity<View>,
    /// The picture the view has for the file's type.
    picture: Option<ImageSource>,
    ground: Ground,
    visible: bool,
    /// The pane's width, which the user drags.
    width: f32,
    _watch: Option<Subscription>,
    _icons: Option<Subscription>,
}

impl Preview {
    /// `ground` is the pane it sits on, whose text colours it takes.
    pub fn new(ground: Ground, cx: &mut Context<Self>) -> Self {
        let loader = Loader::new();
        pump(loader.rx.clone(), cx.weak_entity(), |this: &mut Preview, parts, cx| {
            this.receive(parts, cx);
            true
        });
        let icons = crate::sysicons::get(cx).map(|icons| cx.observe(&icons, |_, _, cx| cx.notify()));
        Self {
            _icons: icons,
            tab: None,
            subject: None,
            loader,
            loaded: Loaded::default(),
            view: cx.new(|cx| View::new(Form::Pane, cx)),
            picture: None,
            ground,
            visible: true,
            width: PANE_W,
            _watch: None,
        }
    }

    pub fn set_tab(&mut self, tab: &Entity<Tab>, cx: &mut Context<Self>) {
        self._watch = Some(cx.observe(tab, |this, tab, cx| this.follow(&tab, cx)));
        self.tab = Some(tab.downgrade());
        self.subject = None;
        self.follow(tab, cx);
    }

    pub fn width(&self) -> f32 {
        self.width
    }

    pub fn set_width(&mut self, width: f32, cx: &mut Context<Self>) {
        if (self.width - width).abs() >= 0.5 {
            self.width = width;
            cx.notify();
        }
    }

    /// The pane only loads while it shows.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if !visible {
            // Closing, the pane keeps what it shows, unless that would be heard after it is gone.
            if self.view.read(cx).is_playing() {
                self.set_subject(None, cx);
            }
        } else if let Some(tab) = self.tab.as_ref().and_then(|t| t.upgrade()) {
            self.subject = None;
            self.follow(&tab, cx);
        }
    }

    /// The title it shows, for tests.
    pub fn title(&self) -> Option<String> {
        match self.subject.as_ref()? {
            Subject::Folder { title, .. } => Some(title.clone()),
            Subject::One(item) => Some(item.name.clone()),
            Subject::Many(paths) => Some(format::items(paths.len())),
        }
    }

    pub fn loaded(&self) -> &Loaded {
        &self.loaded
    }

    /// The file's contents, as they show over its information.
    pub fn view(&self) -> &Entity<View> {
        &self.view
    }

    fn follow(&mut self, tab: &Entity<Tab>, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        let subject = {
            let t = tab.read(cx);
            let mut items = selection(t);
            match items.len() {
                0 => Subject::Folder {
                    title: t.title(),
                    items: t.visible().len(),
                    path: t.location().dir().map(PathBuf::from),
                },
                1 => Subject::One(items.remove(0)),
                _ => Subject::Many(items.into_iter().map(|i| i.path).collect()),
            }
        };
        if self.subject.as_ref() != Some(&subject) {
            self.set_subject(Some(subject), cx);
        }
    }

    /// Shows `item` with no tab to follow: the columns view's last column.
    pub fn show(&mut self, item: Option<Item>, cx: &mut Context<Self>) {
        let subject = item.map(Subject::One);
        if self.subject != subject {
            self.set_subject(subject, cx);
        }
    }

    fn set_subject(&mut self, subject: Option<Subject>, cx: &mut Context<Self>) {
        self.loaded = Loaded::default();
        self.picture = None;
        match &subject {
            Some(Subject::One(item)) => {
                self.loader.request(Job::One { path: item.path.clone(), app: false, watch: true });
            }
            Some(Subject::Many(paths)) => {
                self.loader.request(Job::Total(paths.clone()));
            }
            Some(Subject::Folder { .. }) | None => {
                self.loader.forget();
            }
        }
        self.subject = subject;
        self.refresh(cx);
        cx.notify();
    }

    /// Gives the view the file, or takes it away where a folder or several files show.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let item = match &self.subject {
            Some(Subject::One(item)) if !item.is_dir => Some(view_item(item, &self.loaded, self.picture.clone())),
            _ => None,
        };
        self.view.update(cx, |v, cx| v.set_items(item, cx));
    }

    fn receive(&mut self, parts: Vec<Part>, cx: &mut Context<Self>) {
        if let Some(Subject::One(item)) = &self.subject
            && self.loaded.changed(&parts)
        {
            self.loader.request(Job::One { path: item.path.clone(), app: false, watch: false });
            self.view.update(cx, |v, cx| v.reload(cx));
        }
        let current = self.loader.current();
        let mut changed = false;
        for part in parts {
            changed |= self.loaded.take(part, current);
        }
        if changed {
            self.refresh(cx);
            cx.notify();
        }
    }

    /// Waits up to `timeout` for the current subject to load: the host's pump, for tests.
    pub fn drain(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        // nd-allow(clock-in-ui): a test drain's deadline, run with no executor
        let deadline = std::time::Instant::now() + timeout;
        let waiting = self.loader.rx.try_iter().collect();
        self.receive(waiting, cx);
        loop {
            let done = match &self.subject {
                Some(Subject::One(_)) => self.loaded.is_known(),
                Some(Subject::Many(_)) => self.loaded.total.is_some(),
                _ => true,
            };
            if done {
                self.view.update(cx, |v, cx| v.read_now(cx));
                return;
            }
            // nd-allow(clock-in-ui): as above
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(part) = self.loader.rx.recv_timeout(left) else { return };
            let mut parts = vec![part];
            parts.extend(self.loader.rx.try_iter());
            self.receive(parts, cx);
        }
    }
}

/// The pane element, told whether the inspector shows so a hidden pane loads nothing.
pub fn pane(preview: &Entity<Preview>, visible: bool, cx: &mut App) -> Entity<Preview> {
    preview.update(cx, |p, cx| p.set_visible(visible, cx));
    preview.clone()
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(subject) = self.subject.clone() else { return v_flex().id("preview").size_full() };
        let picture = match &subject {
            Subject::Folder { path: Some(path), .. } => {
                crate::sysicons::icon(path, true, FileKind::Folder, FOLDER_ART, window, cx)
            }
            Subject::One(item) => crate::sysicons::icon(&item.path, item.is_dir, item.kind, FOLDER_ART, window, cx),
            _ => None,
        };
        if self.picture.is_none()
            && let (Subject::One(item), Some(picture)) = (&subject, &picture)
            && !item.is_dir
        {
            self.picture = Some(picture.source());
            self.refresh(cx);
        }
        let theme = &cx.theme().on(self.ground);
        let today = Today::now();
        let body = match &subject {
            Subject::Folder { title, items, .. } => v_flex()
                .items_center()
                .gap(theme.spacing.sm)
                .child(art_box(px(PANE_ART)).child(match picture {
                    Some(picture) => picture.draw(FOLDER_ART, FOLDER_ART, ""),
                    None => icon(Icon::Folder, 96.).text_color(theme.accent).into_any_element(),
                }))
                .child(title_text(title.clone()))
                .child(quiet(format::items(*items), theme)),
            Subject::Many(paths) => {
                let mut lines = vec![format::items(paths.len())];
                if let Some(total) = self.loaded.total {
                    lines.push(format::size(total));
                }
                v_flex()
                    .items_center()
                    .gap(theme.spacing.sm)
                    .child(art_box(px(PANE_ART)).child(icon(Icon::Copy, 80.).text_color(theme.text.secondary)))
                    .child(title_text(lines.remove(0)))
                    .children(lines.into_iter().map(|l| quiet(l, theme).into_any_element()))
            }
            Subject::One(item) => v_flex()
                .items_center()
                .gap(theme.spacing.sm)
                .child(if item.is_dir {
                    art_box(px(PANE_ART))
                        .child(match picture {
                            Some(picture) => picture.draw(FOLDER_ART, FOLDER_ART, &item.name),
                            None => icon(Icon::Folder, 96.).text_color(theme.accent).into_any_element(),
                        })
                        .into_any_element()
                } else {
                    self.contents(item, theme).into_any_element()
                })
                .child(title_text(item.name.clone()))
                .child(quiet(subtitle(item, &self.loaded), theme))
                .child(info_section(item, &self.loaded, &today, theme)),
        };
        v_flex().id("preview").size_full().overflow_y_scroll().p(theme.spacing.lg).child(body)
    }
}

impl Preview {
    /// The box the file shows in: a picture's own shape, room to read for a document.
    fn contents(&self, item: &Item, theme: &Theme) -> Div {
        let width = (self.width - 2. * f32::from(theme.spacing.lg)).max(1.);
        let info = self.loaded.info.as_ref();
        let kind = kind_of(&item.name, info.map_or("", |i| i.mime.as_str()), &[]);
        let shape = info.and_then(|i| i.dimensions).filter(|(w, h)| *w > 0 && *h > 0);
        let height = match (kind, shape) {
            (Kind::Image, Some((w, h))) => (h as f32 * (width / w as f32).min(1.)).clamp(96., PANE_ART_MOST),
            (Kind::Video, _) => (width * 9. / 16.).max(PANE_ART),
            (Kind::Audio, _) => SONG,
            (Kind::Pdf | Kind::Markdown | Kind::Text | Kind::Table | Kind::Archive, _) => {
                (width * 1.2).clamp(PANE_ART, PANE_ART_MOST)
            }
            _ => PANE_ART,
        };
        let paper = matches!(kind, Kind::Pdf | Kind::Markdown | Kind::Text | Kind::Table | Kind::Archive);
        div()
            .id("preview-contents")
            .relative()
            .w_full()
            .h(px(height))
            .rounded(theme.radius.md)
            .overflow_hidden()
            .when(paper, |d| d.border_1().border_color(theme.border.subtle).bg(theme.surface.view))
            .child(self.view.clone())
            .children(self.loaded.trouble().map(|why| {
                div().absolute().left_0().right_0().bottom(theme.spacing.xl).child(quiet(why.to_owned(), theme))
            }))
    }
}

// Drawing.

/// The pane's picture box height, until a file asks for another.
pub const PANE_ART: f32 = 190.;
/// The most of the pane a file's contents take, so that its information stays in sight.
const PANE_ART_MOST: f32 = 420.;
/// A song's cover, title and controls.
const SONG: f32 = 320.;

/// How large the OS's icon for a file or folder is drawn in the pane.
const FOLDER_ART: f32 = 128.;

/// The pane's width until the user drags it.
pub const PANE_W: f32 = 260.;
/// The least the pane narrows to, by a drag or for a narrow window.
pub const PANE_MIN: f32 = 220.;

/// What nd's preview knows the file at `path` by: the path, and for one that is no text a name that
/// no path is, since what two such paths look like can be the same.
pub fn id_of(path: &Path) -> String {
    match path.to_str() {
        Some(path) => path.to_owned(),
        None => path.as_os_str().as_encoded_bytes().iter().fold("\0".to_owned(), |id, byte| format!("{id}{byte:02x}")),
    }
}

/// `item` as nd's preview takes it, `picture` being the system's for its type.
pub fn view_item(item: &Item, loaded: &Loaded, picture: Option<ImageSource>) -> nd::preview::Item {
    let icon = picture.map_or_else(|| ItemIcon::Icon(icons::for_kind(item.kind)), ItemIcon::Picture);
    let file = nd::preview::Item::file(&item.path).icon(icon);
    let mut out = nd::preview::Item { id: id_of(&item.path).into(), ..file };
    if let Some((w, h)) = loaded.info.as_ref().and_then(|i| i.dimensions).filter(|(w, h)| *w > 0 && *h > 0) {
        out = out.pixels(w, h);
    }
    out
}

/// What Quick Look says of `item` beside its name.
pub fn facts(item: &Item, loaded: &Loaded, today: &Today) -> Vec<String> {
    let mut out = vec![item.kind.label().to_owned()];
    let Some(info) = &loaded.info else { return out };
    if let Some(items) = info.items {
        out.push(format::items(items));
    }
    if let Some(bytes) = if info.is_dir { loaded.total } else { Some(info.size) } {
        out.push(format::size(bytes));
    }
    if let Some((w, h)) = info.dimensions {
        out.push(format!("{w} \u{d7} {h}"));
    }
    if let Some(t) = info.modified {
        out.push(format!("Modified {}", today.long(t)));
    }
    out.extend(loaded.trouble().map(str::to_owned));
    out
}

pub fn art_box(height: Pixels) -> Div {
    div().w_full().h(height).flex().items_center().justify_center()
}

pub fn title_text(s: String) -> Text {
    text(s).id("preview-title").font_weight(FontWeight::SEMIBOLD).text_center().line_clamp(3)
}

fn quiet(s: String, theme: &Theme) -> Text {
    text(s).text_size(theme.type_scale.footnote).text_color(theme.text.secondary).text_center().tabular_nums()
}

/// "Image · 1.2 MB" under the name.
pub fn subtitle(item: &Item, loaded: &Loaded) -> String {
    let kind = item.kind.label().to_owned();
    match &loaded.info {
        Some(Info { items: Some(items), .. }) => format!("{kind} \u{b7} {}", format::items(*items)),
        Some(info) if !info.is_dir => format!("{kind} \u{b7} {}", format::size(info.size)),
        _ => kind,
    }
}

/// Finder's information rows, less what the subtitle above them already says (the kind, the
/// size, a folder's count).
pub fn info_rows(item: &Item, loaded: &Loaded, today: &Today) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(info) = &loaded.info {
        if let Some((w, h)) = info.dimensions {
            rows.push(("Dimensions", format!("{w} \u{d7} {h}")));
        }
        if let Some(t) = info.created {
            rows.push(("Created", today.long(t)));
        }
        if let Some(t) = info.modified {
            rows.push(("Modified", today.long(t)));
        }
        rows.push(("Permissions", info.access.label().to_owned()));
        let owner = if info.group.is_empty() || info.group == info.owner {
            info.owner.clone()
        } else {
            format!("{} ({})", info.owner, info.group)
        };
        rows.push(("Owner", owner));
        if let Some(target) = &info.link_target {
            rows.push(("Points to", target.display().to_string()));
        }
    }
    if let Some(place) = &item.place {
        rows.push(("Where", place.clone()));
    }
    rows
}

pub fn info_section(item: &Item, loaded: &Loaded, today: &Today, theme: &Theme) -> Div {
    let rows = info_rows(item, loaded, today);
    v_flex()
        .id("preview-info")
        .w_full()
        .pt(theme.spacing.md)
        .gap(theme.spacing.xs)
        .child(
            text("Information")
                .text_size(theme.type_scale.footnote)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text.secondary),
        )
        .child(separator())
        .children(rows.into_iter().map(|(label, value)| {
            h_flex()
                .w_full()
                .gap(theme.spacing.sm)
                .items_start()
                .child(text(label).text_size(theme.type_scale.footnote).text_color(theme.text.secondary).flex_none())
                .child(
                    div().flex_1().min_w_0().flex().justify_end().child(
                        text(value).text_size(theme.type_scale.footnote).tabular_nums().text_right().line_clamp(3),
                    ),
                )
                .into_any_element()
        }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_pipe_named_like_a_film_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let (pipe, junk) = (dir.path().join("pipe.mp4"), dir.path().join("junk.mp4"));
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        std::fs::write(&junk, b"\0\x01\x02\x03junk\xff").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for path in [pipe, junk] {
                let _ = tx.send(is_no_recording(&path, "video/mp4"));
            }
        });
        let next = || rx.recv_timeout(Duration::from_secs(10));
        assert_eq!((next(), next()), (Ok(false), Ok(true)));
    }
}
