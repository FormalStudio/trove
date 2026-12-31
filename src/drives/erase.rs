//! The sheet that formats a drive or writes an image over it: what to make, a confirmation that
//! names the device, its model and size, then progress with Cancel.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use trove_i18n::tr;

use nd::core::WindowId;
use nd::prelude::*;
use trove_drives::model::size_text;
use trove_drives::{Cancel, Disks, EraseError, Filesystem, Step, Target, may_erase};

use crate::ops;
use crate::pump::{live, pump};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Format,
    Image(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    Choose,
    Confirm,
    Working(Step),
    /// The outcome, and whether it is a failure.
    Ended(String, bool),
}

enum Message {
    Step(Step),
    Done(Result<(), EraseError>),
}

pub struct EraseSheet {
    target: Target,
    kind: Kind,
    formats: Vec<Filesystem>,
    format: Filesystem,
    label: SharedString,
    stage: Stage,
    cancel: Cancel,
    messages: Option<flume::Receiver<Message>>,
    _watch: Subscription,
}

/// Opens the sheet for `block` if it may be erased, else says why not.
pub(super) fn ask(cx: &mut App, parent: WindowId, block: &str, image: Option<PathBuf>) {
    let Some(disks) = super::services(cx).disks else { return };
    let (block, read) = (block.to_owned(), disks.clone());
    let drives = super::shared(cx).downgrade();
    ops::background(
        drives,
        move || {
            let snapshot = read.snapshot()?;
            let target = may_erase(&snapshot, &block).map_err(|e| e.to_string())?;
            Ok::<_, String>((snapshot, target))
        },
        move |drives, found, cx| match found {
            Ok((snapshot, target)) => {
                // The sheet compares its target with what the app knows, which may be older.
                drives.set_snapshot(snapshot, cx);
                let kind = image.map_or(Kind::Format, Kind::Image);
                cx.defer(move |cx| {
                    open(cx, parent, target, kind);
                });
            }
            Err(why) => {
                nd::chrome::alert(cx, parent, Alert::new(tr!("Can\u{2019}t erase this drive")).message(why), |_, _| {})
            }
        },
    );
}

pub fn open(cx: &mut App, parent: WindowId, target: Target, kind: Kind) -> WindowHandle<EraseSheet> {
    let title = match kind {
        Kind::Format => tr!("Format Drive"),
        Kind::Image(_) => tr!("Write Disk Image"),
    };
    let options = WindowOptions::main("main.erase")
        .title(title)
        .kind(WindowKind::Sheet { parent })
        .size(size(px(460.), px(320.)));
    let disks = super::services(cx).disks;
    cx.open_window(options, move |_, cx| cx.new(|cx| EraseSheet::new(target, kind, disks, cx)))
}

/// The sheet over a demo window, for the appearance audit: the confirmation for a stick that
/// does not exist, with no disk service behind it.
pub fn open_demo(cx: &mut App) -> WindowId {
    let parent = crate::open_demo(cx);
    let target = Target {
        block: "demo".into(),
        device: "/dev/sdz".into(),
        model: "Demo Stick".into(),
        size: 32_000_000_000,
        whole: true,
        drive: "demo".into(),
        serial: String::new(),
        media_detected: 0,
        number: 0,
        sequence: None,
    };
    let sheet = open(cx, parent.id(), target, Kind::Format);
    sheet.root().clone().update(cx, |s, cx| {
        s.formats = Filesystem::ALL.to_vec();
        s.proceed(cx);
    });
    sheet.id()
}

impl EraseSheet {
    fn new(target: Target, kind: Kind, disks: Option<Arc<dyn Disks>>, cx: &mut Context<Self>) -> Self {
        if kind == Kind::Format
            && let Some(disks) = disks
        {
            ops::background(
                cx.weak_entity(),
                move || disks.formats(),
                |this: &mut Self, formats, cx| {
                    if let Some(first) = formats.first() {
                        this.format = *first;
                    }
                    this.formats = formats;
                    cx.notify();
                },
            );
        }
        // An image needs no choices: it goes straight to the confirmation.
        let stage = if kind == Kind::Format { Stage::Choose } else { Stage::Confirm };
        let drives = super::shared(cx);
        let watch = cx.observe(&drives, |this, drives, cx| this.recheck(&drives, cx));
        Self {
            target,
            kind,
            formats: Vec::new(),
            format: Filesystem::Exfat,
            label: SharedString::default(),
            stage,
            cancel: Cancel::default(),
            messages: None,
            _watch: watch,
        }
    }

    /// Drops the choices and the confirmation once the drive or the medium they were for is gone.
    fn recheck(&mut self, drives: &Entity<super::Drives>, cx: &mut Context<Self>) {
        let drives = drives.read(cx);
        if drives.services.disks.is_none() || !matches!(self.stage, Stage::Choose | Stage::Confirm) {
            return;
        }
        let why = match may_erase(&drives.snapshot, &self.target.block) {
            Ok(now) if now == self.target => return,
            Ok(_) => EraseError::Changed,
            Err(why) => EraseError::Refused(why),
        };
        self.stage = Stage::Ended(why.to_string(), true);
        cx.notify();
    }

    pub fn stage(&self) -> &Stage {
        &self.stage
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// "SanDisk Ultra, 32.0 GB, /dev/sda".
    pub fn named(&self) -> String {
        format!("{}, {}, {}", self.target.name(), size_text(self.target.size), self.target.device)
    }

    pub fn set_format(&mut self, format: Filesystem, cx: &mut Context<Self>) {
        self.format = format;
        cx.notify();
    }

    pub fn set_label(&mut self, label: SharedString, cx: &mut Context<Self>) {
        self.label = label;
        cx.notify();
    }

    fn label_fits(&self) -> bool {
        self.label.len() <= self.format.label_limit()
    }

    fn can_proceed(&self) -> bool {
        self.formats.contains(&self.format) && self.label_fits()
    }

    /// From the choices to the confirmation.
    pub fn proceed(&mut self, cx: &mut Context<Self>) {
        if self.stage == Stage::Choose && self.can_proceed() {
            self.stage = Stage::Confirm;
            cx.notify();
        }
    }

    /// Erases. Only the confirmation leads here.
    pub fn erase(&mut self, cx: &mut Context<Self>) {
        let Some(disks) = super::services(cx).disks else { return };
        if self.stage != Stage::Confirm {
            return;
        }
        let (tx, rx) = flume::unbounded();
        let (target, kind, cancel) = (self.target.clone(), self.kind.clone(), self.cancel.clone());
        let (format, label) = (self.format, self.label.to_string());
        let spawned = std::thread::Builder::new().name("trove-erase".into()).spawn(move || {
            let steps = tx.clone();
            let progress = move |step| {
                let _ = steps.send(Message::Step(step));
            };
            let done = match kind {
                Kind::Format => trove_drives::format(&disks, &target, format, &label, &cancel, &progress),
                Kind::Image(image) => trove_drives::write_image(&disks, &target, &image, &cancel, &progress),
            };
            let _ = tx.send(Message::Done(done));
        });
        self.stage = match spawned {
            Ok(_) => Stage::Working(Step::Unmounting),
            Err(e) => Stage::Ended(e.to_string(), true),
        };
        if live() {
            pump(rx.clone(), cx.weak_entity(), |this: &mut Self, messages, cx| {
                for message in messages {
                    this.apply(message, cx);
                }
                matches!(this.stage, Stage::Working(_))
            });
        }
        self.messages = Some(rx);
        cx.notify();
    }

    fn apply(&mut self, message: Message, cx: &mut Context<Self>) {
        self.stage = match message {
            Message::Step(step) => Stage::Working(step),
            Message::Done(done) => {
                super::shared(cx).update(cx, |d, cx| d.reload(cx));
                match done {
                    Ok(()) => {
                        let done = match self.kind {
                            Kind::Format => tr!("The drive is formatted."),
                            Kind::Image(_) => tr!("The image is written. The drive can be removed."),
                        };
                        Stage::Ended(done.to_owned(), false)
                    }
                    Err(why) => Stage::Ended(why.to_string(), true),
                }
            }
        };
        cx.notify();
    }

    /// Applies what the worker sends until it ends, for tests, which pump nothing.
    pub fn drain(&mut self, timeout: Duration, cx: &mut Context<Self>) {
        while matches!(self.stage, Stage::Working(_)) {
            let Some(message) = self.messages.as_ref().and_then(|m| m.recv_timeout(timeout).ok()) else { break };
            self.apply(message, cx);
        }
    }

    /// Stops the work under way, or closes the sheet.
    pub fn stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.stage {
            Stage::Working(_) => self.cancel.cancel(),
            _ => cx.close_window(window.id()),
        }
        cx.notify();
    }

    fn choices(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (pick, name) = (cx.weak_entity(), cx.weak_entity());
        let formats = self.formats.clone();
        let at = formats.iter().position(|f| *f == self.format).unwrap_or(0);
        let too_long = (!self.label_fits()).then(|| {
            text(tr!(
                "{format} names hold {limit} characters",
                format = self.format.label(),
                limit = self.format.label_limit()
            ))
            .text_size(theme.type_scale.footnote)
            .text_color(theme.text.danger)
        });
        v_flex()
            .gap(theme.spacing.sm)
            .child(text(self.named()).text_color(theme.text.secondary))
            .child(
                select("erase-format", formats.iter().map(|f| f.label()))
                    .label(tr!("File system"))
                    .selected(at)
                    .on_change(move |e: &SelectChanged, _, cx| {
                        if let Some(format) = formats.get(e.index).copied() {
                            let _ = pick.update(cx, |this, cx| this.set_format(format, cx));
                        }
                    }),
            )
            .child(
                text_field("erase-label")
                    .label(tr!("Name"))
                    .placeholder(tr!("Name"))
                    .text(self.label.clone())
                    .w_full()
                    .on_change(move |e: &TextChanged, _, cx| {
                        let _ = name.update(cx, |this, cx| this.set_label(e.text.clone(), cx));
                    }),
            )
            .children(too_long)
    }

    fn body(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        match &self.stage {
            Stage::Choose => self.choices(cx),
            Stage::Confirm => {
                let what = match &self.kind {
                    Kind::Format => tr!("Format it as {format}?", format = self.format.label()),
                    Kind::Image(image) => tr!("Write {image} over it?", image = ops::name_of(image)),
                };
                v_flex()
                    .gap(theme.spacing.sm)
                    .child(text(self.named()).id("erase-named").font_weight(FontWeight::SEMIBOLD))
                    .child(text(what))
                    .child(text(tr!("Everything on the drive is lost. This can\u{2019}t be undone.")))
            }
            Stage::Working(step) => {
                let (says, at) = match step {
                    Step::Unmounting => (tr!("Unmounting\u{2026}"), None),
                    Step::Working(at) if self.kind == Kind::Format => (tr!("Formatting\u{2026}"), *at),
                    Step::Working(at) => (tr!("Writing\u{2026}"), *at),
                    Step::Finishing => (tr!("Finishing. Keep the drive plugged in."), None),
                };
                v_flex().gap(theme.spacing.sm).child(text(says)).child(progress(at).id("erase-progress").label(says))
            }
            Stage::Ended(says, failed) => {
                v_flex().child(text(says.clone()).id("erase-outcome").text_color(if *failed {
                    theme.text.danger
                } else {
                    theme.text.primary
                }))
            }
        }
    }
}

impl Drop for EraseSheet {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for EraseSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = self.body(cx);
        let (stop, escape, go) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        let title = match self.kind {
            Kind::Format => tr!("Format Drive"),
            Kind::Image(_) => tr!("Write Disk Image"),
        };
        let close = if matches!(self.stage, Stage::Ended(..)) { tr!("Done") } else { tr!("Cancel") };
        let mut sheet = sheet_layout(title).child(body).footer(button("erase-cancel", close).on_click(
            move |_: &ClickEvent, window, cx| {
                let _ = stop.update(cx, |this, cx| this.stop(window, cx));
            },
        ));
        match self.stage {
            Stage::Choose => {
                sheet = sheet.footer(
                    button("erase-continue", tr!("Continue")).primary().disabled(!self.can_proceed()).on_click(
                        move |_: &ClickEvent, _, cx| {
                            let _ = go.update(cx, |this, cx| this.proceed(cx));
                        },
                    ),
                );
            }
            Stage::Confirm => {
                sheet = sheet.footer(button("erase-confirm", tr!("Erase")).destructive().on_click(
                    move |_: &ClickEvent, _, cx| {
                        let _ = go.update(cx, |this, cx| this.erase(cx));
                    },
                ));
            }
            Stage::Working(_) | Stage::Ended(..) => {}
        }
        div()
            .id("erase-sheet")
            .size_full()
            .on_action(move |_: &nd::actions::Cancel, window, cx| {
                let _ = escape.update(cx, |this, cx| this.stop(window, cx));
            })
            .child(sheet)
    }
}
