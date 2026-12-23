//! Presses of the mouse and the keyboard anywhere in a window. A menu that waits for what it
//! lists opens only if none came since the click that asked for it.

use nd::prelude::*;

/// How many presses and menus there have been, in every window.
#[derive(Default)]
struct Turn(u64);

/// The last press or menu so far.
pub fn turn(cx: &App) -> u64 {
    cx.try_global::<Turn>().map_or(0, |t| t.0)
}

/// Whatever still waits for an earlier turn is out of date.
pub fn take_turn(cx: &mut App) -> u64 {
    let turn = turn(cx) + 1;
    cx.set_global(Turn(turn));
    turn
}

pub fn init() {
    // nd-allow(cfg-target-os): only Linux looks apps up for a menu, and nd reports no presses.
    #[cfg(target_os = "linux")]
    watch::register();
    if crate::pump::live() {
        nd::system::on_event(&nd::system::system(), |event, cx| {
            if matches!(event, nd::system::SystemEvent::Deactivated) {
                take_turn(cx);
            }
        });
    }
}

/// Counts the presses in the window it is in. It draws nothing.
pub fn watch() -> Option<AnyElement> {
    // nd-allow(cfg-target-os): see `init`.
    #[cfg(target_os = "linux")]
    return Some(watch::element());
    #[cfg(not(target_os = "linux"))]
    None
}

// nd-allow(cfg-target-os): a widget of the GPUI backend, which draws the window on Linux.
#[cfg(target_os = "linux")]
mod watch {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use nd::core::NodeId;
    use nd_backend_gpui::custom::{self, CustomCx, CustomWidget};
    use nd_gpui::gpui::{self, AnyElement, DispatchPhase, IntoElement, MouseDownEvent, Styled, Subscription, Window};
    use nd_ui::NativeElement;

    /// A mouse button or a key went down in the window, before whatever takes it acts on it.
    struct Pressed;

    struct PressWatch;

    #[derive(Debug, PartialEq)]
    struct Props;

    pub fn element() -> nd::prelude::AnyElement {
        use nd::prelude::{IntoElement, Styled};
        let watch = NativeElement::new::<PressWatch>("press-watch", Props).absolute();
        let watch = watch.on(|_: &Pressed, _, cx| {
            super::take_turn(cx);
        });
        watch.into_any_element()
    }

    pub fn register() {
        custom::register::<PressWatch>(Watch::default());
    }

    #[derive(Default)]
    struct Watch {
        keys: Rc<RefCell<HashMap<NodeId, Subscription>>>,
    }

    impl CustomWidget for Watch {
        fn element(&self, cx: &CustomCx<'_>, _: &mut Window) -> AnyElement {
            let (node, emit, wake, keys) = (cx.node(), cx.emitter(), cx.waker(), self.keys.clone());
            let report = Rc::new(move |app: &mut gpui::App| {
                emit.emit(Pressed);
                wake(app);
            });
            let paint = move |_, (), window: &mut Window, app: &mut gpui::App| {
                let of_key = report.clone();
                keys.borrow_mut().entry(node).or_insert_with(|| {
                    let ours = window.window_handle().window_id();
                    app.intercept_keystrokes(move |_, window, app| {
                        if window.window_handle().window_id() == ours {
                            of_key(app);
                        }
                    })
                });
                window.on_mouse_event(move |_: &MouseDownEvent, phase, _, app| {
                    if phase == DispatchPhase::Capture {
                        report(app);
                    }
                });
            };
            gpui::canvas(|_, _, _| (), paint).absolute().size_0().into_any_element()
        }

        fn released(&self, node: NodeId) {
            self.keys.borrow_mut().remove(&node);
        }
    }
}
