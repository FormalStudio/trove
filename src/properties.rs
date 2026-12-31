//! The Properties sheet: what an item is, its size (a folder's added up off the main thread),
//! where it is, its dates, owner and group, and its permissions as checkboxes that apply through
//! `Op::SetPermissions`, so Undo takes a change back. Over several items it shows what they share
//! and their total size; a checkbox the items disagree on shows mixed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use trove_i18n::{tr, tr_mark, tr_n};

use nd::prelude::*;
use trove_fs::FileKind;
use trove_ops::marks::{self, Edit, Marks};
use trove_ops::props::Usage;
use trove_ops::{JobId, Op, OpEvent};

use crate::conflict::home_relative;
use crate::format::{self, Today};
use crate::ops::{self, Origin};

/// Who a permission row is for, by the shift of its three bits.
const WHO: [(&str, &str, u32); 3] =
    [(tr_mark!("Owner"), "owner", 6), (tr_mark!("Group"), "group", 3), (tr_mark!("Others"), "others", 0)];
const WHAT: [(&str, &str, u32); 3] =
    [(tr_mark!("Read"), "read", 4), (tr_mark!("Write"), "write", 2), (tr_mark!("Execute"), "execute", 1)];

/// What the sheet reads about its items, off the main thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub files: usize,
    pub folders: usize,
    /// The one kind every item shares.
    pub kind: Option<String>,
    /// The folder every item is in.
    pub location: Option<PathBuf>,
    pub link_target: Option<PathBuf>,
    pub created: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub owner: Option<String>,
    pub group: Option<String>,
    /// Each item's permission bits, links followed.
    pub modes: Vec<(PathBuf, u32)>,
    /// This process may change every item's permissions.
    pub editable: bool,
    /// Each item's tags and rating, where the system keeps them.
    pub marks: Vec<(PathBuf, Marks)>,
}

/// One value when every item gives the same, else `None`.
fn shared<T: PartialEq + Clone>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|v| v == first).then_some(first)
}

fn read_facts(paths: &[PathBuf]) -> Facts {
    let infos: Vec<trove_preview::Info> = paths.iter().filter_map(|p| trove_preview::info_blocking(p)).collect();
    let folders = infos.iter().filter(|i| i.is_dir).count();
    let kind_of = |i: &trove_preview::Info| {
        if i.is_dir { FileKind::Folder } else { FileKind::from_name(&ops::name_of(&i.path)) }.label().to_owned()
    };
    let one = (infos.len() == 1).then(|| &infos[0]);
    let modes: Vec<(PathBuf, u32)> = paths
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok().map(|m| (p.clone(), trove_fs::os::mode_uid_gid(&m).0)))
        .collect();
    let editable = !modes.is_empty()
        && modes.iter().all(|(p, _)| trove_ops::props::owner_of(p).is_some_and(trove_ops::props::may_change_mode));
    Facts {
        files: infos.len() - folders,
        folders,
        kind: shared(infos.iter().map(kind_of)),
        location: shared(paths.iter().map(|p| p.parent().map(Path::to_path_buf))).flatten(),
        link_target: one.and_then(|i| i.link_target.clone()),
        created: one.and_then(|i| i.created),
        modified: one.and_then(|i| i.modified),
        accessed: one.and_then(|i| i.accessed),
        owner: shared(infos.iter().map(|i| i.owner.clone())),
        group: shared(infos.iter().map(|i| i.group.clone())),
        modes,
        editable,
        marks: if marks::TAGS { paths.iter().map(|p| (p.clone(), marks::read(p))).collect() } else { Vec::new() },
    }
}

/// A permission checkbox's state over every item: on, off, or mixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bit {
    On,
    Off,
    Mixed,
}

pub fn bit(modes: &[(PathBuf, u32)], mask: u32) -> Bit {
    let on = modes.iter().filter(|(_, m)| m & mask != 0).count();
    match on {
        0 => Bit::Off,
        n if n == modes.len() => Bit::On,
        _ => Bit::Mixed,
    }
}

pub struct PropertiesSheet {
    paths: Vec<PathBuf>,
    origin: Origin,
    facts: Option<Facts>,
    usage: Option<Usage>,
    stop: Arc<AtomicBool>,
    /// The tags field as typed.
    tags: String,
    /// A permission or tag change on its way: the facts are read again once it ends.
    pending: Option<JobId>,
    _jobs: Subscription,
}

/// Opens the sheet for `paths` over the window `parent`.
pub fn open(cx: &mut App, parent: nd::core::WindowId, paths: Vec<PathBuf>) -> WindowHandle<PropertiesSheet> {
    let title = match paths.as_slice() {
        [one] => tr!("Properties of {name}", name = ops::name_of(one)),
        many => tr_n!(many.len(), "Properties of {count} item", "Properties of {count} items"),
    };
    let options = WindowOptions::main("main.properties")
        .title(title)
        .kind(WindowKind::Sheet { parent })
        .size(size(px(480.), px(580.)));
    let origin = Origin { window: parent, tab: None };
    cx.open_window(options, move |_, cx| cx.new(|cx| PropertiesSheet::new(paths, origin, cx)))
}

/// The sheet over a demo window, for the appearance audit: a folder and a file in Documents.
pub fn open_demo(cx: &mut App) -> nd::core::WindowId {
    let parent = crate::open_demo(cx);
    let root = crate::demo::root();
    let sheet = open(cx, parent.id(), vec![root.join("Documents/Quarterly report.docx")]);
    ops::run_deferred(cx);
    sheet.id()
}

impl PropertiesSheet {
    fn new(paths: Vec<PathBuf>, origin: Origin, cx: &mut Context<Self>) -> Self {
        let jobs = ops::jobs(cx);
        let watch = cx.observe(&jobs, |this: &mut Self, jobs, cx| {
            let Some(job) = this.pending else { return };
            let ended = jobs.read(cx).seen().iter().rev().any(|e| match e {
                OpEvent::Finished { job: j, .. } | OpEvent::Failed { job: j, .. } | OpEvent::Cancelled { job: j } => {
                    *j == job
                }
                _ => false,
            });
            if ended {
                this.pending = None;
                this.read(cx);
            }
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (walk, flag) = (paths.clone(), stop.clone());
        ops::background(
            cx.weak_entity(),
            move || trove_ops::props::usage(&walk, &flag),
            |this: &mut Self, usage, cx| {
                this.usage = Some(usage);
                cx.notify();
            },
        );
        let tags = String::new();
        let mut sheet = Self { paths, origin, facts: None, usage: None, stop, tags, pending: None, _jobs: watch };
        sheet.read(cx);
        sheet
    }

    fn read(&mut self, cx: &mut Context<Self>) {
        let paths = self.paths.clone();
        ops::background(
            cx.weak_entity(),
            move || read_facts(&paths),
            |this: &mut Self, facts, cx| {
                this.tags = shared(facts.marks.iter().map(|(_, m)| m.tags.join(", "))).unwrap_or_default();
                this.facts = Some(facts);
                cx.notify();
            },
        );
    }

    pub fn facts(&self) -> Option<&Facts> {
        self.facts.as_ref()
    }

    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// Sets or clears `mask` on every item, as one job.
    pub fn set_bit(&mut self, mask: u32, on: bool, cx: &mut Context<Self>) {
        let Some(facts) = self.facts.as_mut().filter(|f| f.editable) else { return };
        let modes: Vec<(PathBuf, u32)> =
            facts.modes.iter().map(|(p, m)| (p.clone(), if on { m | mask } else { m & !mask })).collect();
        if modes == facts.modes {
            return;
        }
        facts.modes = modes.clone();
        self.pending = Some(ops::submit(cx, self.origin.clone(), Op::SetPermissions { modes }));
        cx.notify();
    }

    /// The tags field's text, and whether the items carry different ones.
    pub fn tags(&self) -> (&str, bool) {
        let mixed = self.facts.as_ref().is_some_and(|f| shared(f.marks.iter().map(|(_, m)| m.tags.clone())).is_none());
        (&self.tags, mixed)
    }

    /// The rating every item shares, 0 to 10.
    pub fn rating(&self) -> u8 {
        self.facts.as_ref().and_then(|f| shared(f.marks.iter().map(|(_, m)| m.rating))).unwrap_or(0)
    }

    pub fn type_tags(&mut self, text: String, cx: &mut Context<Self>) {
        self.tags = text;
        cx.notify();
    }

    /// Replaces every item's tags with the field's. An empty field over mixed tags was never
    /// typed in, so it changes nothing.
    pub fn apply_tags(&mut self, cx: &mut Context<Self>) {
        let (text, mixed) = self.tags();
        if mixed && text.is_empty() {
            return;
        }
        let tags = marks::parse_tags(text);
        self.mark(Edit { tags: Some(tags), rating: None }, cx);
    }

    /// Gives every item `stars` of five, or takes the rating away when they all have it.
    pub fn rate(&mut self, stars: u8, cx: &mut Context<Self>) {
        let rating = if self.rating() == stars * 2 { 0 } else { stars * 2 };
        self.mark(Edit { tags: None, rating: Some(rating) }, cx);
    }

    fn mark(&mut self, edit: Edit, cx: &mut Context<Self>) {
        let Some(facts) = self.facts.as_mut() else { return };
        let mut marks = facts.marks.clone();
        marks.iter_mut().for_each(|(_, m)| edit.apply(m));
        if marks == facts.marks {
            return;
        }
        facts.marks = marks;
        let marks = self.paths.iter().map(|p| (p.clone(), edit.clone())).collect();
        self.pending = Some(ops::submit(cx, self.origin.clone(), Op::SetMarks { marks }));
        cx.notify();
    }

    fn title(&self) -> String {
        match self.paths.as_slice() {
            [one] => ops::name_of(one),
            many => format::items(many.len()),
        }
    }

    /// The label and value rows above the permissions, the labels in English: they are the ids.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let Some(f) = &self.facts else { return Vec::new() };
        let today = Today::now();
        let mut rows = Vec::new();
        let kind = match (&f.kind, self.paths.len()) {
            (Some(kind), 1) => kind.clone(),
            _ => match (f.files, f.folders) {
                (0, d) => folders(d),
                (n, 0) => files(n),
                (n, d) => tr!("{files}, {folders}", files = files(n), folders = folders(d)),
            },
        };
        rows.push((tr_mark!("Kind"), kind));
        let size = match self.usage {
            None => tr!("Calculating\u{2026}").to_owned(),
            Some(u) if f.folders > 0 => format!("{}, {}", format::size_long(u.bytes), format::items(u.items as usize)),
            Some(u) => format::size_long(u.bytes),
        };
        rows.push((tr_mark!("Size"), size));
        if let Some(dir) = &f.location {
            rows.push((tr_mark!("Where"), home_relative(dir)));
        }
        if let Some(target) = &f.link_target {
            rows.push((tr_mark!("Points to"), target.display().to_string()));
        }
        for (label, t) in
            [(tr_mark!("Created"), f.created), (tr_mark!("Modified"), f.modified), (tr_mark!("Accessed"), f.accessed)]
        {
            if let Some(t) = t {
                rows.push((label, today.long(t)));
            }
        }
        if let Some(owner) = &f.owner {
            rows.push((tr_mark!("Owner"), owner.clone()));
        }
        if let Some(group) = &f.group {
            rows.push((tr_mark!("Group"), group.clone()));
        }
        rows
    }
}

fn files(n: usize) -> String {
    tr_n!(n, "{count} file", "{count} files")
}

fn folders(n: usize) -> String {
    tr_n!(n, "{count} folder", "{count} folders")
}

impl Drop for PropertiesSheet {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Render for PropertiesSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let row = |label: &'static str, value: Div| {
            h_flex()
                .w_full()
                .gap(theme.spacing.md)
                .items_start()
                .child(text(label).text_color(theme.text.secondary).flex_none().w(px(108.)).text_right())
                .child(value.flex_1().min_w_0())
        };
        let facts = v_flex().id("properties-facts").gap(theme.spacing.sm).children(self.rows().into_iter().map(
            |(label, value)| {
                row(trove_i18n::text(label), div().child(text(value).tabular_nums().line_clamp(2))).id(label)
            },
        ));
        let modes = self.facts.as_ref().map(|f| f.modes.clone()).unwrap_or_default();
        let editable = self.facts.as_ref().is_some_and(|f| f.editable);
        let mut perms = v_flex().id("properties-permissions").gap(theme.spacing.sm);
        for (who, who_id, shift) in WHO {
            let mut boxes = h_flex().gap(theme.spacing.lg);
            for (what, what_id, bit_value) in WHAT {
                let mask = bit_value << shift;
                let state = bit(&modes, mask);
                let me = cx.weak_entity();
                boxes = boxes.child(
                    checkbox(format!("perm-{who_id}-{what_id}"), trove_i18n::text(what))
                        .checked(state == Bit::On)
                        .mixed(state == Bit::Mixed)
                        .disabled(!editable)
                        .on_toggle(move |e: &Toggled, _, cx| {
                            let _ = me.update(cx, |this, cx| this.set_bit(mask, e.checked, cx));
                        }),
                );
            }
            perms = perms.child(row(trove_i18n::text(who), boxes).items_center());
        }
        let mut marking = v_flex().id("properties-marks").gap(theme.spacing.sm);
        if marks::TAGS && self.facts.is_some() {
            let (tags, mixed) = self.tags();
            let (typed, ended) = (cx.weak_entity(), cx.weak_entity());
            let field = text_field("properties-tags")
                .label(tr!("Tags"))
                .placeholder(if mixed { tr!("Mixed") } else { tr!("Separated by commas") })
                .text(tags.to_owned())
                .w_full()
                .on_change(move |e: &TextChanged, _, cx| {
                    let _ = typed.update(cx, |this, cx| this.type_tags(e.text.to_string(), cx));
                })
                .on_end_editing(move |_: &TextEditingEnded, _, cx| {
                    let _ = ended.update(cx, |this, cx| this.apply_tags(cx));
                });
            marking = marking.child(row(tr!("Tags"), div().child(field)).items_center());
        }
        if marks::RATINGS && self.facts.is_some() {
            let rating = self.rating();
            let stars = h_flex().gap(theme.spacing.xs).children((1..=5u8).map(|n| {
                let me = cx.weak_entity();
                let on = rating.div_ceil(2) >= n;
                let star = if on { "starred-symbolic" } else { "non-starred-symbolic" };
                icon_button(format!("properties-star-{n}"), Icon::symbolic(star, Icon::Star))
                    .text_color(if on { theme.accent } else { theme.text.secondary })
                    .tooltip(tr!("{n} of 5 stars", n = n))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let _ = me.update(cx, |this, cx| this.rate(n, cx));
                    })
            }));
            marking = marking.child(row(tr!("Rating"), div().child(stars)).items_center());
        }
        let note = (self.facts.is_some() && !editable).then(|| {
            text(tr!("Only the owner can change permissions."))
                .id("properties-note")
                .text_size(theme.type_scale.footnote)
                .text_color(theme.text.secondary)
        });
        let body = sheet_layout(self.title())
            .child(
                v_flex()
                    .gap(theme.spacing.md)
                    .child(facts)
                    .child(marking)
                    .child(separator())
                    .child(text(tr!("Permissions")).font_weight(FontWeight::SEMIBOLD))
                    .child(perms)
                    .children(note),
            )
            .footer(button("properties-done", tr!("Done")).primary().on_click({
                let me = cx.weak_entity();
                move |_: &ClickEvent, window, cx| {
                    let _ = me.update(cx, |this, cx| this.apply_tags(cx));
                    cx.close_window(window.id());
                }
            }));
        div()
            .id("properties-sheet")
            .size_full()
            .on_action(|_: &nd::actions::Cancel, window, cx| cx.close_window(window.id()))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bit_is_mixed_when_the_items_disagree() {
        let m = |modes: &[u32]| modes.iter().map(|m| (PathBuf::from("x"), *m)).collect::<Vec<_>>();
        assert_eq!(bit(&m(&[0o755, 0o700]), 0o100), Bit::On);
        assert_eq!(bit(&m(&[0o755, 0o700]), 0o004), Bit::Mixed);
        assert_eq!(bit(&m(&[0o600]), 0o001), Bit::Off);
        assert_eq!(shared([1, 1, 1].into_iter()), Some(1));
        assert_eq!(shared([1, 2].into_iter()), None);
    }
}
