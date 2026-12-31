//! "Send to Nearby Device": one sheet with the files on top and every device that can take them
//! below, from each route as it finds them. A route looks only while a sheet is open.

pub mod localsend;
mod nearby;
mod taildrop;
mod transfers;

use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::time::Duration;
use trove_i18n::{tr, tr_n};

use nd::prelude::*;

pub use transfers::{Job, State, Transfer, Transfers, transfers};

use crate::actions::DRAG_FILES;
use crate::ops::{self, Origin};

const ROW_HEIGHT: f32 = 44.;

/// Where the routes look: the desktop's own services, or a test's stand-ins.
#[derive(Clone)]
pub struct Config {
    pub bus: Bus,
    /// Where LocalSend devices are asked for, `None` to leave it out.
    pub localsend: Option<SocketAddrV4>,
    /// The `tailscale` command, `None` to leave Taildrop out.
    pub tailscale: Option<PathBuf>,
    pub system: nd::system::System,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Bus {
    Session,
    At(String),
    Off,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bus: Bus::Session,
            localsend: Some(localsend::GROUP),
            tailscale: Some("tailscale".into()),
            system: nd::system::system(),
        }
    }
}

fn config(cx: &App) -> Config {
    cx.try_global::<Config>().cloned().unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Phone,
    Tablet,
    Computer,
    Unknown,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Phone => tr!("Phone"),
            Self::Tablet => tr!("Tablet"),
            Self::Computer => tr!("Computer"),
            Self::Unknown => tr!("Device"),
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Computer => crate::icons::computer(),
            Self::Phone | Self::Tablet => crate::icons::phone(),
            Self::Unknown => Icon::Send,
        }
    }
}

/// Who finds devices. Each replaces its own list whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Nearby,
    LocalSend,
    Taildrop,
}

/// How to reach one device.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    /// PolyDrop's device id, on this bus.
    Nearby(Bus, String),
    LocalSend(localsend::Peer),
    /// The `tailscale` command and the machine's name in the tailnet.
    Taildrop(PathBuf, String),
}

impl Route {
    /// Starts the transfer on a thread of its own, which reports through `job`.
    fn send(&self, _config: &Config, job: Job) {
        match self {
            Self::Nearby(bus, device) => nearby::send(bus.clone(), device.clone(), job),
            Self::LocalSend(peer) => localsend::send(peer.clone(), job),
            Self::Taildrop(program, target) => taildrop::send(program.clone(), target.clone(), job),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub name: String,
    pub kind: Kind,
    /// The protocol, as a person knows it.
    pub via: String,
    /// Why files cannot be sent to it now, and what to do.
    pub problem: Option<String>,
    pub route: Route,
}

/// What the sheet offers for Apple devices, which see this computer only once it shows itself.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Apple {
    #[default]
    Unavailable,
    Find,
    TurnOn,
    Starting,
    Searching,
}

/// What a route's thread tells the sheet.
#[derive(Debug)]
pub enum Found {
    Devices(Source, Vec<Device>),
    Apple(Apple),
    Note(Source, Option<String>),
}

/// The routes looking for one sheet. Dropping it stops them.
struct Search {
    found: flume::Receiver<Found>,
    nearby: nearby::Search,
    _localsend: localsend::Search,
}

impl Search {
    fn start(config: &Config) -> Self {
        let (tx, found) = flume::unbounded();
        let nearby = nearby::Search::start(config.bus.clone(), tx.clone());
        let _localsend = localsend::Search::start(config.localsend, tx.clone());
        taildrop::discover(config.tailscale.clone(), tx);
        Self { found, nearby, _localsend }
    }
}

/// "holiday.jpg" or "holiday.jpg and 3 more".
fn title_of(paths: &[PathBuf]) -> String {
    let first = paths.first().map(|p| one_line(&ops::name_of(p))).unwrap_or_default();
    match paths.len() {
        0 | 1 => first,
        n => tr_n!(n - 1, "{name} and {count} more", "{name} and {count} more", name = first),
    }
}

/// A name from another device, held to one line.
pub fn one_line(text: &str) -> String {
    let mut out: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(200).collect();
    if text.chars().count() > 200 {
        out.push('\u{2026}');
    }
    out
}

pub struct SendSheet {
    paths: Vec<PathBuf>,
    search: Option<Search>,
    found: HashMap<Source, Vec<Device>>,
    notes: std::collections::BTreeMap<Source, String>,
    apple: Apple,
    /// The devices in the order shown, under the keys the list knows them by.
    devices: Vec<(u32, Device)>,
    keys: Vec<(Route, u32)>,
    list: ListState<u32>,
    versions: u64,
    sent: Vec<u64>,
    transfers: Entity<Transfers>,
    /// What is typed for each transfer that asks for a PIN.
    pins: HashMap<u64, SharedString>,
    window: nd::core::WindowId,
    _watch: Subscription,
}

/// Opens the sheet for `paths` over the origin's window.
pub fn open(cx: &mut App, origin: Origin, paths: Vec<PathBuf>) -> WindowHandle<SendSheet> {
    // The demo fixture looks only where it was given somewhere to look.
    let look = cx.try_global::<Config>().is_some() || !crate::env::get().demo;
    open_on(cx, origin, paths, look)
}

fn open_on(cx: &mut App, origin: Origin, paths: Vec<PathBuf>, look: bool) -> WindowHandle<SendSheet> {
    let config = config(cx);
    let transfers = transfers(cx);
    let options = WindowOptions::main("main.nearby")
        .title(tr!("Send to Nearby Device"))
        .kind(WindowKind::Sheet { parent: origin.window })
        .size(size(px(460.), px(520.)));
    let sheet = cx.open_window(options, {
        let transfers = transfers.clone();
        move |window, cx| {
            let window = window.id();
            cx.new(|cx| SendSheet::new(paths, look.then(|| Search::start(&config)), transfers, window, cx))
        }
    });
    let id = sheet.id();
    // Detached, as a subscription the sheet held would go with it.
    cx.on_window_closed(id, move |cx| transfers.update(cx, |t, cx| t.sheet_closed(id, cx))).detach();
    sheet
}

/// The sheet over a demo window, for the appearance audit: devices that are made up, one of
/// them out of reach, and nothing looked for.
pub fn open_demo(cx: &mut App) -> nd::core::WindowId {
    let parent = crate::open_demo(cx);
    let docs = crate::demo::root().join("Documents");
    let paths = ["chapter1.md", "chapter2.md"].map(|n| docs.join(n)).to_vec();
    let sheet = open_on(cx, Origin { window: parent.id(), tab: None }, paths, false);
    let device = |name: &str, kind, via: &str, problem: Option<&str>| Device {
        name: name.into(),
        kind,
        via: via.into(),
        problem: problem.map(Into::into),
        route: Route::Nearby(Bus::Off, name.into()),
    };
    let devices = vec![
        device("Living room phone", Kind::Phone, "Quick Share", None),
        device("Studio tablet", Kind::Tablet, "AirDrop", Some("Unlock it and try again.")),
    ];
    let laptop = Device {
        name: "Office laptop".into(),
        kind: Kind::Computer,
        via: "LocalSend".into(),
        problem: None,
        route: Route::Nearby(Bus::Off, "laptop".into()),
    };
    sheet.root().clone().update(cx, |s, cx| {
        let found = [
            Found::Devices(Source::Nearby, devices),
            Found::Devices(Source::LocalSend, vec![laptop]),
            Found::Apple(Apple::Find),
        ];
        s.apply(found.into(), cx);
    });
    sheet.id()
}

impl SendSheet {
    fn new(
        paths: Vec<PathBuf>,
        search: Option<Search>,
        transfers: Entity<Transfers>,
        window: nd::core::WindowId,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(search) = &search {
            crate::pump::pump(search.found.clone(), cx.weak_entity(), |s: &mut Self, batch, cx| {
                s.apply(batch, cx);
                true
            });
        }
        let watch = cx.observe(&transfers, |s: &mut Self, transfers, cx| {
            let t = transfers.read(cx);
            s.pins.retain(|id, _| t.get(*id).is_some_and(|t| matches!(t.state, State::NeedsPin { .. })));
            cx.notify();
        });
        Self {
            paths,
            search,
            found: HashMap::new(),
            notes: Default::default(),
            apple: Apple::default(),
            devices: Vec::new(),
            keys: Vec::new(),
            list: ListState::new(cx).estimated_row_height(px(ROW_HEIGHT)),
            versions: 0,
            sent: Vec::new(),
            transfers,
            pins: HashMap::new(),
            window,
            _watch: watch,
        }
    }

    pub fn devices(&self) -> impl Iterator<Item = &Device> {
        self.devices.iter().map(|(_, d)| d)
    }

    pub fn apple(&self) -> Apple {
        self.apple
    }

    /// The transfers this sheet started.
    pub fn sent(&self) -> &[u64] {
        &self.sent
    }

    pub fn transfer_state(&self, id: u64, cx: &App) -> Option<State> {
        self.transfers.read(cx).get(id).map(|t| t.state.clone())
    }

    fn apply(&mut self, batch: Vec<Found>, cx: &mut Context<Self>) {
        for found in batch {
            match found {
                Found::Devices(source, devices) => {
                    self.found.insert(source, devices);
                }
                Found::Apple(apple) => self.apple = apple,
                Found::Note(source, Some(note)) => {
                    self.notes.insert(source, note);
                }
                Found::Note(source, None) => {
                    self.notes.remove(&source);
                }
            }
        }
        self.relist(cx);
    }

    /// Rows keep their key while their device stays, so a list that grows does not jump.
    fn relist(&mut self, cx: &mut Context<Self>) {
        let mut sources: Vec<_> = self.found.keys().copied().collect();
        sources.sort();
        let devices: Vec<Device> = sources.iter().flat_map(|s| self.found[s].iter().cloned()).collect();
        let old = std::mem::take(&mut self.devices);
        for device in devices {
            let key = match self.keys.iter().find(|(route, _)| *route == device.route) {
                Some((_, key)) => *key,
                None => {
                    let key = self.keys.len() as u32;
                    self.keys.push((device.route.clone(), key));
                    key
                }
            };
            self.devices.push((key, device));
        }
        if old == self.devices {
            cx.notify();
            return;
        }
        self.versions += 1;
        let version = self.versions;
        self.list.set_items_versioned(self.devices.iter().map(|(key, _)| (*key, version)), cx);
        cx.notify();
    }

    /// Applies what the routes have found, waiting up to `wait` for the first of it: the host's
    /// pump, for tier 1 tests.
    pub fn drain(&mut self, wait: Duration, cx: &mut Context<Self>) {
        let Some(search) = &self.search else { return };
        let mut batch: Vec<_> = search.found.recv_timeout(wait).into_iter().collect();
        batch.extend(search.found.try_iter());
        if !batch.is_empty() {
            self.apply(batch, cx);
        }
    }

    /// Sends the sheet's files to the device under `key`.
    pub fn send(&mut self, key: u32, cx: &mut Context<Self>) {
        self.send_paths(key, self.paths.clone(), cx);
    }

    /// Sends the files among `paths` to the device under `key`. Telling them from folders waits
    /// for the server they are on.
    pub fn send_dropped(&mut self, key: u32, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        ops::background(
            cx.weak_entity(),
            move || paths.into_iter().filter(|p| !p.is_dir()).collect(),
            move |s: &mut Self, files, cx| s.send_paths(key, files, cx),
        );
    }

    fn send_paths(&mut self, key: u32, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some((_, device)) = self.devices.iter().find(|(k, _)| *k == key) else { return };
        if device.problem.is_some() || paths.is_empty() {
            return;
        }
        let device = device.clone();
        let id = self.transfers.update(cx, |t, cx| t.start(device, paths, self.window, cx));
        self.sent.push(id);
        cx.notify();
    }

    pub fn find_apple(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &self.search {
            search.nearby.find_apple();
            self.apple = Apple::Starting;
            cx.notify();
        }
    }

    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        cx.close_window(window.id());
    }

    fn row(&mut self, key: u32, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some((_, device)) = self.devices.iter().find(|(k, _)| *k == key) else { return div().into_any_element() };
        let detail = match &device.problem {
            Some(problem) => one_line(problem),
            None => format!("{} \u{b7} {}", device.kind.label(), device.via),
        };
        let usable = device.problem.is_none();
        let (name, sub) = if usable {
            (theme.text.primary, theme.text.secondary)
        } else {
            (theme.text.secondary, theme.text.secondary)
        };
        let (click, drop) = (cx.weak_entity(), cx.weak_entity());
        h_flex()
            .id(format!("send-device-{key}"))
            .h(px(ROW_HEIGHT))
            .w_full()
            .px(theme.spacing.sm)
            .gap(theme.spacing.md)
            .items_center()
            .rounded(theme.radius.md)
            .child(icon(device.kind.icon(), 20.).text_color(sub).flex_none())
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(text(one_line(&device.name)).text_color(name).truncate())
                    .child(text(detail).text_size(theme.type_scale.footnote).text_color(sub).truncate()),
            )
            .when(usable, |row| {
                row.hover(|s| s.bg(theme.surface.raised_hover))
                    .on_tap(move |_: &TapEvent, _, cx| {
                        let _ = click.update(cx, |s, cx| s.send(key, cx));
                    })
                    .accepts_drops([DRAG_FILES, DragItem::FILES])
                    .on_drop_files(move |_, files, window, cx| {
                        let drop = drop.clone();
                        files.then(window, cx, move |item, _answer, _, cx| {
                            let paths = item.ids.iter().map(|id| PathBuf::from(id.as_ref())).collect();
                            let _ = drop.update(cx, |s, cx| s.send_dropped(key, paths, cx));
                        });
                    })
            })
            .into_any_element()
    }

    fn transfer(&self, id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let transfers = self.transfers.read(cx);
        let t = transfers.get(id)?;
        let (status, state) = (t.status(), t.state.clone());
        let failed = matches!(state, State::Failed(_) | State::Declined);
        let cancel = self.transfers.clone();
        let mut column = v_flex().id(format!("send-transfer-{id}")).gap(theme.spacing.xs).child(
            h_flex()
                .gap(theme.spacing.sm)
                .items_center()
                .child(text(status).id(format!("send-status-{id}")).flex_1().min_w_0().text_color(if failed {
                    theme.text.danger
                } else {
                    theme.text.primary
                }))
                .when(!state.is_over(), |row| {
                    row.child(button(format!("send-cancel-{id}"), tr!("Cancel")).on_click(
                        move |_: &ClickEvent, _, cx| {
                            cancel.update(cx, |t, cx| t.cancel(id, cx));
                        },
                    ))
                }),
        );
        match state {
            State::Sending { done, total } => {
                let fraction = (total > 0).then_some((done as f64 / total as f64) as f32);
                column = column.child(progress(fraction).id(format!("send-progress-{id}")).w_full());
            }
            State::Waiting(_) => {
                column = column.child(progress(None).id(format!("send-progress-{id}")).w_full());
            }
            State::NeedsPin { .. } => {
                let (typed, retry) = (cx.weak_entity(), cx.weak_entity());
                column = column.child(
                    h_flex()
                        .gap(theme.spacing.sm)
                        .child(
                            div().flex_1().child(
                                secure_field(format!("send-pin-{id}"))
                                    .label(tr!("PIN"))
                                    .text(self.pins.get(&id).cloned().unwrap_or_default())
                                    .w_full()
                                    .on_change(move |e: &TextChanged, _, cx| {
                                        let _ = typed.update(cx, |s, _| s.pins.insert(id, e.text.clone()));
                                    }),
                            ),
                        )
                        .child(button(format!("send-pin-ok-{id}"), tr!("Send")).on_click(
                            move |_: &ClickEvent, _, cx| {
                                let _ = retry.update(cx, |s, cx| {
                                    let pin = s.pins.remove(&id).unwrap_or_default().to_string();
                                    s.transfers.update(cx, |t, cx| t.retry_with_pin(id, pin, cx));
                                });
                            },
                        )),
                );
            }
            _ => {}
        }
        Some(column.into_any_element())
    }
}

impl Render for SendSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let transfers: Vec<_> = self.sent.clone().into_iter().filter_map(|id| self.transfer(id, cx)).collect();
        let theme = cx.theme();
        let note = |id: String, words: String| {
            text(words).id(id).text_size(theme.type_scale.footnote).text_color(theme.text.secondary)
        };
        let apple = match self.apple {
            Apple::Find => Some(tr!("Find Apple Devices")),
            Apple::TurnOn => Some(tr!("Turn On AirDrop")),
            Apple::Unavailable | Apple::Starting | Apple::Searching => None,
        };
        let me = cx.weak_entity();
        let close = cx.weak_entity();
        let escape = cx.weak_entity();
        div()
            .id("send-sheet")
            .size_full()
            .on_action(move |_: &nd::actions::Cancel, window, cx| {
                let _ = escape.update(cx, |s, cx| s.close(window, cx));
            })
            .child(
                sheet_layout(tr!("Send to Nearby Device"))
                    .child(
                        v_flex()
                            .size_full()
                            .gap(theme.spacing.md)
                            .child(
                                text(title_of(&self.paths))
                                    .id("send-files")
                                    .text_color(theme.text.secondary)
                                    .truncate(),
                            )
                            .child(div().flex_1().min_h_0().child(list(
                                "send-devices",
                                &self.list,
                                cx.processor(Self::row),
                            )))
                            .when(self.devices.is_empty(), |c| {
                                c.child(note("send-looking".into(), tr!("Looking for devices\u{2026}").into()))
                            })
                            .children(
                                self.notes
                                    .values()
                                    .enumerate()
                                    .map(|(i, words)| note(format!("send-note-{i}"), one_line(words))),
                            )
                            .when(self.apple == Apple::Starting, |c| {
                                c.child(note(
                                    "send-apple-starting".into(),
                                    tr!("Looking for Apple devices\u{2026}").into(),
                                ))
                            })
                            .children(apple.map(|label| {
                                v_flex()
                                    .gap(theme.spacing.xs)
                                    .child(div().child(button("send-apple", label).on_click(
                                        move |_: &ClickEvent, _, cx| {
                                            let _ = me.update(cx, |s, cx| s.find_apple(cx));
                                        },
                                    )))
                                    .child(note(
                                        "send-apple-note".into(),
                                        "Your computer is visible to everyone nearby for 10 minutes. Wi-Fi may be \
                                         slower."
                                            .into(),
                                    ))
                            }))
                            .children(transfers),
                    )
                    .footer(button("send-close", tr!("Close")).on_click(move |_: &ClickEvent, window, cx| {
                        let _ = close.update(cx, |s, cx| s.close(window, cx));
                    })),
            )
    }
}
