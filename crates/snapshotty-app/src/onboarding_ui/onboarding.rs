//! First-run Snapshotty Welcome & Setup Wizard: hero branding artwork, welcome audio synth,
//! export location, GNOME Shell extension bridge setup, and quick-start shortcuts.

use crate::preferences_ui::sys_integration::{
    extension_installed, install_and_enable_extension, install_cli_link, is_gnome,
};
use crate::preferences_ui::ui_kit::{asset_path, choose_folder, pill_button, primary_button};
use crate::state::AppContext;
use gtk4::prelude::*;
use std::sync::Arc;

pub fn present_onboarding(app: &gtk4::Application, ctx: Arc<AppContext>, force: bool) {
    if !force && ctx.prefs().general.onboarding_completed {
        return;
    }

    ctx.play_sound("welcome");

    let win = gtk4::Window::builder()
        .application(app)
        .title("Welcome to Snapshotty")
        .default_width(680)
        .default_height(560)
        .resizable(false)
        .build();
    win.add_css_class("snapshotty-panel");

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 14);
    root.set_margin_top(20);
    root.set_margin_bottom(20);
    root.set_margin_start(24);
    root.set_margin_end(24);

    if let Some(hero_path) = asset_path("branding/snapshotty-hero.png") {
        let hero = gtk4::Picture::for_filename(&hero_path);
        hero.set_can_shrink(true);
        hero.set_size_request(620, 190);
        hero.add_css_class("snapshotty-hero-banner");
        root.append(&hero);
    }

    let head = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
    if let Some(icon_path) = asset_path("branding/snapshotty-icon-master.png") {
        let logo = gtk4::Image::from_file(&icon_path);
        logo.set_pixel_size(56);
        head.append(&logo);
    }
    let title_box = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    let title = gtk4::Label::new(Some("Welcome to Snapshotty"));
    title.add_css_class("snapshotty-title");
    title.set_xalign(0.0);
    let sub = gtk4::Label::new(Some(
        "Native Linux screenshots, scrolling capture, annotations, video/GIF studio & visual automations.",
    ));
    sub.add_css_class("snapshotty-muted");
    sub.set_xalign(0.0);
    sub.set_wrap(true);
    title_box.append(&title);
    title_box.append(&sub);
    head.append(&title_box);
    root.append(&head);

    // Quick setup cards
    let setup_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    setup_box.add_css_class("snapshotty-card");
    setup_box.set_margin_top(4);
    setup_box.set_margin_bottom(4);
    setup_box.set_margin_start(8);
    setup_box.set_margin_end(8);

    // 1. Export directory
    let exp_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let exp_lbl = gtk4::Label::new(Some(&format!(
        "Export folder: {}",
        ctx.paths.default_export_dir().display()
    )));
    exp_lbl.set_hexpand(true);
    exp_lbl.set_xalign(0.0);
    let exp_btn = pill_button("Choose Folder…");
    {
        let w = win.clone();
        let c = ctx.clone();
        let lbl = exp_lbl.clone();
        exp_btn.connect_clicked(move |_| {
            let c2 = c.clone();
            let l2 = lbl.clone();
            choose_folder(Some(&w), "Choose Export Folder", move |p| {
                let s = p.to_string_lossy().into_owned();
                c2.update_preferences(|prefs| prefs.general.export_location = s.clone());
                l2.set_text(&format!("Export folder: {s}"));
            });
        });
    }
    exp_row.append(&exp_lbl);
    exp_row.append(&exp_btn);
    setup_box.append(&exp_row);

    // 2. GNOME Extension + CLI setup
    let sys_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let status_lbl = gtk4::Label::new(Some(if is_gnome() {
        if extension_installed() {
            "GNOME Shell integration is installed."
        } else {
            "Install GNOME Shell bridge for accurate window capture & hotkeys."
        }
    } else {
        "Wayland & Portal integration ready."
    }));
    status_lbl.set_hexpand(true);
    status_lbl.set_xalign(0.0);
    let cli_btn = pill_button("Install CLI & Extension");
    {
        let lbl = status_lbl.clone();
        cli_btn.connect_clicked(move |b| {
            let (text, all_ok) = integration_report(
                install_cli_link()
                    .map(|p| p.display().to_string())
                    .map_err(|e| e.to_string()),
                is_gnome().then(|| {
                    install_and_enable_extension()
                        .map(|o| o.message)
                        .map_err(|e| e.to_string())
                }),
            );
            lbl.set_text(&text);
            lbl.set_wrap(true);
            if all_ok {
                lbl.remove_css_class("error");
                b.set_sensitive(false);
            } else {
                lbl.add_css_class("error");
                b.set_label("Try Again");
            }
        });
    }
    sys_row.append(&status_lbl);
    sys_row.append(&cli_btn);
    setup_box.append(&sys_row);

    // 3. Update checks (they contact GitHub, so they start off and the user decides here)
    let upd_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let upd_lbl = gtk4::Label::new(Some(
        "Check for new versions once a day (contacts GitHub, nothing else is sent)",
    ));
    upd_lbl.set_hexpand(true);
    upd_lbl.set_xalign(0.0);
    upd_lbl.set_wrap(true);
    let upd_sw = gtk4::Switch::builder()
        .active(ctx.prefs().updates.check_for_updates)
        .valign(gtk4::Align::Center)
        .build();
    {
        let c = ctx.clone();
        upd_sw.connect_state_set(move |_, on| {
            c.update_preferences(|p| p.updates.check_for_updates = on);
            gtk4::glib::Propagation::Proceed
        });
    }
    upd_row.append(&upd_lbl);
    upd_row.append(&upd_sw);
    setup_box.append(&upd_row);

    root.append(&setup_box);

    let footer = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    footer.set_halign(gtk4::Align::End);
    let done_btn = primary_button("Get Started");
    {
        let c = ctx.clone();
        let w = win.clone();
        done_btn.connect_clicked(move |_| {
            c.update_preferences(|p| p.general.onboarding_completed = true);
            w.close();
        });
    }
    footer.append(&done_btn);
    root.append(&footer);

    win.set_child(Some(&root));
    win.present();
}

/// Builds the status text for "Install CLI & Extension" from the result of each step.
/// `extension` is `None` outside GNOME. Returns the text and whether every step worked.
fn integration_report(
    cli: Result<String, String>,
    extension: Option<Result<String, String>>,
) -> (String, bool) {
    let mut lines = Vec::new();
    let mut all_ok = true;
    match cli {
        Ok(path) => lines.push(format!("Command line tool linked at {path}.")),
        Err(e) => {
            all_ok = false;
            lines.push(format!("Command line tool was not installed: {e}"));
        }
    }
    match extension {
        Some(Ok(message)) => lines.push(message),
        Some(Err(e)) => {
            all_ok = false;
            lines.push(format!("GNOME Shell extension was not installed: {e}"));
        }
        None => {}
    }
    (lines.join("\n"), all_ok)
}

#[cfg(test)]
mod tests {
    use super::integration_report;

    #[test]
    fn success_reports_every_step_and_the_logout_hint() {
        let (text, ok) = integration_report(
            Ok("/home/u/.local/bin/snapshotty".into()),
            Some(Ok("Extension installed. Log out and back in once.".into())),
        );
        assert!(ok);
        assert!(text.contains("/home/u/.local/bin/snapshotty"));
        assert!(text.contains("Log out and back in"));
    }

    #[test]
    fn a_failed_step_is_reported_not_hidden() {
        let (text, ok) = integration_report(Err("permission denied".into()), Some(Ok("ok".into())));
        assert!(!ok);
        assert!(text.contains("not installed: permission denied"));
        let (text, ok) = integration_report(Ok("/x".into()), Some(Err("files missing".into())));
        assert!(!ok);
        assert!(text.contains("extension was not installed: files missing"));
    }

    #[test]
    fn outside_gnome_only_the_cli_is_reported() {
        let (text, ok) = integration_report(Ok("/x".into()), None);
        assert!(ok);
        assert!(!text.contains("extension"));
    }
}
