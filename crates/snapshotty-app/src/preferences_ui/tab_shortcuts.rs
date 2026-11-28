//! Keyboard Shortcuts Settings Tab with interactive key recorder & GNOME conflict detection.

use super::sys_integration::{system_conflicts_for, system_shortcuts};
use super::ui_kit::{TabEnv, badge, keycap_box, pill_button};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_config::{GlobalShortcutKind, ModifierMask, OverlayShortcutKind, ShortcutConfig};

pub fn shortcuts(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("shortcuts");
    let page = k.page(
        "Shortcuts",
        "Customize global capture hotkeys, overlay shortcuts, and detect desktop binding conflicts.",
    );

    let toggle_card = k.card(&page, Some("Global Shortcuts"));
    k.switch_row(
        &toggle_card,
        "Enable global keyboard shortcuts",
        Some("Syncs with GNOME Shell extension & portal GlobalShortcuts"),
        |p| p.shortcuts.enabled,
        |p, v| p.shortcuts.enabled = v,
    );
    let hotkeys = env.hotkeys.clone();
    let k_reset = k.clone();
    let reload = env.reload.clone();
    k.button_row(
        &toggle_card,
        "Restore Default Shortcuts",
        None,
        "Reset Defaults",
        move |_| {
            k_reset.save(|p| p.shortcuts = Default::default());
            hotkeys.sync_shortcuts();
            reload();
        },
    );

    let sys_cache = system_shortcuts();
    let list_card = k.card(&page, Some("Capture & Tool Bindings"));
    for kind in GlobalShortcutKind::ALL {
        let current = k
            .ctx
            .prefs()
            .shortcuts
            .global_bindings
            .get(&kind)
            .and_then(|opt| opt.clone());
        let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        if let Some(cfg) = &current {
            let conflicts = system_conflicts_for(cfg, &sys_cache);
            if !conflicts.is_empty() {
                row_box.append(&badge(&format!("Conflict: {}", conflicts[0]), "warn"));
            }
            let parts: Vec<String> = cfg
                .format_display()
                .split('+')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            row_box.append(&keycap_box(&parts));
        } else {
            row_box.append(&badge("Unbound", "neutral"));
        }

        let record_btn = pill_button("Record…");
        let clear_btn = pill_button("Clear");

        {
            let k_c = k.clone();
            let hk = env.hotkeys.clone();
            let rl = env.reload.clone();
            record_btn.connect_clicked(move |btn| {
                btn.set_label("Press keys…");
                let ctl = gtk4::EventControllerKey::new();
                let k2 = k_c.clone();
                let hk2 = hk.clone();
                let rl2 = rl.clone();
                let btn_c = btn.clone();
                ctl.connect_key_pressed(move |_, key, _, mods| {
                    if matches!(
                        key,
                        gdk::Key::Shift_L
                            | gdk::Key::Shift_R
                            | gdk::Key::Control_L
                            | gdk::Key::Control_R
                            | gdk::Key::Alt_L
                            | gdk::Key::Alt_R
                            | gdk::Key::Super_L
                            | gdk::Key::Super_R
                    ) {
                        return glib::Propagation::Proceed;
                    }
                    if key == gdk::Key::Escape {
                        btn_c.set_label("Record…");
                        return glib::Propagation::Stop;
                    }
                    let mask = gdk_mods_to_mask(mods);
                    let key_name = key
                        .name()
                        .map(|g| g.to_string())
                        .unwrap_or_else(|| "a".into());
                    let cfg = ShortcutConfig::new(key_name, mask);
                    k2.save(move |p| {
                        p.shortcuts.global_bindings.insert(kind, Some(cfg));
                        p.shortcuts.disabled_global_shortcuts.remove(&kind);
                    });
                    hk2.sync_shortcuts();
                    rl2();
                    glib::Propagation::Stop
                });
                btn.add_controller(ctl);
            });
        }

        {
            let k_c = k.clone();
            let hk = env.hotkeys.clone();
            let rl = env.reload.clone();
            clear_btn.connect_clicked(move |_| {
                k_c.save(move |p| {
                    p.shortcuts.global_bindings.insert(kind, None);
                    p.shortcuts.disabled_global_shortcuts.insert(kind);
                });
                hk.sync_shortcuts();
                rl();
            });
        }

        row_box.append(&record_btn);
        row_box.append(&clear_btn);
        k.row(&list_card, kind.display_name(), None, &row_box);
    }

    let overlay_card = k.card(&page, Some("In-Overlay Mode Shortcuts"));
    for ov in OverlayShortcutKind::ALL {
        let current = k
            .ctx
            .prefs()
            .shortcuts
            .overlay_bindings
            .get(&ov)
            .and_then(|o| o.clone())
            .map(|c| c.format_display())
            .unwrap_or_else(|| "Unbound".into());
        k.row(
            &overlay_card,
            ov.display_name(),
            None,
            &gtk4::Label::new(Some(&current)),
        );
    }

    page
}

fn gdk_mods_to_mask(state: gdk::ModifierType) -> ModifierMask {
    let mut mask = ModifierMask::empty();
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        mask |= ModifierMask::CONTROL;
    }
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        mask |= ModifierMask::SHIFT;
    }
    if state.contains(gdk::ModifierType::ALT_MASK) {
        mask |= ModifierMask::ALT;
    }
    if state.contains(gdk::ModifierType::SUPER_MASK) {
        mask |= ModifierMask::SUPER;
    }
    mask
}
