//! The path bar: breadcrumbs of the active tab's location, Home named rather than spelled out,
//! the middle folded into a menu when the path runs long. Ctrl+L or a click past the last
//! segment turns it into a field holding the path, with Tab completing the last component from
//! a readdir off the main thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use nd::prelude::*;
use trove_fs::Volume;

use crate::actions::{FocusFiles, GoTo, OpenPlaceInNewTab, PATH_EDIT};
use crate::icons;
use crate::location::Location;
use crate::pump::pump;
use crate::tab::{Opening, Sprung, takes_files};

type OnGo = Rc<dyn Fn(Location, &mut Window, &mut App)>;

/// More segments than this fold the middle ones into the menu.
const MAX_SEGMENTS: usize = 5;
/// Room kept past the last crumb as the click target that opens the field.
const END_W: f32 = 16.;
/// The most folders a segment's menu lists beside it.
const MAX_SIBLINGS: usize = 100;
pub const FIELD: &str = "path-edit";

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub label: String,
    pub location: Location,
    pub icon: Option<Icon>,
}

impl Segment {
    fn button(&self, id: String) -> Button {
        let button = button(id, self.label.clone()).flat();
        match self.icon {
            Some(icon) => button.icon(icon),
            None => button,
        }
    }
}

pub struct PathBar {
    location: Location,
    editing: bool,
    typed: SharedString,
    completion: u64,
    volumes: Vec<Volume>,
    on_go: OnGo,
    /// The subfolders of each folder on the path, for the segments' menus, and the location
    /// they were read for.
    siblings: HashMap<PathBuf, Vec<String>>,
    siblings_of: Option<Location>,
    /// The bar's laid-out width, once it has one.
    width: Option<f32>,
    /// Each crumb's laid-out width, its leading chevron and gap included, and the "..."
    /// button's, read off an invisible copy of the whole path; `None` until laid out.
    crumbs: Vec<Option<f32>>,
    more: Option<f32>,
    metrics: Option<(u64, f32)>,
    /// The folder a drag at rest on its crumb opens: the crumbs are other ones then, and the bar
    /// takes the drop as a whole.
    sprung: Option<Sprung>,
}

impl PathBar {
    pub fn new(location: Location, on_go: impl Fn(Location, &mut Window, &mut App) + 'static) -> Self {
        Self {
            location,
            editing: false,
            typed: SharedString::default(),
            completion: 0,
            volumes: Vec::new(),
            on_go: Rc::new(on_go),
            siblings: HashMap::new(),
            siblings_of: None,
            width: None,
            crumbs: Vec::new(),
            more: None,
            metrics: None,
            sprung: None,
        }
    }

    fn set_crumb(&mut self, at: usize, width: f32, cx: &mut Context<Self>) {
        if self.crumbs.len() <= at {
            self.crumbs.resize(at + 1, None);
        }
        if width > 1. && self.crumbs[at].is_none_or(|w| (w - width).abs() > 0.5) {
            self.crumbs[at] = Some(width);
            cx.notify();
        }
    }

    fn set_more(&mut self, width: f32, cx: &mut Context<Self>) {
        if width > 1. && self.more.is_none_or(|w| (w - width).abs() > 0.5) {
            self.more = Some(width);
            cx.notify();
        }
    }

    pub fn set_width(&mut self, width: f32, cx: &mut Context<Self>) {
        if width > 1. && self.width.is_none_or(|w| (w - width).abs() > 0.5) {
            self.width = Some(width);
            cx.notify();
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// The mounts a path can start in, so a path on a volume begins with the volume's name.
    pub fn set_volumes(&mut self, volumes: &[Volume], cx: &mut Context<Self>) {
        if self.volumes != volumes {
            let previous = self.segments();
            self.volumes = volumes.to_vec();
            if self.segments() != previous {
                self.crumbs.clear();
            }
            cx.notify();
        }
    }

    pub fn set_location(&mut self, location: &Location, cx: &mut Context<Self>) {
        if self.location != *location {
            self.location = location.clone();
            self.crumbs.clear();
            self.sprung = self.sprung.take().filter(|s| location.dir() == Some(&s.dir));
            self.editing = false;
            cx.notify();
        }
    }

    pub fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = true;
        self.typed = match &self.location {
            Location::Dir(p) => with_slash(p).into(),
            Location::Recent => SharedString::default(),
        };
        window.focus(FIELD);
        cx.notify();
    }

    pub fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing {
            self.editing = false;
            cx.dispatch_action(window.id(), &FocusFiles);
            cx.notify();
        }
    }

    pub fn set_typed(&mut self, text: SharedString, cx: &mut Context<Self>) {
        self.typed = text;
        self.completion += 1;
        cx.notify();
    }

    fn submit(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = resolve(text, self.location.dir()) else { return };
        self.editing = false;
        cx.notify();
        let on_go = self.on_go.clone();
        on_go(Location::Dir(path), window, cx);
    }

    /// Tab: completes the last component to the longest prefix the folder's subfolders share.
    pub fn complete(&mut self, cx: &mut Context<Self>) {
        let Some(path) = resolve(&self.typed, self.location.dir()) else { return };
        let (dir, prefix) = if self.typed.ends_with('/') {
            (path, String::new())
        } else {
            let prefix = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            (path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/")), prefix)
        };
        self.completion += 1;
        let ticket = self.completion;
        let (tx, rx) = flume::bounded(1);
        let _ = std::thread::Builder::new().name("trove-complete".into()).spawn(move || {
            let _ = tx.send(complete_in(&dir, &prefix));
        });
        pump(rx, cx.weak_entity(), move |this: &mut PathBar, done, cx| {
            if let Some(Some(completed)) = done.into_iter().last()
                && this.completion == ticket
                && this.editing
            {
                this.typed = completed.into();
                cx.notify();
            }
            false
        });
    }

    pub fn segments(&self) -> Vec<Segment> {
        segments(&self.location, &self.volumes)
    }

    /// The folders beside `dir`, its own name among them; `None` until they have been read.
    pub fn siblings(&self, dir: &Path) -> Option<&[String]> {
        self.siblings.get(dir.parent()?).map(Vec::as_slice)
    }

    /// Reads the subfolders of every folder above the location, off the main thread, once per
    /// location.
    fn read_siblings(&mut self, cx: &mut Context<Self>) {
        if self.siblings_of.as_ref() == Some(&self.location) {
            return;
        }
        self.siblings_of = Some(self.location.clone());
        let Some(dir) = self.location.dir() else { return };
        let parents: Vec<PathBuf> = dir.ancestors().skip(1).map(Path::to_path_buf).collect();
        let current = dir.to_path_buf();
        let asked = self.location.clone();
        crate::ops::background(
            cx.weak_entity(),
            move || parents.into_iter().map(|p| (subfolders(&p, &current), p)).collect::<Vec<_>>(),
            move |this: &mut PathBar, found, cx| {
                if this.siblings_of.as_ref() == Some(&asked) {
                    this.siblings = found.into_iter().map(|(names, p)| (p, names)).collect();
                    cx.notify();
                }
            },
        );
    }
}

/// `dir`'s subfolders in natural order, the hidden ones left out unless `on` passes through one.
fn subfolders(dir: &Path, on: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) || e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') || on.starts_with(dir.join(n)))
        .collect();
    names.sort_by(|a, b| trove_fs::natural_cmp(a, b));
    names.truncate(MAX_SIBLINGS);
    names
}

/// A segment's right-click menu, read from the path bar when it opens.
fn crumb_menu(bar: WeakEntity<PathBar>, dir: PathBuf) -> impl Fn(ContextMenu, &mut Window, &mut App) -> ContextMenu {
    move |menu, _, cx| {
        crate::presses::take_turn(cx);
        let siblings = bar.upgrade().and_then(|b| b.read(cx).siblings(&dir).map(<[String]>::to_vec));
        crate::menus::crumb(menu, &dir, siblings.as_deref())
    }
}

/// `typed` as an absolute path: `~` is home, a relative path starts at `cwd`.
fn resolve(typed: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let typed = typed.trim();
    if typed.is_empty() {
        return None;
    }
    let home = &crate::env::get().home;
    let path = if typed == "~" {
        home.clone()
    } else if let Some(rest) = typed.strip_prefix("~/") {
        home.join(rest)
    } else if typed.starts_with('/') {
        PathBuf::from(typed)
    } else {
        cwd?.join(typed)
    };
    Some(path)
}

fn with_slash(p: &Path) -> String {
    let s = p.display().to_string();
    if s.ends_with('/') { s } else { format!("{s}/") }
}

/// The completed path for `prefix` among `dir`'s subfolders: exact case first, then any case.
fn complete_in(dir: &Path, prefix: &str) -> Option<String> {
    let names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) || e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') || prefix.starts_with('.'))
        .collect();
    let exact: Vec<&String> = names.iter().filter(|n| n.starts_with(prefix)).collect();
    let lower = prefix.to_lowercase();
    let matches =
        if exact.is_empty() { names.iter().filter(|n| n.to_lowercase().starts_with(&lower)).collect() } else { exact };
    let first = matches.first()?;
    let common = matches.iter().skip(1).fold(first.as_str(), |acc, n| common_prefix(acc, n));
    let base = with_slash(dir);
    Some(if matches.len() == 1 { format!("{base}{common}/") } else { format!("{base}{common}") })
}

fn common_prefix<'a>(a: &'a str, b: &str) -> &'a str {
    let end = a
        .char_indices()
        .zip(b.chars())
        .find(|((_, x), y)| x != y)
        .map_or_else(|| a.len().min(b.len()), |((i, _), _)| i);
    &a[..end]
}

/// The breadcrumbs for `location`: the place it sits in (Home, Trash, a volume, the
/// computer), then every folder down to it.
pub fn segments(location: &Location, volumes: &[Volume]) -> Vec<Segment> {
    let Location::Dir(path) = location else {
        return vec![Segment { label: "Recent".into(), location: Location::Recent, icon: Some(icons::recent()) }];
    };
    let env = crate::env::get();
    let mount = crate::location::volume_above(path, &env.home, volumes);
    let (base, label, icon) = if path.starts_with(&env.trash) {
        (env.trash.clone(), "Trash".to_owned(), Icon::Trash)
    } else if let Some(v) = mount {
        let label = if v.label.is_empty() {
            v.mount_point.file_name().map_or_else(|| "Volume".to_owned(), |n| n.to_string_lossy().into_owned())
        } else {
            v.label.clone()
        };
        (v.mount_point.clone(), label, icons::for_volume(v.kind))
    } else if path.starts_with(&env.home) {
        (env.home.clone(), "Home".to_owned(), icons::for_place(trove_fs::PlaceIcon::Home))
    } else {
        (PathBuf::from("/"), "Computer".to_owned(), icons::for_volume(trove_fs::VolumeKind::Root))
    };
    let mut out = vec![Segment { label, location: Location::Dir(base.clone()), icon: Some(icon) }];
    let mut at = base.clone();
    if let Ok(rest) = path.strip_prefix(&base) {
        for c in rest.components() {
            at.push(c);
            out.push(Segment {
                label: c.as_os_str().to_string_lossy().into_owned(),
                location: Location::Dir(at.clone()),
                icon: None,
            });
        }
    }
    out
}

/// What the fold fits crumbs into: the bar's width and each crumb's own, laid out.
struct Fit {
    bar: f32,
    crumbs: Vec<f32>,
    more: f32,
}

/// Which segments show and which fold into the menu. The current folder always shows. Crumbs
/// fold from the middle outwards, the ones next to the current folder last, then the first one
/// goes too. Without measurements yet, the first and the last few show.
fn fold<'a>(segments: &'a [Segment], fit: Option<&Fit>) -> (Vec<(usize, &'a Segment)>, Vec<&'a Segment>) {
    let n = segments.len();
    let Some(fit) = fit.filter(|f| f.crumbs.len() == n && n > 1) else {
        if n <= MAX_SEGMENTS {
            return (segments.iter().enumerate().collect(), Vec::new());
        }
        let cut = n - (MAX_SEGMENTS - 2);
        let shown = std::iter::once((0, &segments[0])).chain(segments.iter().enumerate().skip(cut)).collect();
        return (shown, segments[1..cut].iter().collect());
    };
    let budget = fit.bar - END_W;
    if n <= MAX_SEGMENTS && fit.crumbs.iter().sum::<f32>() <= budget {
        return (segments.iter().enumerate().collect(), Vec::new());
    }
    // The tail that fits beside the first crumb and the "..." button, else beside the button alone.
    let tail = |with_first: bool| -> usize {
        let cap = if with_first { MAX_SEGMENTS - 1 } else { MAX_SEGMENTS }.min(n - usize::from(with_first));
        let mut used = fit.more + if with_first { fit.crumbs[0] } else { 0. } + fit.crumbs[n - 1];
        let mut t = 1;
        while t < cap && used + fit.crumbs[n - 1 - t] <= budget {
            used += fit.crumbs[n - 1 - t];
            t += 1;
        }
        t
    };
    let with_first = fit.crumbs[0] + fit.more + fit.crumbs[n - 1] <= budget;
    let t = tail(with_first);
    let cut = n - t;
    let mut shown: Vec<(usize, &Segment)> = Vec::new();
    if with_first {
        shown.push((0, &segments[0]));
    }
    shown.extend(segments.iter().enumerate().skip(cut));
    let folded: Vec<&Segment> = segments[usize::from(with_first)..cut].iter().collect();
    if folded.is_empty() {
        return (segments.iter().enumerate().collect(), Vec::new());
    }
    (shown, folded)
}

fn enclosing_folders(id: &'static str, items: Vec<(String, PathBuf)>) -> Button {
    menu_button(id, Icon::symbolic("view-more-symbolic", Icon::Ellipsis), move |mut menu, _, _| {
        for (label, path) in &items {
            menu = menu.item(label.clone(), GoTo(path.clone()));
        }
        menu
    })
    .tooltip("Enclosing folders")
}

fn separator(color: Hsla, window: &Window) -> AnyElement {
    if !crate::theme::adwaita() {
        return icon(Icon::ChevronRight, 12.).text_color(color).into_any_element();
    }
    if let Some(source) = crate::sysicons::path_separator(window) {
        image(source).size(px(16.)).tint(color).into_any_element()
    } else {
        text("/").text_color(color).into_any_element()
    }
}

impl PathBar {
    /// An invisible copy of the whole path and of the "..." button, laid out only to report how
    /// wide each crumb is.
    fn measuring(&self, segments: &[Segment], window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let weak = cx.weak_entity();
        let theme = &crate::theme::on_view(cx);
        let chevron = || separator(theme.text.tertiary, window);
        let gap = f32::from(theme.spacing.xs);
        let last = segments.len().saturating_sub(1);
        let mut row = h_flex().absolute().h(px(0.)).overflow_hidden().items_center();
        for (i, seg) in segments.iter().enumerate() {
            let face = if i == last {
                h_flex()
                    .gap(theme.spacing.xs)
                    .px(theme.spacing.xs)
                    .when_some(seg.icon, |d, glyph| d.child(icon(glyph, 16.)))
                    .child(text(seg.label.clone()).font_weight(FontWeight::SEMIBOLD))
                    .into_any_element()
            } else {
                seg.button(format!("measure-{i}")).into_any_element()
            };
            let at = weak.clone();
            row = row.child(
                h_flex()
                    .flex_shrink_0()
                    .gap(theme.spacing.xs)
                    .when(i > 0, |d| d.child(chevron()))
                    .child(face)
                    .on_resize(move |e, _, cx| {
                        let _ = at.update(cx, |this, cx| this.set_crumb(i, e.width + gap, cx));
                    }),
            );
        }
        let at = weak;
        row.child(
            h_flex()
                .flex_shrink_0()
                .gap(theme.spacing.xs)
                .child(chevron())
                .child(enclosing_folders("measure-more", Vec::new()))
                .on_resize(move |e, _, cx| {
                    let _ = at.update(cx, |this, cx| this.set_more(e.width + gap, cx));
                }),
        )
    }
}

impl Render for PathBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.read_siblings(cx);
        if !cx.is_dragging() {
            self.sprung = None;
        }
        if self.editing {
            let (change, submit) = (cx.weak_entity(), cx.weak_entity());
            return h_flex()
                .min_w(if crate::theme::adwaita() { px(0.) } else { px(200.) })
                .flex_1()
                .child(
                    text_field(FIELD)
                        .text(self.typed.clone())
                        .label("Location")
                        .placeholder("Go to a folder")
                        .when(crate::theme::adwaita(), |f| f.select_on_focus(0..self.typed.chars().count()))
                        .key_context(PATH_EDIT)
                        .flex_1()
                        .on_change(move |e: &TextChanged, _, cx| {
                            let _ = change.update(cx, |this, cx| this.set_typed(e.text.clone(), cx));
                        })
                        .on_submit(move |e: &TextSubmitted, window, cx| {
                            let _ = submit.update(cx, |this, cx| this.submit(&e.text, window, cx));
                        }),
                )
                .into_any_element();
        }
        let generation = cx.try_global::<nd::theme::ThemeState>().map_or(0, |state| state.0.generation());
        let metrics = (generation, window.scale_factor());
        if self.metrics != Some(metrics) {
            self.metrics = Some(metrics);
            self.crumbs.clear();
            self.more = None;
        }
        let segments = self.segments();
        let measured: Option<Vec<f32>> =
            (self.crumbs.len() == segments.len()).then(|| self.crumbs.iter().copied().collect()).flatten();
        let fit = self.width.zip(measured).zip(self.more).map(|((bar, crumbs), more)| Fit { bar, crumbs, more });
        // AT-SPI exposes the clipped measurement buttons while they are mounted.
        let measuring = (segments.len() > 1 && fit.is_none()).then(|| self.measuring(&segments, window, cx));
        let theme = &crate::theme::on_view(cx);
        let (shown, folded) = fold(&segments, fit.as_ref());
        let last = segments.len().saturating_sub(1);
        let resized = cx.weak_entity();
        let mut row = h_flex()
            .id("pathbar")
            .when(crate::theme::adwaita(), |d| {
                d.h(theme.control.regular)
                    .rounded(theme.radius.md)
                    .bg(theme.text.primary.opacity(0.1))
                    .px(theme.spacing.sm)
            })
            .min_w(px(120.))
            .relative()
            .flex_1()
            .overflow_hidden()
            .items_center()
            .gap(theme.spacing.xs)
            .on_resize(move |e, _, cx| {
                let _ = resized.update(cx, |this, cx| this.set_width(e.width, cx));
            });
        let opened = self.sprung.as_ref().map(|sprung| {
            let (over, bar) = (cx.weak_entity(), cx.weak_entity());
            let (on_go, to) = (self.on_go.clone(), Location::Dir(sprung.dir.clone()));
            sprung.over(
                move |e, cx| {
                    let _ = over.update(cx, |this, cx| {
                        Sprung::dragged(&mut this.sprung, e);
                        cx.notify();
                    });
                },
                move |window, cx| {
                    let opens = bar.update(cx, |this, _| this.sprung.as_mut().and_then(Sprung::open).is_some());
                    if opens == Some(true) {
                        on_go(to.clone(), window, cx);
                    }
                },
            )
        });
        row = row.children(measuring);
        let mut previous: Option<usize> = None;
        for (n, (i, seg)) in shown.iter().enumerate() {
            if n > 0 {
                row = row.child(separator(theme.text.tertiary, window));
            }
            let gap = if n == 0 { *i > 0 } else { previous.is_some_and(|p| p + 1 < *i) };
            previous = Some(*i);
            if gap && !folded.is_empty() {
                let items =
                    folded.iter().filter_map(|s| Some((s.label.clone(), s.location.dir()?.to_path_buf()))).collect();
                row = row.child(enclosing_folders("crumb-more", items)).child(separator(theme.text.tertiary, window));
            }
            if *i == last {
                let menu = seg.location.dir().map(|d| crumb_menu(cx.weak_entity(), d.to_path_buf()));
                row = row.child(
                    h_flex()
                        .id("crumb-current")
                        .min_w_0()
                        .when_some(menu, |d, menu| d.context_menu(menu))
                        .gap(theme.spacing.xs)
                        .px(theme.spacing.xs)
                        .when_some(seg.icon, |d, glyph| d.child(icon(glyph, 16.).text_color(theme.text.primary)))
                        .child(
                            text(seg.label.clone())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text.primary)
                                .truncate(),
                        ),
                );
            } else {
                let on_go = self.on_go.clone();
                let target = seg.location.clone();
                let bar = cx.weak_entity();
                let b = seg
                    .button(format!("crumb-{i}"))
                    .on_click(move |_: &ClickEvent, window, cx| on_go(target.clone(), window, cx));
                let crumb = div().id(format!("crumb-drop-{i}")).flex_shrink_0().child(b);
                row = row.child(match seg.location.dir().map(Path::to_path_buf) {
                    Some(dest) => {
                        let tab_dest = dest.clone();
                        let opened = dest.clone();
                        takes_files(crumb, dest.clone())
                            .context_menu(crumb_menu(cx.weak_entity(), dest.clone()))
                            .on_middle_click(move |_: &MiddleClickEvent, window, cx| {
                                cx.dispatch_action(window.id(), &OpenPlaceInNewTab(Location::Dir(tab_dest.clone())));
                            })
                            .on_spring_load(move |_: &SpringLoaded, _, cx| {
                                let _ = bar.update(cx, |this, cx| {
                                    this.sprung = Some(Sprung::new(opened.clone(), Opening::Here));
                                    cx.notify();
                                });
                            })
                    }
                    None => crumb,
                });
            }
        }
        let edit = cx.weak_entity();
        row.child(div().id("pathbar-end").flex_1().h(theme.control.regular).on_tap(move |_: &TapEvent, window, cx| {
            let _ = edit.update(cx, |this, cx| this.edit(window, cx));
        }))
        .children(opened)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_prefixes() {
        assert_eq!(common_prefix("Documents", "Downloads"), "Do");
        assert_eq!(common_prefix("Music", "Music"), "Music");
        assert_eq!(common_prefix("a", ""), "");
    }

    fn seg(l: &str) -> Segment {
        Segment { label: l.into(), location: Location::Recent, icon: None }
    }

    fn labels(v: &[(usize, &Segment)]) -> Vec<String> {
        v.iter().map(|(_, s)| s.label.clone()).collect()
    }

    #[test]
    fn folding_keeps_the_first_and_the_last_three() {
        let all: Vec<Segment> = ["Home", "a", "b", "c", "d", "e", "f"].map(seg).to_vec();
        let (shown, folded) = fold(&all, None);
        let folded: Vec<&str> = folded.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels(&shown), ["Home", "d", "e", "f"]);
        assert_eq!(folded, ["a", "b", "c"]);
    }

    #[test]
    fn the_current_folder_shows_at_every_width() {
        let all: Vec<Segment> = ["Home", "Projects", "trove", "picker-build", "files"].map(seg).to_vec();
        let crumbs = vec![80., 110., 70., 120., 60.];
        let mut last_shown = 0;
        for bar in (40..1000).step_by(8) {
            let fit = Fit { bar: bar as f32, crumbs: crumbs.clone(), more: 40. };
            let (shown, folded) = fold(&all, Some(&fit));
            assert_eq!(shown.last().map(|(_, s)| s.label.as_str()), Some("files"), "width {bar}");
            assert_eq!(shown.len() + folded.len(), all.len(), "width {bar}");
            assert!(shown.len() >= last_shown, "width {bar} shows fewer than a narrower bar");
            last_shown = shown.len();
        }
        let fit = |bar: f32| Fit { bar, crumbs: crumbs.clone(), more: 40. };
        assert_eq!(labels(&fold(&all, Some(&fit(100.))).0), ["files"]);
        assert_eq!(labels(&fold(&all, Some(&fit(330.))).0), ["Home", "picker-build", "files"]);
        assert_eq!(labels(&fold(&all, Some(&fit(1000.))).0), ["Home", "Projects", "trove", "picker-build", "files"]);
    }
}
