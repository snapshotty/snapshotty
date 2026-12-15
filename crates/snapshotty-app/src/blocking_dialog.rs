//! Modal choices requested from worker threads.
//!
//! Automation steps and AI calls run on worker threads but sometimes need an answer from the user.
//! The dialog is shown on the GTK main loop and the worker waits for the result.

use gtk4::glib;
use std::sync::mpsc;
use std::time::Duration;

/// Shows `options` as buttons plus a cancel button and returns the index of the chosen option.
///
/// Returns `None` when the user cancels, nobody answers within `timeout`, or when called on the main
/// thread (which would deadlock because the dialog could never be shown).
pub fn choose_blocking(
    message: &str,
    detail: &str,
    options: &[String],
    cancel_label: &str,
    timeout: Duration,
) -> Option<usize> {
    let context = glib::MainContext::default();
    if context.is_owner() || options.is_empty() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    let message = message.to_string();
    let detail = detail.to_string();
    let option_count = options.len();
    let mut buttons: Vec<String> = options.to_vec();
    buttons.push(cancel_label.to_string());
    context.invoke(move || {
        let dialog = gtk4::AlertDialog::builder()
            .modal(true)
            .message(message.as_str())
            .detail(detail.as_str())
            .buttons(buttons)
            .cancel_button(i32::try_from(option_count).unwrap_or(0))
            .default_button(i32::try_from(option_count).unwrap_or(0))
            .build();
        dialog.choose(
            gtk4::Window::NONE,
            gtk4::gio::Cancellable::NONE,
            move |res| {
                let picked = res
                    .ok()
                    .and_then(|i| usize::try_from(i).ok())
                    .filter(|i| *i < option_count);
                let _ = tx.send(picked);
            },
        );
    });
    rx.recv_timeout(timeout).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_to_block_the_main_thread_and_ignores_empty_choices() {
        let context = glib::MainContext::default();
        let Ok(_guard) = context.acquire() else {
            return;
        };
        let opts = vec!["Yes".to_string()];
        assert_eq!(
            choose_blocking("m", "d", &opts, "No", Duration::from_millis(50)),
            None
        );
        assert_eq!(
            choose_blocking("m", "d", &[], "No", Duration::from_millis(50)),
            None
        );
    }
}
