//! Connect to Server: an address and its password, the servers used before, and whatever GVfs
//! asks on the way. A connected server is a folder, which the window goes to.

use std::rc::Rc;
use std::time::Duration;
use trove_i18n::tr;

use nd::core::WindowId;
use nd::prelude::*;
use nd::settings::Store;
use serde::{Deserialize, Serialize};
use trove_drives::gvfs::{self, Address, Ask, Connecting, Event, Reply, Scheme, Secret, Typed};

use crate::ops;
use crate::pump::pump;

const ADDRESS: &str = "connect-address";
const ANSWER: &str = "connect-answer";
/// How many servers are remembered.
const RECENT_MAX: usize = 8;

/// The servers connected to, newest first, as addresses without passwords.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Servers {
    recent: Vec<String>,
}

struct Saved(Rc<Store<Servers>>);

/// Runs `then` with the remembered servers: at once when they are in memory, else once they are
/// read off the main thread. `then` may run inside an update of [`super::Drives`].
fn with_servers(cx: &mut App, then: impl FnOnce(&Store<Servers>, &mut App) + 'static) {
    if let Some(saved) = cx.try_global::<Saved>() {
        let servers = saved.0.clone();
        return then(&servers, cx);
    }
    let path = crate::session::state_file("servers.json");
    ops::background(
        super::shared(cx).downgrade(),
        move || {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            Store::open(path, 1, None)
        },
        move |_, read, cx| {
            // Two sheets can both have asked; the first to be read is the one kept.
            if !cx.has_global::<Saved>() {
                cx.set_global(Saved(Rc::new(read)));
            }
            let servers = cx.global::<Saved>().0.clone();
            then(&servers, cx);
        },
    );
}

fn remember(cx: &mut App, uri: String) {
    with_servers(cx, move |servers, _| {
        servers.update(|s| {
            s.recent.retain(|u| *u != uri);
            s.recent.insert(0, uri);
            s.recent.truncate(RECENT_MAX);
        });
    });
}

pub struct ConnectSheet {
    window: WindowId,
    parent: WindowId,
    address: Typed,
    password: SharedString,
    /// What the server's question is being answered with.
    answer: SharedString,
    recent: Vec<String>,
    session: Option<(Connecting, String)>,
    /// Counts the attempts, so a late event of an abandoned one is dropped.
    attempt: u64,
    asking: Option<Ask>,
    error: Option<String>,
}

/// Opens the sheet over `parent`; with `to`, it starts connecting there at once.
pub fn open(cx: &mut App, parent: WindowId, to: Option<Address>) -> WindowHandle<ConnectSheet> {
    super::shared(cx).update(cx, |d, cx| d.refresh_machines(cx));
    let options = WindowOptions::main("main.connect")
        .title(tr!("Connect to Server"))
        .kind(WindowKind::Sheet { parent })
        .size(size(px(460.), px(420.)));
    let sheet = cx.open_window(options, move |window, cx| {
        let own = window.id();
        cx.new(|cx| {
            let mut sheet = ConnectSheet {
                window: own,
                parent,
                address: Typed::default(),
                password: SharedString::default(),
                answer: SharedString::default(),
                recent: Vec::new(),
                session: None,
                attempt: 0,
                asking: None,
                error: None,
            };
            if let Some(to) = to {
                sheet.address.edit(&to.uri());
                sheet.start(to, None, cx);
            }
            sheet
        })
    });
    super::focus(sheet.id(), ADDRESS);
    let shown = sheet.root().downgrade();
    with_servers(cx, move |servers, cx| {
        let recent = servers.get().recent.clone();
        let _ = shown.update(cx, |s, cx| {
            if s.recent.is_empty() {
                s.recent = recent;
                cx.notify();
            }
        });
    });
    sheet
}

/// The sheet over a demo window, for the appearance audit, with a server used before.
pub fn open_demo(cx: &mut App) -> WindowId {
    let parent = crate::open_demo(cx);
    let sheet = open(cx, parent.id(), None);
    sheet.root().clone().update(cx, |s, cx| {
        s.recent = vec!["sftp://demo@nas.local/".into(), "smb://media.local/films".into()];
        cx.notify();
    });
    sheet.id()
}

impl ConnectSheet {
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn asking(&self) -> Option<&Ask> {
        self.asking.as_ref()
    }

    pub fn recent(&self) -> &[String] {
        &self.recent
    }

    /// Who the address logs in to: the server and the user on it.
    fn destination(&self) -> Option<(Scheme, Option<String>, String)> {
        Address::parse(&self.address.full()).ok().map(|(a, _)| (a.scheme, a.user, a.host))
    }

    pub fn set_address(&mut self, text: SharedString, cx: &mut Context<Self>) {
        let before = self.destination();
        self.address.edit(&text);
        // What was typed for one server must not reach another.
        if self.destination() != before {
            (self.password, self.answer) = Default::default();
        }
        cx.notify();
    }

    pub fn set_password(&mut self, text: SharedString, cx: &mut Context<Self>) {
        self.password = text;
        cx.notify();
    }

    pub fn set_answer(&mut self, text: SharedString, cx: &mut Context<Self>) {
        self.answer = text;
        cx.notify();
    }

    pub fn connect(&mut self, cx: &mut Context<Self>) {
        if self.session.is_some() {
            return;
        }
        match Address::parse(&self.address.full()) {
            Ok((address, typed)) => {
                let password = std::mem::take(&mut self.password);
                // A password written in the address leaves the field with it.
                self.address.edit(&address.uri());
                let password = typed.or_else(|| (!password.is_empty()).then(|| password.to_string()));
                self.start(address, password, cx);
            }
            Err(why) => self.error = Some(why),
        }
        cx.notify();
    }

    fn start(&mut self, address: Address, password: Option<String>, cx: &mut Context<Self>) {
        let Some(program) = super::services(cx).gio else { return };
        let uri = address.uri();
        let session = gvfs::connect(program, address, password);
        self.attempt += 1;
        let attempt = self.attempt;
        self.error = None;
        pump(session.events.clone(), cx.weak_entity(), move |this: &mut Self, events, cx| {
            let current = this.attempt == attempt && this.session.is_some();
            if current {
                for event in events {
                    this.apply(event, cx);
                }
            }
            current && this.session.is_some()
        });
        self.session = Some((session, uri));
    }

    fn apply(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Ask(ask) => {
                self.answer = match &ask {
                    Ask::Secret { suggested, .. } => suggested.clone().into(),
                    Ask::Question { .. } => SharedString::default(),
                };
                self.asking = Some(ask);
                super::focus(self.window, ANSWER);
            }
            Event::Done(Ok(dir)) => {
                if let Some((_, uri)) = self.session.take() {
                    remember(cx, uri);
                }
                cx.close_window(self.window);
                super::show(cx, self.parent, dir);
            }
            Event::Done(Err(why)) => {
                (self.session, self.asking) = (None, None);
                self.error = Some(why);
            }
        }
        cx.notify();
    }

    /// Takes the next event, for tests, which pump nothing.
    pub fn drain(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        if let Some(event) = self.session.as_ref().and_then(|(s, _)| s.events.recv_timeout(timeout).ok()) {
            self.apply(event, cx);
        }
    }

    pub fn answer_text(&mut self, cx: &mut Context<Self>) {
        let text = std::mem::take(&mut self.answer);
        self.reply(Reply::Text(text.to_string()), cx);
    }

    pub fn choose(&mut self, choice: usize, cx: &mut Context<Self>) {
        self.reply(Reply::Choice(choice), cx);
    }

    fn reply(&mut self, reply: Reply, cx: &mut Context<Self>) {
        if let Some((session, _)) = &self.session {
            session.reply(reply);
            self.asking = None;
            cx.notify();
        }
    }

    /// Gives up on the attempt under way, or closes the sheet.
    pub fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.take().is_some() {
            self.asking = None;
            cx.notify();
        } else {
            cx.close_window(window.id());
        }
    }

    fn pick_recent(&mut self, uri: &str, cx: &mut Context<Self>) {
        self.set_address(uri.to_owned().into(), cx);
        self.connect(cx);
    }

    fn form(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (address, password) = (cx.weak_entity(), cx.weak_entity());
        let (enter, enter_password) = (cx.weak_entity(), cx.weak_entity());
        let mut body = v_flex()
            .gap(theme.spacing.sm)
            .child(
                text_field(ADDRESS)
                    .label(tr!("Server address"))
                    .placeholder(tr!("sftp://user@host or smb://host/share"))
                    .text(self.address.shown())
                    .w_full()
                    .on_change(move |e: &TextChanged, _, cx| {
                        let _ = address.update(cx, |this, cx| this.set_address(e.text.clone(), cx));
                    })
                    .on_submit(move |_: &TextSubmitted, _, cx| {
                        let _ = enter.update(cx, |this, cx| this.connect(cx));
                    }),
            )
            .child(
                secure_field("connect-password")
                    .label(tr!("Password"))
                    .placeholder(tr!("Password, if it needs one"))
                    .text(self.password.clone())
                    .w_full()
                    .on_change(move |e: &TextChanged, _, cx| {
                        let _ = password.update(cx, |this, cx| this.set_password(e.text.clone(), cx));
                    })
                    .on_submit(move |_: &TextSubmitted, _, cx| {
                        let _ = enter_password.update(cx, |this, cx| this.connect(cx));
                    }),
            );
        if !self.recent.is_empty() {
            body = body.child(text(tr!("Recent servers")).text_color(theme.text.secondary));
            for (i, uri) in self.recent.iter().enumerate() {
                let (me, uri) = (cx.weak_entity(), uri.clone());
                body = body.child(button(format!("connect-recent-{i}"), uri.clone()).on_click(
                    move |_: &ClickEvent, _, cx| {
                        let _ = me.update(cx, |this, cx| this.pick_recent(&uri, cx));
                    },
                ));
            }
        }
        body
    }

    fn question(&self, ask: &Ask, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        match ask {
            Ask::Secret { message, what, .. } => {
                let (change, enter) = (cx.weak_entity(), cx.weak_entity());
                let (field, label) = match what {
                    Secret::User => (text_field(ANSWER), tr!("User name")),
                    Secret::Domain => (text_field(ANSWER), tr!("Domain")),
                    Secret::Password => (secure_field(ANSWER), tr!("Password")),
                };
                v_flex().gap(theme.spacing.sm).child(text(message.clone())).child(
                    field
                        .label(label)
                        .placeholder(label)
                        .text(self.answer.clone())
                        .w_full()
                        .on_change(move |e: &TextChanged, _, cx| {
                            let _ = change.update(cx, |this, cx| this.set_answer(e.text.clone(), cx));
                        })
                        .on_submit(move |_: &TextSubmitted, _, cx| {
                            let _ = enter.update(cx, |this, cx| this.answer_text(cx));
                        }),
                )
            }
            Ask::Question { message, choices } => {
                let mut body = v_flex().gap(theme.spacing.sm).child(text(message.clone()));
                for (i, choice) in choices.iter().enumerate() {
                    let me = cx.weak_entity();
                    body = body.child(button(format!("connect-choice-{i}"), choice.clone()).on_click(
                        move |_: &ClickEvent, _, cx| {
                            let _ = me.update(cx, |this, cx| this.choose(i, cx));
                        },
                    ));
                }
                body
            }
        }
    }
}

impl Render for ConnectSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let asking = self.asking.clone();
        let body = match &asking {
            Some(ask) => self.question(ask, cx),
            None if self.session.is_some() => h_flex()
                .gap(theme.spacing.sm)
                .items_center()
                .child(spinner().label(tr!("Connecting")))
                .child(text(tr!("Connecting\u{2026}"))),
            None => self.form(cx),
        };
        let note = self.error.clone().map(|why| {
            text(why).id("connect-error").text_size(theme.type_scale.footnote).text_color(theme.text.danger)
        });
        let (cancel, escape, go) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        let mut sheet = sheet_layout(tr!("Connect to Server"))
            .child(v_flex().gap(theme.spacing.md).child(body).children(note))
            .footer(button("connect-cancel", tr!("Cancel")).on_click(move |_: &ClickEvent, window, cx| {
                let _ = cancel.update(cx, |this, cx| this.cancel(window, cx));
            }));
        if matches!(asking, Some(Ask::Secret { .. })) {
            sheet = sheet.footer(button("connect-answer-ok", tr!("Continue")).primary().on_click(
                move |_: &ClickEvent, _, cx| {
                    let _ = go.update(cx, |this, cx| this.answer_text(cx));
                },
            ));
        } else if self.session.is_none() {
            sheet = sheet.footer(
                button("connect-ok", tr!("Connect"))
                    .primary()
                    .disabled(self.address.shown().trim().is_empty())
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let _ = go.update(cx, |this, cx| this.connect(cx));
                    }),
            );
        }
        div()
            .id("connect-sheet")
            .size_full()
            .on_action(move |_: &nd::actions::Cancel, window, cx| {
                let _ = escape.update(cx, |this, cx| this.cancel(window, cx));
            })
            .child(sheet)
    }
}
