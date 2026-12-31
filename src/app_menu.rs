//! The app's menu: the header's menu button on Linux and Windows, the menu bar on macOS. New
//! window, Reopen closed tab, Show hidden files, Preferences (the settings form over
//! `TroveSettings`), Keyboard shortcuts (a sheet read off the key bindings) and About.

use nd::platform::{Feature, Target};
use nd::prelude::*;

use crate::actions::*;
use crate::arrange::{OpenFilter, UseAsDefault};
use crate::drives::ConnectToServer;
use crate::keys::{ColumnsView, QuickLook, ShowInFolder, ZoomIn, ZoomOut, ZoomReset};
use crate::location::Location;
use crate::root::{Root, Start};
use crate::settings::TroveSettings;

actions!(trove, [NewWindow, Preferences, KeyboardShortcuts, About, ReopenClosedTab, MainMenu]);

/// The keys GNOME Files and Finder give these commands.
pub fn bind(cx: &mut App) {
    let w = Some(WINDOW);
    if crate::theme::adwaita() {
        cx.bind_keys([KeyBinding::new("f10", MainMenu, w)]);
    }
    cx.bind_keys([
        KeyBinding::new("secondary-k", ConnectToServer, w),
        KeyBinding::new("secondary-n", NewWindow, w),
        KeyBinding::new("secondary-shift-t", ReopenClosedTab, w),
        KeyBinding::new("secondary-,", Preferences, w),
        KeyBinding::new("secondary-?", KeyboardShortcuts, w),
    ]);
}

fn pane_items(split: bool, terminal: bool) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::action("Split view", ToggleSplit).checked(split)];
    if split {
        items.extend([
            MenuItem::action("Switch pane", SwitchPane),
            MenuItem::action(COPY_OTHER, CopyToOtherPane),
            MenuItem::action(MOVE_OTHER, MoveToOtherPane),
        ]);
    }
    items.push(MenuItem::action("Terminal panel", ToggleTerminal).checked(terminal));
    items
}

/// The menu's items. `servers` is whether this machine can mount one, `can_send` whether
/// the selection can go to another device.
pub fn items(menu: ContextMenu, root: &Root, servers: bool, can_send: bool) -> ContextMenu {
    let mut menu = menu
        .item("New window", NewWindow)
        .item("New tab", NewTab)
        .entry(MenuItem::action("Reopen closed tab", ReopenClosedTab).enabled(root.can_reopen()));
    if servers {
        menu = menu.item("Connect to Server\u{2026}", ConnectToServer);
    }
    menu = menu.separator();
    if can_send {
        menu = menu.item("Send to Nearby Device\u{2026}", SendNearby).separator();
    }
    menu.items.extend(pane_items(root.other_pane().is_some(), root.terminal_open()));
    menu.entry(MenuItem::action("Show hidden files", ToggleHidden).checked(root.shows_hidden()))
        .item("Filter this folder", OpenFilter)
        .item("Use view as default", UseAsDefault)
        .item("Disk usage", DiskUsage)
        .separator()
        .item("Preferences", Preferences)
        .item("Keyboard shortcuts", KeyboardShortcuts)
        .item("About Trove", About)
}

/// The header's menu button, where the platform has no menu bar to hold the same items.
pub fn header_button(root: WeakEntity<Root>) -> Option<Button> {
    if nd::platform::has(Feature::MenuBar) {
        return None;
    }
    let button = menu_button("app-menu", Icon::Menu, move |menu, _, cx| {
        let Some(root) = root.upgrade() else { return menu };
        let r = root.read(cx);
        let can_send = r.active_tab().read(cx).sendable();
        items(menu, r, crate::drives::services(cx).gio.is_some(), can_send)
    });
    Some(button.tooltip("Main menu"))
}

#[derive(PartialEq)]
struct PaneMenu {
    split: bool,
    terminal: bool,
}

/// The macOS menu bar: the same commands under the menus the platform expects them in.
pub fn set_menu_bar(cx: &mut App, split: bool, terminal: bool) {
    let menu = PaneMenu { split, terminal };
    if !nd::platform::has(Feature::MenuBar) || cx.try_global::<PaneMenu>() == Some(&menu) {
        return;
    }
    cx.set_global(menu);
    nd::chrome::set_menus(
        cx,
        [
            Menu::app([
                MenuItem::action("About Trove", About),
                MenuItem::separator(),
                MenuItem::action("Preferences\u{2026}", Preferences),
            ]),
            Menu::new("File").items([
                MenuItem::action("New window", NewWindow),
                MenuItem::action("New tab", NewTab),
                MenuItem::action("Reopen closed tab", ReopenClosedTab),
                MenuItem::separator(),
                MenuItem::action("Send to Nearby Device\u{2026}", SendNearby),
            ]),
            Menu::new("View").items(pane_items(split, terminal)).items([
                MenuItem::action("Show hidden files", ToggleHidden),
                MenuItem::action("Filter this folder", OpenFilter),
                MenuItem::action("Use view as default", UseAsDefault),
                MenuItem::action("Disk usage", DiskUsage),
            ]),
            Menu::help([MenuItem::action("Keyboard shortcuts", KeyboardShortcuts)]),
        ],
    );
}

/// The window's handlers for the menu's commands.
pub fn on_root(root: Scaffold, cx: &mut Context<Root>) -> Scaffold {
    crate::drives::on_root(root, cx)
        .on_action(cx.listener(|_, _: &MainMenu, window, _| {
            let id = window.id();
            // The window's tree is out on loan until key dispatch returns.
            nd::system::spawn(async {}, move |_, cx| {
                if let Some((button, _)) = cx.node_with_id(id, "app-menu") {
                    cx.events().emitter(button).emit(ClickEvent);
                }
            });
        }))
        .on_action(cx.listener(|this, _: &NewWindow, _, cx| {
            let start = match this.active_tab().read(cx).location() {
                Location::Dir(dir) => dir.clone(),
                Location::Recent => crate::env::get().home.clone(),
            };
            crate::open_with_preview(cx, Start::Path(start), this.preview_choice());
        }))
        .on_action(cx.listener(|this, _: &ReopenClosedTab, window, cx| this.reopen_tab(window, cx)))
        .on_action(cx.listener(|_, _: &Preferences, _, cx| {
            open_preferences(cx);
        }))
        .on_action(cx.listener(|this, _: &KeyboardShortcuts, window, cx| {
            open_shortcuts(cx, window.id(), this.other_pane().is_some());
        }))
        .on_action(cx.listener(|_, _: &About, window, cx| {
            let about = nd::chrome::AboutPanel::new()
                .name("Trove")
                .version(env!("CARGO_PKG_VERSION"))
                .credits("A file manager for Linux.");
            window.show_about(cx, about);
        }))
}

/// Opens Preferences, or brings the open one forward.
pub fn open_preferences(cx: &mut App) -> Option<WindowHandle<PreferencesWindow>> {
    let handle = nd::chrome::open_settings(cx, |_, cx| cx.new(|_| PreferencesWindow))?;
    cx.set_window_title(handle.id(), "Preferences");
    Some(handle)
}

pub struct PreferencesWindow;

impl Render for PreferencesWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let content =
            v_flex().id("preferences").size_full().p(theme.spacing.lg).child(settings_form::<TroveSettings>());
        if crate::theme::adwaita() {
            scaffold().toolbar(toolbar().title("Preferences")).content(content).into_any_element()
        } else {
            content.into_any_element()
        }
    }
}

/// Opens the keyboard shortcuts as a sheet over `parent`.
pub fn open_shortcuts(cx: &mut App, parent: nd::core::WindowId, split: bool) -> WindowHandle<ShortcutsSheet> {
    let options =
        WindowOptions::main("main.shortcuts").kind(WindowKind::Sheet { parent }).size(size(px(520.), px(640.)));
    cx.open_window(options, move |_, cx| cx.new(|cx| ShortcutsSheet { groups: shortcuts(cx, split) }))
}

/// A command the sheet lists: what it says and the action whose keys it shows.
type Command = (&'static str, &'static dyn Action);

/// One group of the sheet: its title and its commands, each with what the bindings give it.
pub type Group = (&'static str, Vec<(&'static str, String)>);

pub struct ShortcutsSheet {
    groups: Vec<Group>,
}

impl ShortcutsSheet {
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }
}

/// The commands the sheet lists, as `docs/design.md`'s Keys table orders them. The keys come
/// from the bindings in force, so the sheet never disagrees with what a key does; a command
/// with no binding is left out.
pub fn shortcuts(cx: &App, split: bool) -> Vec<Group> {
    let rows: [(&'static str, Vec<Command>); 4] = [
        (
            "Navigation",
            vec![
                ("Open", &Open),
                ("Parent folder", &Parent),
                ("Home", &GoHome),
                ("Back", &Back),
                ("Forward", &Forward),
                ("Open the selected folder", &IntoFolder),
                ("Edit the path", &EditPath),
                ("Search", &FocusSearch),
                ("Connect to Server", &ConnectToServer),
                ("Filter this folder", &OpenFilter),
                ("Show in enclosing folder", &ShowInFolder),
                ("Reload", &Reload),
            ],
        ),
        (
            "Files",
            vec![
                ("Quick Look", &QuickLook),
                ("Properties", &Properties),
                ("Rename", &Rename),
                ("Copy", &Copy),
                ("Cut", &Cut),
                ("Paste", &Paste),
                ("Paste into folder", &PasteInto),
                (COPY_OTHER, &CopyToOtherPane),
                (MOVE_OTHER, &MoveToOtherPane),
                ("Undo", &Undo),
                ("Redo", &Redo),
                ("New folder", &NewFolder),
                ("Duplicate", &Duplicate),
                ("Make link", &MakeLink),
                ("Send to Nearby Device", &SendNearby),
                ("Move to Trash", &Trash),
                ("Delete permanently", &DeletePermanently),
                ("Restore from Trash", &Restore),
            ],
        ),
        (
            "View",
            vec![
                ("List", &ListView),
                ("Grid", &GridView),
                ("Columns", &ColumnsView),
                ("Show hidden files", &ToggleHidden),
                ("Sidebar", &nd::actions::ToggleSidebar),
                ("Preview pane", &TogglePreview),
                ("Split view", &ToggleSplit),
                ("Switch pane", &SwitchPane),
                ("Terminal panel", &ToggleTerminal),
                ("Zoom in", &ZoomIn),
                ("Zoom out", &ZoomOut),
                ("Normal size", &ZoomReset),
            ],
        ),
        (
            "Windows and tabs",
            vec![
                ("New window", &NewWindow),
                ("New tab", &NewTab),
                ("Close tab", &CloseTab),
                ("Reopen closed tab", &ReopenClosedTab),
                ("Next tab", &NextTab),
                ("Previous tab", &PreviousTab),
                ("First tab", &SelectTab(0)),
                ("Main menu", &MainMenu),
                ("Preferences", &Preferences),
                ("Keyboard shortcuts", &KeyboardShortcuts),
            ],
        ),
    ];
    let servers = crate::drives::services(cx).gio.is_some();
    rows.into_iter()
        .map(|(title, commands)| {
            let found = commands
                .into_iter()
                .filter(|(_, action)| servers || !action.partial_eq(&ConnectToServer))
                .filter_map(|(label, action)| {
                    let kind = action.as_any();
                    if !split
                        && (kind.is::<SwitchPane>() || kind.is::<CopyToOtherPane>() || kind.is::<MoveToOtherPane>())
                    {
                        return None;
                    }
                    let keys = keys_for(cx, action);
                    (!keys.is_empty()).then_some((label, keys))
                })
                .collect();
            (title, found)
        })
        .collect()
}

/// Every single-stroke binding of `action`, as the platform writes it ("Ctrl+Shift+T"), in the
/// order they were bound and each once.
fn keys_for(cx: &App, action: &dyn Action) -> String {
    let mut seen: Vec<String> = Vec::new();
    for binding in cx.key_bindings() {
        if !binding.action().partial_eq(action) {
            continue;
        }
        let [stroke] = binding.keystrokes() else { continue };
        let m = stroke.modifiers();
        let label = keystroke(m.control, m.alt, m.shift, m.platform, stroke.key());
        if !seen.contains(&label) {
            seen.push(label);
        }
    }
    seen.join(", ")
}

fn keystroke(control: bool, alt: bool, shift: bool, platform: bool, key: &str) -> String {
    let platform_name = if nd::platform::target() == Target::MacOs { "Cmd" } else { "Super" };
    let mut parts: Vec<String> = [(control, "Ctrl"), (platform, platform_name), (alt, "Alt"), (shift, "Shift")]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| name.to_owned())
        .collect();
    let named = match key {
        "enter" => "Enter",
        "backspace" => "Backspace",
        "delete" => "Delete",
        "escape" => "Esc",
        "space" => "Space",
        "tab" => "Tab",
        "left" => "Left",
        "right" => "Right",
        "up" => "Up",
        "down" => "Down",
        "home" => "Home",
        "pageup" => "Page Up",
        "pagedown" => "Page Down",
        _ => "",
    };
    parts.push(if named.is_empty() { key.to_uppercase() } else { named.to_owned() });
    parts.join("+")
}

impl Render for ShortcutsSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sections = self.groups.iter().filter(|(_, rows)| !rows.is_empty()).map(|(title, rows)| {
            form_section().title(*title).children(rows.iter().map(|(label, keys)| {
                form_row(*label).child(text(keys.clone()).text_color(theme.text.secondary)).into_any_element()
            }))
        });
        sheet_layout("Keyboard shortcuts").child(form().children(sections)).footer(
            button("shortcuts-done", "Done")
                .primary()
                .on_click(cx.listener(|_, _: &ClickEvent, window, cx| window.close_sheet(cx))),
        )
    }
}
