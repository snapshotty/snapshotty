//! Unclean-termination crash recovery & problem report dialog.

use crate::preferences_ui::ui_kit::{pill_button, primary_button};
use crate::state::AppContext;
use gtk4::prelude::*;
use snapshotty_core::ProblemReportArchive;
use std::sync::Arc;

pub fn present_crash_report_if_needed(app: &gtk4::Application, ctx: Arc<AppContext>) {
    if !ctx.did_previous_session_crash {
        return;
    }

    let win = gtk4::Window::builder()
        .application(app)
        .title("Snapshotty Recovered from Unexpected Shutdown")
        .default_width(480)
        .resizable(false)
        .build();
    win.add_css_class("snapshotty-panel");

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    root.set_margin_top(20);
    root.set_margin_bottom(20);
    root.set_margin_start(22);
    root.set_margin_end(22);

    let title = gtk4::Label::new(Some("Previous Session Interrupted"));
    title.add_css_class("snapshotty-title");
    title.set_xalign(0.0);
    let body = gtk4::Label::new(Some(
        "Snapshotty exited unexpectedly during its previous run. Export a diagnostics zip archive if you'd like to attach logs to https://github.com/snapshotty/snapshotty/issues.",
    ));
    body.set_wrap(true);
    body.set_xalign(0.0);

    let status = gtk4::Label::new(None);
    status.add_css_class("snapshotty-muted");
    status.set_xalign(0.0);

    let btns = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    btns.set_halign(gtk4::Align::End);
    let export_btn = pill_button("Export Diagnostics ZIP");
    let dismiss_btn = primary_button("Dismiss");

    {
        let c = ctx.clone();
        let st = status.clone();
        export_btn.connect_clicked(move |_| {
            let out_dir = c.paths.default_export_dir();
            match ProblemReportArchive::make_archive(&c.logger, &out_dir, &c.app_version) {
                Ok(zip) => st.set_text(&format!("Saved diagnostics archive: {}", zip.display())),
                Err(e) => st.set_text(&format!("Export failed: {e}")),
            }
        });
    }
    {
        let w = win.clone();
        dismiss_btn.connect_clicked(move |_| w.close());
    }

    btns.append(&export_btn);
    btns.append(&dismiss_btn);

    root.append(&title);
    root.append(&body);
    root.append(&status);
    root.append(&btns);
    win.set_child(Some(&root));
    win.present();
}
