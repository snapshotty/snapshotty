use cairo;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_core::{LiquidGlassEmphasis, LiquidGlassTokens, Radius, Rect};
use std::path::PathBuf;

thread_local! {
    static GLASS_PROVIDER: std::cell::RefCell<Option<gtk4::CssProvider>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs the global 4-layer Liquid Glass GTK4 stylesheet across the display. Calling it again
/// (the theme or the "Liquid Glass surfaces" setting changed) replaces the previous stylesheet.
pub fn install_liquid_glass_css(dark_mode: bool, glass: bool) {
    let css = build_liquid_glass_css(dark_mode, glass);
    GLASS_PROVIDER.with(|slot| {
        let mut slot = slot.borrow_mut();
        let provider = slot.get_or_insert_with(|| {
            let provider = gtk4::CssProvider::new();
            if let Some(display) = gdk::Display::default() {
                gtk4::style_context_add_provider_for_display(
                    &display,
                    &provider,
                    gtk4::STYLE_PROVIDER_PRIORITY_USER,
                );
            }
            provider
        });
        provider.load_from_data(&css);
    });
}

/// `rgba(r, g, b, a)` with the alpha forced to 1: the same colour as a solid surface.
fn opaque(color: &str) -> String {
    match color.rsplit_once(',') {
        Some((head, _)) if color.starts_with("rgba(") => format!("{head}, 1.0)"),
        _ => color.to_string(),
    }
}

pub fn build_liquid_glass_css(dark_mode: bool, glass: bool) -> String {
    let (bg_win, bg_card, bg_glass, bg_sidebar, ink_primary, ink_muted, hairline, rim_hi) =
        if dark_mode {
            (
                "rgba(18, 20, 26, 0.88)",
                "rgba(28, 31, 40, 0.72)",
                "rgba(15, 17, 24, 0.90)",
                "rgba(22, 24, 32, 0.82)",
                "rgba(255, 255, 255, 0.95)",
                "rgba(255, 255, 255, 0.62)",
                "rgba(255, 255, 255, 0.14)",
                "rgba(255, 255, 255, 0.26)",
            )
        } else {
            (
                "rgba(246, 247, 251, 0.92)",
                "rgba(255, 255, 255, 0.78)",
                "rgba(250, 251, 255, 0.92)",
                "rgba(238, 240, 246, 0.88)",
                "rgba(18, 18, 23, 0.94)",
                "rgba(36, 38, 46, 0.62)",
                "rgba(0, 0, 0, 0.10)",
                "rgba(255, 255, 255, 0.68)",
            )
        };
    // Without "Liquid Glass" the surfaces are solid: same colours, no translucency.
    let (bg_win, bg_card, bg_glass, bg_sidebar) = if glass {
        (
            bg_win.to_string(),
            bg_card.to_string(),
            bg_glass.to_string(),
            bg_sidebar.to_string(),
        )
    } else {
        (
            opaque(bg_win),
            opaque(bg_card),
            opaque(bg_glass),
            opaque(bg_sidebar),
        )
    };

    format!(
        r#"
        window.snapshotty-window,
        window.snapshotty-panel {{
            background-color: {bg_win};
            color: {ink_primary};
            font-family: "Inter", "Adwaita Sans", system-ui, sans-serif;
        }}
        window.snapshotty-transparent,
        window.snapshotty-transparent.background,
        window.snapshotty-transparent.csd,
        window.snapshotty-transparent.maximized,
        window.snapshotty-transparent.solid-csd,
        window.snapshotty-overlay-hud,
        window.snapshotty-overlay-hud.background,
        window.snapshotty-overlay-hud.csd,
        window.snapshotty-overlay-surface,
        window.snapshotty-overlay-surface.background,
        window.snapshotty-overlay-surface.csd,
        window.snapshotty-overlay-surface.maximized {{
            background-color: transparent;
            background-image: none;
            box-shadow: none;
            border: none;
            color: {ink_primary};
            font-family: "Inter", "Adwaita Sans", system-ui, sans-serif;
        }}
        .snapshotty-glass {{
            background-color: {bg_glass};
            background-image: linear-gradient(135deg, rgba(255,255,255,0.12), rgba(255,255,255,0.02));
            border: 1px solid {rim_hi};
            border-radius: 999px;
            padding: 6px 12px;
            box-shadow: 0 12px 32px rgba(0, 0, 0, 0.44);
            color: {ink_primary};
        }}
        .snapshotty-glass-panel {{
            background-color: {bg_card};
            background-image: linear-gradient(135deg, rgba(255,255,255,0.10), rgba(255,255,255,0.02));
            border: 1px solid {hairline};
            border-radius: 20px;
            box-shadow: 0 12px 32px rgba(0, 0, 0, 0.34);
            color: {ink_primary};
        }}
        .snapshotty-title {{
            font-size: 16px;
            font-weight: 700;
            color: {ink_primary};
        }}
        .snapshotty-hud-title {{
            font-size: 13px;
            font-weight: 700;
            color: {ink_primary};
        }}
        .snapshotty-hud-body {{
            font-size: 12px;
            color: {ink_muted};
        }}
        .snapshotty-countdown-digit {{
            font-size: 56px;
            font-weight: 800;
            color: {ink_primary};
        }}
        .snapshotty-status-ok {{
            color: #22C55E;
            font-weight: 800;
        }}
        .snapshotty-status-err {{
            color: #EF4444;
            font-weight: 800;
        }}
        .snapshotty-toast {{
            background-color: {bg_card};
            border: 1px solid {hairline};
            border-radius: 14px;
            padding: 8px 14px;
            color: {ink_primary};
        }}
        .snapshotty-toast-error {{
            border-color: rgba(239, 68, 68, 0.55);
        }}
        .snapshotty-glass-card {{
            background-color: {bg_card};
            background-image: linear-gradient(135deg, rgba(255,255,255,0.11), rgba(255,255,255,0.02));
            border: 1px solid {hairline};
            border-radius: 14px;
            box-shadow: 0 6px 20px rgba(0, 0, 0, 0.26);
        }}
        .snapshotty-sidebar {{
            background-color: {bg_sidebar};
            border-right: 1px solid {hairline};
        }}
        .snapshotty-toolbar {{
            background-color: {bg_sidebar};
            border-bottom: 1px solid {hairline};
            padding: 6px 10px;
        }}
        .snapshotty-bottombar {{
            background-color: {bg_sidebar};
            border-top: 1px solid {hairline};
            padding: 6px 12px;
        }}
        button.snapshotty-pill {{
            border-radius: 999px;
            padding: 5px 14px;
            background-color: rgba(128, 134, 150, 0.16);
            background-image: linear-gradient(135deg, rgba(255,255,255,0.12), rgba(255,255,255,0.02));
            border: 1px solid {hairline};
            color: {ink_primary};
            font-weight: 600;
            transition: background-color 140ms ease, border-color 140ms ease, transform 120ms ease;
        }}
        button.snapshotty-pill:hover {{
            background-color: rgba(128, 134, 150, 0.26);
            border-color: {rim_hi};
        }}
        button.snapshotty-pill-primary {{
            border-radius: 999px;
            padding: 5px 16px;
            background-color: #4F46E5;
            background-image: linear-gradient(135deg, #6366F1, #4F46E5);
            border: 1px solid rgba(255, 255, 255, 0.28);
            color: #FFFFFF;
            font-weight: 600;
        }}
        button.snapshotty-pill-primary:hover {{
            background-image: linear-gradient(135deg, #818CF8, #4F46E5);
        }}
        button.snapshotty-pill-destructive {{
            border-radius: 999px;
            padding: 5px 14px;
            background-color: rgba(239, 68, 68, 0.20);
            border: 1px solid rgba(239, 68, 68, 0.45);
            color: #FCA5A5;
            font-weight: 600;
        }}
        button.snapshotty-pill-destructive:hover {{
            background-color: rgba(239, 68, 68, 0.34);
        }}
        button.snapshotty-squircle {{
            border-radius: 10px;
            min-width: 28px;
            min-height: 28px;
            padding: 4px;
            background: transparent;
            border: 1px solid transparent;
            color: {ink_primary};
        }}
        button.snapshotty-squircle:hover, button.snapshotty-squircle.active {{
            background-color: rgba(128, 134, 150, 0.22);
            border-color: {hairline};
        }}
        button.snapshotty-circle-overlay {{
            border-radius: 999px;
            min-width: 28px;
            min-height: 28px;
            padding: 4px;
            background-color: rgba(12, 14, 20, 0.56);
            border: 1px solid rgba(255, 255, 255, 0.22);
            color: #FFFFFF;
        }}
        button.snapshotty-circle-overlay:hover {{
            background-color: rgba(12, 14, 20, 0.74);
            border-color: rgba(255, 255, 255, 0.38);
        }}
        .snapshotty-muted {{
            color: {ink_muted};
            font-size: 12px;
        }}
        .snapshotty-keycap {{
            border-radius: 6px;
            padding: 1px 6px;
            background-color: rgba(128, 134, 150, 0.20);
            border: 1px solid {hairline};
            font-family: "JetBrains Mono", monospace;
            font-size: 11px;
        }}
        .snapshotty-highlight-row {{
            background-color: rgba(99, 102, 241, 0.24);
            border-radius: 10px;
        }}
        "#
    )
}

/// Draws the 4-layer optical Liquid Glass surface onto a Cairo context.
pub fn draw_liquid_glass_surface(
    cr: &cairo::Context,
    rect: Rect,
    corner_radius: f64,
    dark_mode: bool,
    emphasis: LiquidGlassEmphasis,
    hovered: bool,
) {
    rounded_rect_path(cr, rect.x, rect.y, rect.width, rect.height, corner_radius);

    // Layer 1: Adaptive substrate
    let sub_op = LiquidGlassTokens::substrate_opacity(emphasis, hovered, false);
    let sub = LiquidGlassTokens::substrate_fill(dark_mode, sub_op);
    cr.set_source_rgba(
        sub.r,
        sub.g,
        sub.b,
        sub.a.max(if dark_mode { 0.72 } else { 0.84 }),
    );
    let _ = cr.fill_preserve();

    // Layer 2: Diagonal optical sheen
    let sheen = cairo::LinearGradient::new(rect.x, rect.y, rect.max_x(), rect.max_y());
    sheen.add_color_stop_rgba(0.0, 1.0, 1.0, 1.0, if hovered { 0.14 } else { 0.09 });
    sheen.add_color_stop_rgba(1.0, 1.0, 1.0, 1.0, 0.02);
    let _ = cr.set_source(&sheen);
    let _ = cr.fill();

    // Layer 3: Leading & trailing radial caustic blooms
    let lead = cairo::RadialGradient::new(
        rect.x + 12.0,
        rect.y + rect.height * 0.5,
        2.0,
        rect.x + 12.0,
        rect.y + rect.height * 0.5,
        30.0,
    );
    lead.add_color_stop_rgba(0.0, 1.0, 1.0, 1.0, if hovered { 0.22 } else { 0.12 });
    lead.add_color_stop_rgba(1.0, 1.0, 1.0, 1.0, 0.0);
    rounded_rect_path(cr, rect.x, rect.y, rect.width, rect.height, corner_radius);
    let _ = cr.set_source(&lead);
    let _ = cr.fill();

    // Layer 4: Specular hairline border
    let inset = 0.5;
    rounded_rect_path(
        cr,
        rect.x + inset,
        rect.y + inset,
        (rect.width - 1.0).max(1.0),
        (rect.height - 1.0).max(1.0),
        (corner_radius - inset).max(1.0),
    );
    let (h0, h1) = LiquidGlassTokens::hairline_gradient(hovered);
    let border = cairo::LinearGradient::new(rect.x, rect.y, rect.max_x(), rect.max_y());
    border.add_color_stop_rgba(0.0, h0.r, h0.g, h0.b, h0.a);
    border.add_color_stop_rgba(1.0, h1.r, h1.g, h1.b, h1.a);
    let _ = cr.set_source(&border);
    cr.set_line_width(LiquidGlassTokens::RIM_WIDTH);
    let _ = cr.stroke();
}

pub fn rounded_rect_path(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let deg = std::f64::consts::PI / 180.0;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -90.0 * deg, 0.0 * deg);
    cr.arc(x + w - r, y + h - r, r, 0.0 * deg, 90.0 * deg);
    cr.arc(x + r, y + h - r, r, 90.0 * deg, 180.0 * deg);
    cr.arc(x + r, y + r, r, 180.0 * deg, 270.0 * deg);
    cr.close_path();
}

/// Restricts a GTK4 window's pointer hit-testing strictly to `interactive_rects`
/// so clicks everywhere else pass directly through to underlying desktop windows!
pub fn apply_surface_input_region(window: &impl IsA<gtk4::Native>, interactive_rects: &[Rect]) {
    let Some(surface) = window.surface() else {
        return;
    };
    let region = cairo::Region::create();
    for r in interactive_rects {
        let rect_int = cairo::RectangleInt::new(
            r.x.floor() as i32,
            r.y.floor() as i32,
            r.width.ceil().max(1.0) as i32,
            r.height.ceil().max(1.0) as i32,
        );
        let _ = region.union_rectangle(&rect_int);
    }
    surface.set_input_region(&region);
}

/// Attaches a native Wayland/X11 outbound file `gtk4::DragSource` (`text/uri-list` + `GdkFileList`)
/// so users can drag captures straight into Chrome, Discord, Slack, Nautilus, or IDEs.
pub fn attach_file_drag_source<F, C>(
    widget: &impl IsA<gtk4::Widget>,
    path_provider: F,
    on_drag_completed: C,
) where
    F: Fn() -> Option<PathBuf> + 'static,
    C: Fn() + 'static,
{
    let drag = gtk4::DragSource::new();
    drag.set_actions(gdk::DragAction::COPY);
    // A drag that nobody accepted also ends with drag-end; only a real drop counts as completed.
    let cancelled = std::rc::Rc::new(std::cell::Cell::new(false));
    {
        let cancelled = cancelled.clone();
        drag.connect_drag_cancel(move |_, _, _| {
            cancelled.set(true);
            false
        });
    }
    let cancelled_prepare = cancelled.clone();
    drag.connect_prepare(move |_src, _x, _y| {
        cancelled_prepare.set(false);
        let path = path_provider()?;
        if !path.exists() {
            return None;
        }
        let gfile = gtk4::gio::File::for_path(&path);
        let file_list = gdk::FileList::from_array(&[gfile]);
        let uri = format!("file://{}\r\n", path.display());
        let uri_bytes = glib::Bytes::from(uri.as_bytes());
        let p1 = gdk::ContentProvider::for_value(&file_list.to_value());
        let p2 = gdk::ContentProvider::for_bytes("text/uri-list", &uri_bytes);
        Some(gdk::ContentProvider::new_union(&[p1, p2]))
    });
    drag.connect_drag_end(move |_src, _drag_obj, delete_data| {
        if !delete_data && !cancelled.replace(false) {
            on_drag_completed();
        }
    });
    widget.add_controller(drag);
}

pub fn control_radius_for(height: f64) -> f64 {
    Radius::control_for_height(height)
}

#[cfg(test)]
mod glass_tests {
    use super::*;

    #[test]
    fn solid_surfaces_are_opaque_and_glass_ones_are_not() {
        let glass = build_liquid_glass_css(true, true);
        let solid = build_liquid_glass_css(true, false);
        assert!(glass.contains("rgba(18, 20, 26, 0.88)"));
        assert!(solid.contains("rgba(18, 20, 26, 1.0)"));
        assert!(!solid.contains("rgba(18, 20, 26, 0.88)"));
        // Text and hairline colours are not surfaces and keep their own alpha.
        assert!(solid.contains("rgba(255, 255, 255, 0.95)"));
    }

    #[test]
    fn opaque_only_touches_rgba_colours() {
        assert_eq!(opaque("rgba(1, 2, 3, 0.5)"), "rgba(1, 2, 3, 1.0)");
        assert_eq!(opaque("#112233"), "#112233");
    }
}
