//! The passphrase sheet of an encrypted drive. The passphrase lives in the field until Unlock
//! takes it, goes to UDisks2 and is kept nowhere.

use std::path::PathBuf;
use trove_i18n::tr;

use nd::core::WindowId;
use nd::prelude::*;

use crate::ops;

const FIELD: &str = "unlock-passphrase";

pub struct UnlockSheet {
    parent: WindowId,
    block: String,
    name: String,
    passphrase: SharedString,
    busy: bool,
    error: Option<String>,
}

pub fn open(cx: &mut App, parent: WindowId, block: String, name: String) -> WindowHandle<UnlockSheet> {
    let options = WindowOptions::main("main.unlock")
        .title(tr!("Unlock {name}", name = name))
        .kind(WindowKind::Sheet { parent })
        .size(size(px(420.), px(220.)));
    let sheet = cx.open_window(options, move |_, cx| {
        cx.new(|_| UnlockSheet { parent, block, name, passphrase: SharedString::default(), busy: false, error: None })
    });
    super::focus(sheet.id(), FIELD);
    sheet
}

/// The sheet over a demo window, for the appearance audit.
pub fn open_demo(cx: &mut App) -> WindowId {
    let parent = crate::open_demo(cx);
    open(cx, parent.id(), "demo".to_owned(), "Backup".to_owned()).id()
}

impl UnlockSheet {
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn set_passphrase(&mut self, passphrase: SharedString, cx: &mut Context<Self>) {
        self.passphrase = passphrase;
        cx.notify();
    }

    pub fn unlock(&mut self, window: WindowId, cx: &mut Context<Self>) {
        let Some(disks) = super::services(cx).disks else { return };
        if self.busy || self.passphrase.is_empty() {
            return;
        }
        let passphrase = std::mem::take(&mut self.passphrase);
        (self.busy, self.error) = (true, None);
        cx.notify();
        let block = self.block.clone();
        ops::background(
            cx.weak_entity(),
            move || -> Result<PathBuf, String> {
                let opened = disks.unlock(&block, &passphrase)?;
                disks.mount(&opened)
            },
            move |this: &mut Self, result, cx| {
                this.busy = false;
                super::shared(cx).update(cx, |d, cx| d.reload(cx));
                match result {
                    Ok(dir) => {
                        cx.close_window(window);
                        super::show(cx, this.parent, dir);
                    }
                    Err(why) => this.error = Some(why),
                }
                cx.notify();
            },
        );
    }
}

impl Render for UnlockSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (change, submit, press) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        let field = secure_field(FIELD)
            .label(tr!("Passphrase"))
            .placeholder(tr!("Passphrase"))
            .text(self.passphrase.clone())
            .w_full()
            .on_change(move |e: &TextChanged, _, cx| {
                let _ = change.update(cx, |this, cx| this.set_passphrase(e.text.clone(), cx));
            })
            .on_submit(move |_: &TextSubmitted, window, cx| {
                let id = window.id();
                let _ = submit.update(cx, |this, cx| this.unlock(id, cx));
            });
        let note = self
            .error
            .clone()
            .map(|why| text(why).id("unlock-error").text_size(theme.type_scale.footnote).text_color(theme.text.danger));
        let body = sheet_layout(tr!("\u{201c}{name}\u{201d} is encrypted", name = self.name))
            .child(v_flex().gap(theme.spacing.sm).child(field).children(note))
            .footer(
                button("unlock-cancel", tr!("Cancel"))
                    .on_click(|_: &ClickEvent, window, cx| cx.close_window(window.id())),
            )
            .footer(
                button("unlock-ok", tr!("Unlock"))
                    .primary()
                    .disabled(self.busy || self.passphrase.is_empty())
                    .on_click(move |_: &ClickEvent, window, cx| {
                        let id = window.id();
                        let _ = press.update(cx, |this, cx| this.unlock(id, cx));
                    }),
            );
        div()
            .id("unlock-sheet")
            .size_full()
            .on_action(|_: &nd::actions::Cancel, window, cx| cx.close_window(window.id()))
            .child(body)
    }
}
