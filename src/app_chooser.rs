//! "Other Application\u{2026}": every installed app in a sheet, narrowed by what is typed.

use std::path::PathBuf;
use trove_i18n::tr;

use nd::components::{MenuImage, TextEvent};
use nd::prelude::*;
use trove_ops::AppInfo;

use crate::ops;

const ROW_H: f32 = 36.;
const ICON: f32 = 24.;

struct Choice {
    app: AppInfo,
    icon: Option<ImageSource>,
}

pub struct AppChooser {
    /// The window the sheet hangs over, which says when an app would not start.
    parent: nd::core::WindowId,
    paths: Vec<PathBuf>,
    search: Entity<TextFieldState>,
    /// `None` while the apps are read.
    apps: Option<Vec<Choice>>,
    /// The rows listed, as indices into `apps`.
    shown: Vec<usize>,
    list: ListState<usize>,
    selected: usize,
}

/// Opens the sheet for `paths` over the window `parent`.
pub fn open(cx: &mut App, parent: nd::core::WindowId, paths: Vec<PathBuf>) -> WindowHandle<AppChooser> {
    let options = WindowOptions::main("main.apps")
        .title(tr!("Open with"))
        .kind(WindowKind::Sheet { parent })
        .size(size(px(440.), px(520.)));
    cx.open_window(options, move |_, cx| cx.new(|cx| AppChooser::new(parent, paths, cx)))
}

/// The sheet over a demo window, for the appearance audit.
pub fn open_demo(cx: &mut App) -> nd::core::WindowId {
    let parent = crate::open_demo(cx);
    let file = crate::demo::root().join("Documents/chapter1.md");
    let sheet = open(cx, parent.id(), vec![file]);
    ops::run_deferred(cx);
    sheet.id()
}

/// The demo lists the same apps on every machine, and starting one does nothing.
fn demo_apps() -> Vec<AppInfo> {
    ["Document Viewer", "Image Viewer", "Text Editor"]
        .into_iter()
        .map(|name| AppInfo {
            id: format!("{}.desktop", name.replace(' ', "")),
            name: name.to_owned(),
            icon: None,
            exec: "true %F".into(),
            terminal: false,
            desktop_file: None,
        })
        .collect()
}

fn read_apps(demo: bool) -> Vec<Choice> {
    let apps = if demo { demo_apps() } else { trove_ops::all_apps() };
    apps.into_iter()
        .map(|app| {
            let icon = app.icon.clone().and_then(|i| MenuImage::App(i.into()).source(2.));
            Choice { app, icon }
        })
        .collect()
}

impl AppChooser {
    fn new(parent: nd::core::WindowId, paths: Vec<PathBuf>, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|_| TextFieldState::default().placeholder(tr!("Search apps")));
        cx.observe(&search, |this: &mut Self, search, cx| {
            if search.read(cx).last_event() == Some(TextEvent::Edited) {
                this.filter(cx);
            }
        })
        .detach();
        let demo = crate::env::get().demo;
        ops::background(
            cx.weak_entity(),
            move || read_apps(demo),
            |this: &mut Self, apps, cx| {
                this.apps = Some(apps);
                this.filter(cx);
            },
        );
        let list = ListState::new(cx).estimated_row_height(px(ROW_H));
        Self { parent, paths, search, apps: None, shown: Vec::new(), list, selected: 0 }
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        let wanted = self.search.read(cx).text().to_lowercase();
        let apps = self.apps.as_deref().unwrap_or_default();
        self.shown = (0..apps.len()).filter(|&i| apps[i].app.name.to_lowercase().contains(&wanted)).collect();
        self.selected = 0;
        self.list.set_items(self.shown.iter().copied(), cx);
        cx.notify();
    }

    /// The names listed.
    pub fn names(&self) -> Vec<String> {
        let apps = self.apps.as_deref().unwrap_or_default();
        self.shown.iter().map(|&i| apps[i].app.name.clone()).collect()
    }

    fn selected_app(&self) -> Option<usize> {
        self.shown.get(self.selected).copied()
    }

    /// Opens the files with the app at `at` and closes the sheet.
    fn choose(&mut self, at: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(choice) = at.and_then(|at| self.apps.as_ref()?.get(at)) else { return };
        crate::fileops::launch(cx, self.parent, choice.app.clone(), self.paths.clone());
        cx.close_window(window.id());
    }

    fn row(&mut self, at: usize, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some(choice) = self.apps.as_ref().and_then(|a| a.get(at)) else { return div().into_any_element() };
        let picture = match &choice.icon {
            Some(source) => image(source.clone()).contain().size(px(ICON)).alt("").into_any_element(),
            None => icon(crate::icons::for_kind(trove_fs::FileKind::Executable), ICON)
                .text_color(theme.text.secondary)
                .into_any_element(),
        };
        h_flex()
            .id(format!("app-{}", choice.app.name))
            .h(px(ROW_H))
            .px(theme.spacing.sm)
            .gap(theme.spacing.sm)
            .child(picture)
            .child(div().flex_1().min_w_0().child(text(choice.app.name.clone()).truncate()))
            .into_any_element()
    }
}

impl Render for AppChooser {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (select, activate, submit, pressed) =
            (cx.weak_entity(), cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        let field = search_field("apps-search", &self.search).label(tr!("Search apps")).w_full().on_submit(
            move |_: &TextSubmitted, window, cx| {
                let _ = submit.update(cx, |this, cx| this.choose(this.selected_app(), window, cx));
            },
        );
        let body = if self.apps.is_some() && self.shown.is_empty() {
            status_page(tr!("No apps found")).id("apps-none").compact().into_any_element()
        } else {
            list("apps-list", &self.list, cx.processor(Self::row))
                .inset()
                .selected_opt(self.selected_app())
                .on_select(move |e: &SelectEvent<usize>, _, cx| {
                    let _ = select.update(cx, |this, cx| {
                        this.selected = this.shown.iter().position(|&i| i == e.key).unwrap_or(0);
                        cx.notify();
                    });
                })
                .on_activate(move |e: &ActivateEvent<usize>, window, cx| {
                    let _ = activate.update(cx, |this, cx| this.choose(Some(e.key), window, cx));
                })
                .into_any_element()
        };
        let sheet = sheet_layout(tr!("Open with"))
            .child(v_flex().size_full().gap_2().child(field).child(div().flex_1().min_h_0().child(body)))
            .footer(
                button("apps-cancel", tr!("Cancel"))
                    .on_click(|_: &ClickEvent, window, cx| cx.close_window(window.id())),
            )
            .footer(button("apps-open", tr!("Open")).primary().disabled(self.selected_app().is_none()).on_click(
                move |_: &ClickEvent, window, cx| {
                    let _ = pressed.update(cx, |this, cx| this.choose(this.selected_app(), window, cx));
                },
            ));
        div()
            .id("apps-sheet")
            .size_full()
            .on_action(|_: &nd::actions::Cancel, window, cx| cx.close_window(window.id()))
            .child(sheet)
    }
}
