//! What's New dialog highlighting major Snapshotty capabilities.

use crate::preferences_ui::ui_kit::{asset_path, primary_button};
use crate::state::AppContext;
use gtk4::prelude::*;
use std::sync::Arc;

pub fn present_whats_new(app: &gtk4::Application, ctx: Arc<AppContext>) {
    let win = gtk4::Window::builder()
        .application(app)
        .title(format!("What's New in Snapshotty {}", ctx.app_version))
        .default_width(560)
        .default_height(460)
        .resizable(false)
        .build();
    win.add_css_class("snapshotty-panel");

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    root.set_margin_top(20);
    root.set_margin_bottom(20);
    root.set_margin_start(22);
    root.set_margin_end(22);

    if let Some(icon_path) = asset_path("branding/snapshotty-icon-master.png") {
        let img = gtk4::Image::from_file(&icon_path);
        img.set_pixel_size(48);
        root.append(&img);
    }

    let heading = gtk4::Label::new(Some(&format!("Snapshotty {}", ctx.app_version)));
    heading.add_css_class("snapshotty-title");
    heading.set_xalign(0.0);
    root.append(&heading);

    for (feat, desc) in [
        (
            "Annotation Studio & 3D Mockups",
            "Full vector annotations, OCR auto-redaction, blurred wallpapers, and device perspective frames.",
        ),
        (
            "Non-Destructive Video & GIF Studio",
            "Multi-clip timeline, follow-mouse smart auto-zoom, shutter motion blur, camera PiP & Whisper/energy captions.",
        ),
        (
            "Visual Node Automations & MCP",
            "Trigger → Capture → OCR/AI → Upload workflows controllable via visual graph canvas, snapshotty:// URLs, CLI, and MCP.",
        ),
        (
            "Wayland-Native Capture Suite",
            "Area/window snap, Smart Element inspection, Scrolling Capture stitching, Screen Ruler, and Color Picker.",
        ),
    ] {
        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        card.add_css_class("snapshotty-card");
        card.set_margin_top(4);
        card.set_margin_bottom(4);
        let t = gtk4::Label::new(Some(feat));
        t.add_css_class("snapshotty-section-heading");
        t.set_xalign(0.0);
        let d = gtk4::Label::new(Some(desc));
        d.add_css_class("snapshotty-muted");
        d.set_xalign(0.0);
        d.set_wrap(true);
        card.append(&t);
        card.append(&d);
        root.append(&card);
    }

    let ok = primary_button("Continue");
    ok.set_halign(gtk4::Align::End);
    let w = win.clone();
    ok.connect_clicked(move |_| w.close());
    root.append(&ok);

    win.set_child(Some(&root));
    win.present();
}
