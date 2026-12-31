//! Tags and ratings in the listing. Only the rows being drawn are asked about, in batches read
//! off the main thread with one batch out at a time, and a folder left behind takes its
//! unanswered rows with it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use nd::prelude::*;
use trove_fs::EntryId;
use trove_ops::marks::{Marks, TAGS};

use crate::ops;
use crate::tab::Tab;

/// The most tags a row writes out before it counts the rest.
const SHOWN: usize = 3;

#[derive(Default)]
pub struct Shown {
    known: HashMap<PathBuf, Marks>,
    asked: HashSet<PathBuf>,
    wanted: Vec<PathBuf>,
    reading: bool,
}

impl Shown {
    /// Forgets everything read and asked for. A batch already out still lands.
    pub fn clear(&mut self) {
        self.known.clear();
        self.asked.clear();
        self.wanted.clear();
    }

    /// The paths that have marks on screen.
    pub fn shown(&self) -> Vec<PathBuf> {
        self.asked.iter().cloned().collect()
    }
}

/// The marks of a row being drawn, asking for them once when they are not read yet.
pub fn lookup(tab: &mut Tab, id: &EntryId, cx: &mut Context<Tab>) -> Option<Marks> {
    if !TAGS {
        return None;
    }
    let path = tab.path_of(id).filter(|p| !trove_ops::browse::is_inside(p))?;
    let shown = &mut tab.extras.marks;
    if let Some(marks) = shown.known.get(&path) {
        return (!marks.is_empty()).then(|| marks.clone());
    }
    if shown.asked.insert(path.clone()) {
        shown.wanted.push(path);
        if shown.wanted.len() == 1 && !shown.reading {
            let me = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = me.update(cx, read_wanted);
            });
        }
    }
    None
}

fn read_wanted(tab: &mut Tab, cx: &mut Context<Tab>) {
    let generation = tab.generation();
    let shown = &mut tab.extras.marks;
    if shown.reading || shown.wanted.is_empty() {
        return;
    }
    shown.reading = true;
    let wanted = std::mem::take(&mut shown.wanted);
    ops::background(
        cx.weak_entity(),
        move || wanted.into_iter().map(|p| (trove_ops::marks::read(&p), p)).collect::<Vec<_>>(),
        move |tab: &mut Tab, found, cx| {
            tab.extras.marks.reading = false;
            if generation == tab.generation() {
                let mut marked = Vec::new();
                for (marks, path) in found {
                    if !marks.is_empty() {
                        marked.extend(tab.id_of_path(&path));
                    }
                    tab.extras.marks.known.insert(path, marks);
                }
                if !marked.is_empty() {
                    tab.bump_ids(&marked, cx);
                }
            }
            read_wanted(tab, cx);
        },
    );
}

/// The test id of the marks beside the row named `name`.
pub fn test_id(name: &str) -> SharedString {
    format!("marks-{name}").into()
}

/// Stars, a half one rounding up.
pub fn stars(rating: u8) -> String {
    "\u{2605}".repeat(usize::from(rating.div_ceil(2)))
}

/// What a row or tile writes beside its name: its stars, then its tags.
pub fn line(marks: &Marks, theme: &Theme) -> Div {
    let quiet = |s: String| text(s).text_size(theme.type_scale.footnote).text_color(theme.text.secondary).truncate();
    let chip = |s: String| div().px(theme.spacing.xs).rounded(theme.radius.sm).bg(theme.surface.raised).child(quiet(s));
    let more = marks.tags.len().saturating_sub(SHOWN);
    h_flex()
        .gap(theme.spacing.xs)
        .min_w_0()
        .children((marks.rating > 0).then(|| quiet(stars(marks.rating))))
        .children(marks.tags.iter().take(SHOWN).cloned().map(chip))
        .children((more > 0).then(|| quiet(format!("+{more}"))))
}
