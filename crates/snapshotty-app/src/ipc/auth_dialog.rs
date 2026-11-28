//! Interactive authorization modal for untrusted CLI callers connecting over the Unix socket.
//!
//! Enforces: No default `Return` button, Escape = Don't Allow, 25-second timeout -> NotAuthorized,
//! and optional "Always Allow" persistence into `prefs.cli_approved_callers`.

use crate::ipc::peer::CallerIdentity;
use crate::state::AppContext;
use chrono::Utc;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_config::{CliApprovedCaller, CliCallerDecision};
use snapshotty_proto::{CliError, CliErrorCode};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptDecision {
    AllowOnce,
    AlwaysAllow,
    Deny,
}

/// Checks stored authorization for `identity`; if undecided, prompts the user on the GTK4 main loop.
pub fn authorize_cli_caller(
    ctx: &Arc<AppContext>,
    identity: &CallerIdentity,
    method: &str,
) -> Result<(), CliError> {
    if !ctx.prefs().general.cli_enabled {
        return Err(CliError::new(
            CliErrorCode::Disabled,
            "Snapshotty CLI access is disabled in Preferences -> Command Line",
        )
        .with_hint("Enable Command Line Access in Snapshotty Preferences"));
    }

    // Check stored decision first.
    {
        let prefs = ctx.prefs();
        if let Some(existing) = prefs.cli_approved_callers.iter().find(|c| {
            c.key == identity.key || (!identity.path.is_empty() && c.path == identity.path)
        }) {
            return match existing.decision {
                CliCallerDecision::Allow => {
                    let key = existing.key.clone();
                    ctx.update_preferences(|p| {
                        if let Some(entry) =
                            p.cli_approved_callers.iter_mut().find(|c| c.key == key)
                        {
                            entry.last_used_at = Utc::now();
                        }
                    });
                    Ok(())
                }
                CliCallerDecision::Deny => Err(CliError::new(
                    CliErrorCode::NotAuthorized,
                    format!(
                        "{} is denied access to Snapshotty CLI",
                        identity.display_name
                    ),
                )
                .with_hint("Update Command Line permissions in Snapshotty Preferences")),
            };
        }
    }

    // Prompt on the GTK main loop with a 25s timeout.
    let (tx, rx) = mpsc::channel();
    let id_clone = identity.clone();
    let method_str = method.to_string();
    glib::MainContext::default().invoke(move || {
        show_auth_dialog(&id_clone, &method_str, tx);
    });

    let decision = rx
        .recv_timeout(Duration::from_secs(26))
        .unwrap_or(PromptDecision::Deny);

    match decision {
        PromptDecision::AllowOnce => Ok(()),
        PromptDecision::AlwaysAllow => {
            let now = Utc::now();
            let entry = CliApprovedCaller {
                key: identity.key.clone(),
                display_name: identity.display_name.clone(),
                app_id: identity.app_id.clone(),
                path: identity.path.clone(),
                decision: CliCallerDecision::Allow,
                created_at: now,
                last_used_at: now,
            };
            ctx.update_preferences(|p| {
                p.cli_approved_callers.retain(|c| c.key != entry.key);
                p.cli_approved_callers.push(entry);
            });
            Ok(())
        }
        PromptDecision::Deny => Err(CliError::new(
            CliErrorCode::NotAuthorized,
            format!(
                "Authorization denied or timed out for {}",
                identity.display_name
            ),
        )),
    }
}

fn show_auth_dialog(identity: &CallerIdentity, method: &str, tx: mpsc::Sender<PromptDecision>) {
    let win = gtk4::Window::builder()
        .title("Allow Snapshotty Command Line Access?")
        .default_width(440)
        .resizable(false)
        .modal(true)
        .build();
    win.add_css_class("snapshotty-window");
    // Security rule: never make Return/Enter default-activate an authorization decision.
    win.set_default_widget(gtk4::Widget::NONE);

    let card = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
    card.add_css_class("snapshotty-glass-panel");
    card.set_margin_top(18);
    card.set_margin_bottom(18);
    card.set_margin_start(20);
    card.set_margin_end(20);

    let title = gtk4::Label::builder()
        .label(format!(
            "“{}” wants to use Snapshotty",
            identity.display_name
        ))
        .xalign(0.0)
        .wrap(true)
        .css_classes(["title-3"])
        .build();
    let detail_text = if identity.path.is_empty() {
        format!("Requested action: {method}\nPID: {}", identity.pid)
    } else {
        format!(
            "Requested action: {method}\nExecutable: {}\nPID: {}",
            identity.path, identity.pid
        )
    };
    let detail = gtk4::Label::builder()
        .label(detail_text)
        .xalign(0.0)
        .wrap(true)
        .css_classes(["snapshotty-muted"])
        .build();

    let countdown_lbl = gtk4::Label::builder()
        .label("Automatically denies in 25s")
        .xalign(0.0)
        .css_classes(["snapshotty-muted"])
        .build();

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);

    let deny_btn = gtk4::Button::with_label("Don't Allow");
    deny_btn.add_css_class("snapshotty-pill");
    let once_btn = gtk4::Button::with_label("Allow Once");
    once_btn.add_css_class("snapshotty-pill");
    let always_btn = gtk4::Button::with_label("Always Allow");
    always_btn.add_css_class("snapshotty-pill-primary");

    buttons.append(&deny_btn);
    buttons.append(&once_btn);
    buttons.append(&always_btn);

    card.append(&title);
    card.append(&detail);
    card.append(&countdown_lbl);
    card.append(&buttons);
    win.set_child(Some(&card));

    let tx_slot = Rc::new(std::cell::RefCell::new(Some(tx)));
    let finish = {
        let tx_slot = tx_slot.clone();
        let win = win.clone();
        move |decision: PromptDecision| {
            if let Some(sender) = tx_slot.borrow_mut().take() {
                let _ = sender.send(decision);
            }
            win.close();
        }
    };

    {
        let f = finish.clone();
        deny_btn.connect_clicked(move |_| f(PromptDecision::Deny));
    }
    {
        let f = finish.clone();
        once_btn.connect_clicked(move |_| f(PromptDecision::AllowOnce));
    }
    {
        let f = finish.clone();
        always_btn.connect_clicked(move |_| f(PromptDecision::AlwaysAllow));
    }
    {
        let f = finish.clone();
        let key = gtk4::EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gdk::Key::Escape {
                f(PromptDecision::Deny);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(key);
    }
    {
        let tx_slot = tx_slot.clone();
        win.connect_close_request(move |_| {
            if let Some(sender) = tx_slot.borrow_mut().take() {
                let _ = sender.send(PromptDecision::Deny);
            }
            glib::Propagation::Proceed
        });
    }

    let remaining = Rc::new(Cell::new(25u32));
    {
        let f = finish.clone();
        let lbl = countdown_lbl.clone();
        let tx_slot = tx_slot.clone();
        glib::timeout_add_local(Duration::from_secs(1), move || {
            if tx_slot.borrow().is_none() {
                return glib::ControlFlow::Break;
            }
            let next = remaining.get().saturating_sub(1);
            remaining.set(next);
            if next == 0 {
                f(PromptDecision::Deny);
                glib::ControlFlow::Break
            } else {
                lbl.set_label(&format!("Automatically denies in {next}s"));
                glib::ControlFlow::Continue
            }
        });
    }

    win.present();
}
