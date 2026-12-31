//! The small marks at the end of a row and on the corner of a tile: what Git and Dropbox say
//! about the item.

use std::path::PathBuf;

use nd::prelude::*;
use trove_fs::Entry;
use trove_ops::git;

use crate::dropbox;
use crate::tab::Tab;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Emblems {
    git: Option<git::Status>,
    dropbox: Option<dropbox::Status>,
}

/// What is known of `e` at `path`. Dropbox is asked about it when nothing is.
pub fn of(tab: &Tab, path: Option<PathBuf>, e: &Entry, cx: &mut Context<Tab>) -> Emblems {
    let path = path.filter(|p| !trove_ops::browse::is_inside(p));
    let git = path.as_deref().and_then(|p| tab.extras.git.status(p));
    let mtime = e.meta.as_ref().and_then(|m| m.modified);
    Emblems { git, dropbox: dropbox::status(path, mtime, cx) }
}

impl Emblems {
    /// `None` with nothing to show. `name` is the item's, for the marks' ids.
    pub fn line(self, name: &str, theme: &Theme) -> Option<Div> {
        let mark = |(mark, glyph, tint): (&str, Icon, Hsla)| {
            div().flex_none().child(div().id(format!("{mark}-{name}")).child(icon(glyph, 12.).text_color(tint)))
        };
        let git = self.git.map(|s| mark(git_look(s, theme)));
        let dropbox = self.dropbox.map(|s| mark(dropbox_look(s, theme)));
        (git.is_some() || dropbox.is_some())
            .then(|| h_flex().flex_none().gap(theme.spacing.xs).children(git).children(dropbox))
    }
}

fn git_look(status: git::Status, theme: &Theme) -> (&'static str, Icon, Hsla) {
    match status {
        git::Status::Conflicted => ("git-conflicted", Icon::TriangleAlert, theme.text.danger),
        git::Status::Modified => ("git-modified", Icon::SquarePen, theme.text.warning),
        git::Status::Staged => ("git-staged", Icon::Check, theme.text.success),
        git::Status::Untracked => ("git-untracked", Icon::Plus, theme.text.accent),
        git::Status::Ignored => ("git-ignored", Icon::Minus, theme.text.tertiary),
    }
}

fn dropbox_look(status: dropbox::Status, theme: &Theme) -> (&'static str, Icon, Hsla) {
    match status {
        dropbox::Status::Synced => ("dropbox-synced", Icon::CircleCheck, theme.text.success),
        dropbox::Status::Syncing => ("dropbox-syncing", Icon::RotateCw, theme.text.accent),
        dropbox::Status::Failed => ("dropbox-failed", Icon::CircleX, theme.text.danger),
    }
}
