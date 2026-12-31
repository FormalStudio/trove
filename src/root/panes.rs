use super::*;
use crate::session::{SavedSplit, TabState};
use crate::tab::{GRID_ID, RENAME_FIELD, TABLE_ID, VIEW_ID};
use nd::actions::{FocusNext, FocusPrevious};
use trove_i18n::tr;

const PANE_MIN: f32 = 300.;
const ROW_MIN: f32 = 120.;

pub(super) struct Pair {
    other: Entity<Tab>,
    other_location: Location,
    second_active: bool,
    ratio: f32,
}

pub(crate) struct Pane {
    root: WeakEntity<Root>,
    second: bool,
}

impl Tab {
    pub(crate) fn pane_id(&self, id: &'static str) -> &'static str {
        if self.extras.pane.as_ref().is_none_or(|p| !p.second) {
            return id;
        }
        match id {
            TABLE_ID => "second-files-table",
            GRID_ID => "second-files-grid",
            VIEW_ID => "second-files",
            RENAME_FIELD => "second-rename",
            crate::arrange::FILTER_FIELD => "second-filter",
            crate::arrange::FILTER_BAR => "second-filter-bar",
            crate::arrange::FILTER_CLOSE => "second-filter-close",
            crate::columns::CURRENT => "second-files-columns",
            crate::results::TABLE => "second-results-table",
            crate::results::SCOPE_SWITCH => "second-search-scope-switch",
            crate::results::WHAT_SWITCH => "second-search-what-switch",
            "files-body" => "second-files-body",
            "column-box" => "second-column-box",
            "columns" => "second-columns",
            _ => id,
        }
    }

    pub(crate) fn engage(tab: &WeakEntity<Self>, window: &mut Window, cx: &mut App) {
        let Some(tab) = tab.upgrade() else { return };
        let Some(pane) = &tab.read(cx).extras.pane else { return };
        let _ = pane.root.clone().update(cx, |root, cx| {
            if root.other_pane() == Some(&tab) {
                root.switch_pane(window, cx);
            }
        });
    }
}

fn saved(tab: &Entity<Tab>, cx: &App) -> TabState {
    let t = tab.read(cx);
    TabState::new(t.location(), t.view(), t.sort()).sorted_by(t.column_sort())
}

impl Root {
    pub(crate) fn all_panes(&self) -> impl Iterator<Item = &Entity<Tab>> {
        self.tabs.iter().map(|(_, t)| t).chain(self.splits.values().map(|pair| &pair.other))
    }

    fn pair(&self) -> Option<&Pair> {
        self.splits.get(&self.tabs[self.active].0)
    }

    pub fn other_pane(&self) -> Option<&Entity<Tab>> {
        self.pair().map(|pair| &pair.other)
    }

    pub(super) fn saved_tab(&self, id: u64, tab: &Entity<Tab>, cx: &App) -> TabState {
        let mut state = saved(tab, cx);
        state.split = self.splits.get(&id).map(|pair| {
            Box::new(SavedSplit { other: saved(&pair.other, cx), second_active: pair.second_active, ratio: pair.ratio })
        });
        state
    }

    pub(super) fn restore_tab(&mut self, id: u64, state: &TabState, cx: &mut Context<Self>) -> Entity<Tab> {
        let tab = self.make_tab(state.location(), state.view(), cx);
        tab.update(cx, |t, cx| t.restore_sort(state, cx));
        if let Some(pair) = &state.split {
            self.add_pane(id, &tab, pair, cx);
        }
        tab
    }

    fn add_pane(&mut self, id: u64, tab: &Entity<Tab>, pair: &SavedSplit, cx: &mut Context<Self>) {
        let other = self.make_tab(pair.other.location(), pair.other.view(), cx);
        other.update(cx, |t, cx| t.restore_sort(&pair.other, cx));
        let second_active = pair.second_active;
        for (t, second) in [(tab, second_active), (&other, !second_active)] {
            t.update(cx, |t, cx| {
                t.extras.pane = Some(Box::new(Pane { root: self.me(), second }));
                cx.notify();
            });
        }
        let other_location = other.read(cx).location().clone();
        self.splits.insert(id, Pair { other, other_location, second_active, ratio: pair.ratio.clamp(0., 1.) });
    }

    pub(super) fn refresh_other_folder(&mut self, cx: &mut Context<Self>) {
        let Some((id, _)) = self.tabs.get(self.active) else { return };
        let Some(pair) = self.splits.get_mut(id) else { return };
        let location = pair.other.read(cx).location();
        if location != &pair.other_location {
            pair.other_location = location.clone();
            cx.notify();
        }
    }

    pub(crate) fn toggle_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (id, tab) = self.tabs[self.active].clone();
        if self.splits.remove(&id).is_some() {
            tab.update(cx, |t, cx| {
                t.extras.pane = None;
                cx.notify();
            });
        } else {
            let pair = SavedSplit { other: saved(&tab, cx), second_active: false, ratio: 0.5 };
            self.add_pane(id, &tab, &pair, cx);
        }
        self.sync_pane_menu(cx);
        self.focus_files(window, cx);
        self.save_session(cx);
        cx.notify();
    }

    fn switch_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (id, tab) = &mut self.tabs[self.active];
        let Some(pair) = self.splits.get_mut(id) else { return };
        std::mem::swap(tab, &mut pair.other);
        pair.second_active = !pair.second_active;
        self.activate(self.active, window, cx);
        self.refresh_titles(cx);
    }

    pub(crate) fn terminal_open(&self) -> bool {
        self.terminal.is_some()
    }

    pub(super) fn sync_pane_menu(&self, cx: &mut App) {
        crate::app_menu::set_menu_bar(cx, self.pair().is_some(), self.terminal_open());
    }

    pub(super) fn pane_actions(&self, root: Scaffold, cx: &mut Context<Self>) -> Scaffold {
        let root = root
            .on_action(cx.listener(|this, _: &ToggleSplit, window, cx| this.toggle_split(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| this.toggle_terminal(window, cx)));
        if self.pair().is_none() {
            return root;
        }
        root.on_action(cx.listener(|this, _: &SwitchPane, window, cx| this.switch_pane(window, cx)))
            .on_action(cx.listener(|this, _: &FocusNext, window, cx| this.follow_focus(window, cx)))
            .on_action(cx.listener(|this, _: &FocusPrevious, window, cx| this.follow_focus(window, cx)))
    }

    /// Lets Tab move the keys, then makes the pane they landed in the active one: every command
    /// acts on the active pane's selection. The window's tree is out of reach until the handler
    /// returns, hence the deferral.
    fn follow_focus(&self, window: &Window, cx: &mut Context<Self>) {
        cx.propagate();
        let (window, root) = (window.id(), self.me());
        cx.defer(move |cx| {
            let Some(root) = root.upgrade() else { return };
            let Some(files) = root.read(cx).other_pane().map(|t| t.read(cx).pane_id(VIEW_ID)) else { return };
            let Some((focused, tree)) = cx.focused(window).zip(cx.semantic_window(window)) else { return };
            let pane = tree.root.iter().find(|n| n.test_id.as_deref() == Some(files));
            if pane.is_some_and(|n| n.find(focused).is_some()) {
                cx.dispatch_action(window, &SwitchPane);
            }
        });
    }

    pub(super) fn pane_width(&self, room: f32) -> f32 {
        let Some(pair) = self.pair() else { return room };
        if room < 2. * PANE_MIN {
            return room;
        }
        let first = (pair.ratio * room).clamp(PANE_MIN, room - PANE_MIN);
        if pair.second_active { room - first } else { first }
    }

    pub(super) fn files(&self, cx: &mut Context<Self>) -> AnyElement {
        let active = self.active_tab();
        let Some(pair) = self.pair() else { return active.clone().into_any_element() };
        let room = self.files_w(cx);
        let stacked = room < 2. * PANE_MIN;
        let (axis, min, ratio) = if stacked {
            (nd::chrome::panes::Axis::Vertical, ROW_MIN, pair.ratio)
        } else {
            let least = PANE_MIN / room;
            (nd::chrome::panes::Axis::Horizontal, PANE_MIN, pair.ratio.clamp(least, 1. - least))
        };
        let (first, second) = if pair.second_active { (&pair.other, active) } else { (active, &pair.other) };
        let pane = |tab: &Entity<Tab>, id, heading| {
            let tab_id = tab.entity_id();
            let selected = active == tab;
            let name = tab.read(cx).title();
            let focus = self.me();
            let theme = crate::theme::on_view(cx);
            let title = button(heading, name)
                .icon(if selected { Icon::Check } else { Icon::Folder })
                .borderless()
                .w_full()
                .min_w_0()
                .checked(selected)
                .on_click(move |_: &ClickEvent, window, cx| {
                    let _ = focus.update(cx, |this, cx| {
                        if this.active_tab().entity_id() == tab_id {
                            this.focus_files(window, cx);
                        } else {
                            this.switch_pane(window, cx);
                        }
                    });
                });
            let me = tab.downgrade();
            let content = v_flex()
                .id(id)
                .size_full()
                .overflow_hidden()
                .on_tap(move |_: &TapEvent, window, cx| Tab::engage(&me, window, cx))
                .child(div().px(theme.spacing.sm).py(theme.spacing.xs).child(title))
                .child(div().flex_1().min_h_0().child(tab.clone()));
            split_pane().min_size(px(min)).child(content)
        };
        let id = self.tabs[self.active].0;
        split("folder-panes", axis)
            .size_full()
            .label(tr!("Folders"))
            .ratio(ratio)
            .first_pane(pane(first, "first-pane", "first-folder"))
            .second_pane(pane(second, "second-pane", "second-folder"))
            .on_resize(cx.listener(move |this, e: &SplitResized, _, cx| {
                if let Some(pair) = this.splits.get_mut(&id) {
                    pair.ratio = e.ratio;
                    this.save_session(cx);
                    cx.notify();
                }
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    use nd::test::{Size, TestApp, by_test_id};

    #[test]
    fn restore_keeps_folder_order_view_and_divider_after_switching() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let home = crate::demo_root_in(dir.path());
        let mut cx = TestApp::new();
        crate::init(&mut cx);
        let window = cx.open_window(Size { width: 1200., height: 720. }, |window, cx| {
            cx.new(|cx| Root::new(Start::Path(home.clone()), window, cx))
        });
        cx.run_until_idle();
        let id = window.id();
        cx.dispatch_action(id, &ToggleSplit);
        cx.run_until_idle();
        let split = by_test_id(&mut cx, id, "folder-panes").ok_or("missing split")?.id;
        cx.emit(split, SplitResized { ratio: 0.4 });
        cx.run_until_idle();
        cx.dispatch_action(id, &SwitchPane);
        cx.run_until_idle();
        cx.dispatch_action(id, &GoTo(home.join("Documents")));
        cx.dispatch_action(id, &GridView);
        cx.run_until_idle();
        let r = window.root().read(&cx);
        let state = r.saved_tab(r.tab_ids()[0], r.active_tab(), &cx);
        let json = serde_json::to_string(&Session { tabs: vec![state], ..Session::default() })?;
        let start = Start::Restore(serde_json::from_str(&json)?);
        let restored =
            cx.open_window(Size { width: 600., height: 720. }, |window, cx| cx.new(|cx| Root::new(start, window, cx)));
        cx.run_until_idle();
        let r = restored.root().read(&cx);
        let pair = r.pair().ok_or("missing restored pane")?;
        assert!(pair.second_active);
        assert_eq!(pair.ratio, 0.4);
        assert_eq!(r.pane_width(360.), 360.);
        assert_eq!(r.pane_width(1000.), 600.);
        assert_eq!(pair.other.read(&cx).location(), &Location::Dir(home.clone()));
        let t = r.active_tab().read(&cx);
        assert_eq!(t.location(), &Location::Dir(home.join("Documents")));
        assert_eq!(t.view(), View::Grid);
        Ok(())
    }

    #[test]
    fn restore_keeps_a_sort_by_a_column_in_both_panes() -> Result<(), Box<dyn std::error::Error>> {
        use crate::arrange::Col;
        let dir = tempfile::tempdir()?;
        let home = crate::demo_root_in(dir.path());
        let mut cx = TestApp::new();
        crate::init(&mut cx);
        let size = Size { width: 1200., height: 720. };
        let window = cx.open_window(size, |window, cx| cx.new(|cx| Root::new(Start::Path(home), window, cx)));
        cx.run_until_idle();
        let tab = window.root().read(&cx).active_tab().clone();
        tab.update(&mut cx, |t, cx| {
            t.toggle_column(Col::Permissions, cx);
            t.sort_column(Col::Permissions, false, cx);
            t.remember(cx);
        });
        cx.dispatch_action(window.id(), &ToggleSplit);
        cx.run_until_idle();
        let r = window.root().read(&cx);
        let state = r.saved_tab(r.tab_ids()[0], r.active_tab(), &cx);
        let json = serde_json::to_string(&Session { tabs: vec![state], ..Session::default() })?;
        let start = Start::Restore(serde_json::from_str(&json)?);
        let restored = cx.open_window(size, |window, cx| cx.new(|cx| Root::new(start, window, cx)));
        cx.run_until_idle();
        let r = restored.root().read(&cx);
        for tab in [r.active_tab(), r.other_pane().ok_or("missing restored pane")?] {
            assert_eq!(tab.read(&cx).column_sort(), Some((Col::Permissions, false)));
        }
        Ok(())
    }
}
