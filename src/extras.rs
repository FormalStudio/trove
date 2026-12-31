//! What a tab carries for the search results, the columns view and its thumbnails, kept apart
//! from the listing itself.

use std::time::Duration;

use nd::prelude::*;

use crate::columns::Columns;
use crate::results::{Results, Scope};
use crate::tab::Tab;

pub struct TabExtras {
    pub(crate) pane: Option<Box<crate::root::panes::Pane>>,
    pub appearance: crate::sysicons::Appearance,
    pub results: Results,
    pub columns: Columns,
    pub marks: crate::marks::Shown,
    pub arrange: crate::arrange::Arrange,
    pub git: crate::git::Folders,
    /// The last thumbnail arrival this tab bumped its tiles for.
    pub thumbs_seen: u64,
    /// The same for Dropbox states.
    pub dropbox_seen: u64,
    _dropbox: Subscription,
    _thumbs: Subscription,
    _icons: Option<Subscription>,
}

impl TabExtras {
    pub fn new(cx: &mut Context<Tab>) -> Self {
        let thumbs = crate::thumbs::get(cx);
        let watch = cx.observe(&thumbs, |tab: &mut Tab, thumbs, cx| crate::thumbs::arrived(tab, &thumbs, cx));
        let dropbox = crate::dropbox::get(cx);
        let states = cx.observe(&dropbox, |tab: &mut Tab, dropbox, cx| crate::dropbox::arrived(tab, &dropbox, cx));
        let icons =
            crate::sysicons::get(cx).map(|icons| cx.observe(&icons, |tab: &mut Tab, _, cx| tab.redraw_rows(cx)));
        Self {
            pane: None,
            appearance: Default::default(),
            results: Results::new(cx),
            columns: Columns::new(cx),
            marks: Default::default(),
            arrange: Default::default(),
            git: Default::default(),
            thumbs_seen: 0,
            dropbox_seen: 0,
            _dropbox: states,
            _thumbs: watch,
            _icons: icons,
        }
    }
}

impl Tab {
    pub fn results(&self) -> &Results {
        &self.extras.results
    }

    pub fn set_search_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        crate::results::set_scope(self, scope, cx);
    }

    pub fn set_search_contents(&mut self, contents: bool, cx: &mut Context<Self>) {
        crate::results::set_contents(self, contents, cx);
    }

    /// Applies what the search and the columns' listings sent: the host's pump, for tests.
    pub fn drain_extras(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        self.extras.results.drain(timeout, cx);
        self.drain_columns(timeout, cx);
    }
}
