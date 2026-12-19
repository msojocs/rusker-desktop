//! Application-wide operation feedback. Defer delivery so callers can use
//! this from ordinary entity updates as well as window event handlers.

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    component::{
        button::{Button, ButtonVariants as _},
        notification::{Notification, NotificationDelivery},
        IconName, Sizable as _, WindowExt as _,
    },
    Anchor, ClipboardItem, Context,
};

use super::RuskerApp;

impl RuskerApp {
    pub(super) fn notify_error(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        self.push_notification(
            with_copy(Notification::error(message.clone()), message).autohide(false),
            cx,
        );
    }

    pub(super) fn notify_success(&self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        // An action turns autohide off; success messages still go away.
        self.push_notification(
            with_copy(Notification::success(message.clone()), message).autohide(true),
            cx,
        );
    }

    fn push_notification(&self, notification: Notification, cx: &mut Context<Self>) {
        let window = self.window_handle;
        cx.defer(move |cx| {
            _ = window.update(cx, |_, window, cx| {
                window.push_notification(
                    notification
                        .placement(Anchor::BottomRight)
                        .delivery(NotificationDelivery::InApp),
                    cx,
                );
            });
        });
    }
}

/// Adds a button that copies `text` (the message, e.g. an error to paste
/// into an issue); it turns into a check mark once copied. Note that an
/// action turns autohide off.
pub(super) fn with_copy(notification: Notification, text: String) -> Notification {
    let copied = Rc::new(Cell::new(false));
    notification.action(move |_, _, cx| {
        let (text, copied_flag) = (text.clone(), copied.clone());
        Button::new("copy-notification")
            .ghost()
            .xsmall()
            .icon(if copied.get() {
                IconName::Check
            } else {
                IconName::Copy
            })
            .tooltip(t!("app.copy").into_owned())
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                copied_flag.set(true);
                cx.notify();
            }))
    })
}
