//! Permissions, Command Line / MCP, and Advanced Settings Tabs.

use super::sys_integration::{
    CliLinkStatus, ExtensionHealth, classify_extension, cli_link_status, dbus_name_has_owner,
    desktop_name, extension_installed, extension_state, install_and_enable_extension,
    install_cli_link, installed_extension_metadata_version, is_gnome, portal_interface_version,
    remove_cli_link, secret_service_present, session_type, status_notifier_host_present,
};
use super::ui_kit::{TabEnv, badge, confirm, copy_text};
use crate::state::AppAction;
use snapshotty_core::ProblemReportArchive;

pub fn permissions(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("permissions");
    let page = k.page(
        "Permissions & System Integration",
        "Verify Wayland portal capabilities, tray host, Secret Service, and GNOME Shell extension.",
    );

    let env_card = k.card(&page, Some("Desktop Environment Status"));
    k.row(
        &env_card,
        "Display Server",
        Some(&desktop_name()),
        &badge(
            &session_type().to_ascii_uppercase(),
            if session_type().eq_ignore_ascii_case("wayland") {
                "ok"
            } else {
                "neutral"
            },
        ),
    );
    let portal_ver = portal_interface_version("Screenshot");
    k.row(
        &env_card,
        "XDG Desktop Portal (Screenshot / ScreenCast)",
        None,
        &badge(
            &portal_ver
                .map(|v| format!("Active v{v}"))
                .unwrap_or_else(|| "Unavailable".into()),
            if portal_ver.is_some() { "ok" } else { "warn" },
        ),
    );
    let tray_ok = status_notifier_host_present();
    k.row(
        &env_card,
        "System Tray (StatusNotifierHost)",
        None,
        &badge(
            if tray_ok { "Connected" } else { "Missing Host" },
            if tray_ok { "ok" } else { "warn" },
        ),
    );
    let sec_ok = secret_service_present();
    k.row(
        &env_card,
        "Keyring / Secret Service",
        None,
        &badge(
            if sec_ok {
                "Available"
            } else {
                "Using Vault Fallback"
            },
            if sec_ok { "ok" } else { "neutral" },
        ),
    );
    let a11y_ok = dbus_name_has_owner("org.a11y.Bus");
    k.row(
        &env_card,
        "Accessibility Bus (AT-SPI2 Smart Element)",
        None,
        &badge(
            if a11y_ok { "Active" } else { "Inactive" },
            if a11y_ok { "ok" } else { "neutral" },
        ),
    );

    let ext_card = k.card(&page, Some("GNOME Shell Extension"));
    let installed = extension_installed();
    let ext_state = extension_state().unwrap_or_else(|| "Not installed".into());
    let health = classify_extension(
        installed_extension_metadata_version(),
        env.display.shell_extension_version().as_deref(),
    );
    let base_description = if is_gnome() {
        "Provides accurate window bounds, active window queries, desktop-icon toggle & native hotkeys on Wayland"
    } else {
        "Optional outside GNOME Shell"
    };
    let description = match health.advice() {
        Some(advice) => format!("{base_description}\n{advice}"),
        None => base_description.to_string(),
    };
    k.row(
        &ext_card,
        "Snapshotty GNOME Shell Bridge",
        Some(&description),
        &badge(
            if !installed {
                "Not Installed"
            } else if health.needs_attention() {
                "Needs Attention"
            } else {
                &ext_state
            },
            if !health.needs_attention()
                && (ext_state.eq_ignore_ascii_case("enabled")
                    || ext_state.eq_ignore_ascii_case("active"))
            {
                "ok"
            } else {
                "warn"
            },
        ),
    );
    let k_ext = k.clone();
    let rl = env.reload.clone();
    k.button_row(
        &ext_card,
        if health == ExtensionHealth::FilesOutdated {
            "Update GNOME Extension"
        } else {
            "Install & Enable GNOME Extension"
        },
        None,
        if health == ExtensionHealth::FilesOutdated {
            "Update Extension"
        } else {
            "Install Extension"
        },
        move |_| match install_and_enable_extension() {
            Ok(outcome) => {
                if !outcome.enabled {
                    k_ext.toast_ok("Extension installed — log out and back in to activate");
                } else {
                    k_ext.toast_ok(&outcome.message);
                }
                rl();
            }
            Err(err) => k_ext.toast_err(&format!("Extension setup failed: {err}")),
        },
    );

    page
}

pub fn command_line(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("command-line");
    let page = k.page(
        "Command Line & MCP",
        "Control `snapshotty` CLI access, authorized callers, `~/.local/bin/snapshotty` symlink, and MCP server.",
    );

    let cli_card = k.card(&page, Some("CLI Daemon & Symlink"));
    k.switch_row(
        &cli_card,
        "Enable Snapshotty CLI & local IPC socket",
        Some("Required for `snapshotty` commands and external scripts"),
        |p| p.general.cli_enabled,
        |p, v| p.general.cli_enabled = v,
    );

    let link_status = cli_link_status();
    let k_link = k.clone();
    let rl = env.reload.clone();
    match link_status {
        CliLinkStatus::Linked(target) => {
            k.row(
                &cli_card,
                "~/.local/bin/snapshotty",
                Some(&target.to_string_lossy()),
                &badge("Installed", "ok"),
            );
            k.button_row(
                &cli_card,
                "Remove CLI Symlink",
                None,
                "Uninstall Link",
                move |_| match remove_cli_link() {
                    Ok(()) => {
                        k_link.toast_ok("Removed CLI symlink");
                        rl();
                    }
                    Err(e) => k_link.toast_err(&format!("{e}")),
                },
            );
        }
        _ => {
            k.button_row(
                &cli_card,
                "Install CLI to ~/.local/bin/snapshotty",
                Some("Makes `snapshotty` directly invokable from any terminal"),
                "Install CLI Link",
                move |_| match install_cli_link() {
                    Ok(p) => {
                        k_link.toast_ok(&format!("Installed {}", p.display()));
                        rl();
                    }
                    Err(e) => k_link.toast_err(&format!("CLI link failed: {e}")),
                },
            );
        }
    }

    let k_mcp = k.clone();
    k.button_row(
        &cli_card,
        "Copy MCP Server JSON Configuration",
        Some("For Claude Desktop, Cursor, Antigravity, or Codex MCP client configs"),
        "Copy MCP JSON",
        move |_| {
            let snippet = serde_json::json!({
                "mcpServers": {
                    "snapshotty": {
                        "command": "snapshotty",
                        "args": ["mcp"]
                    }
                }
            });
            copy_text(&serde_json::to_string_pretty(&snippet).unwrap_or_default());
            k_mcp.toast_ok("Copied MCP server config to clipboard");
        },
    );

    let auth_card = k.card(&page, Some("Authorized CLI Callers"));
    let callers = k.ctx.prefs().cli_approved_callers.clone();
    if callers.is_empty() {
        k.note(&auth_card, "No permanent CLI caller approvals stored yet.");
    } else {
        for caller in callers {
            let k_rev = k.clone();
            let rl_rev = env.reload.clone();
            let key = caller.key.clone();
            k.button_row(
                &auth_card,
                &caller.display_name,
                Some(&caller.path),
                "Revoke",
                move |_| {
                    let k_str = key.clone();
                    k_rev.save(move |p| p.cli_approved_callers.retain(|c| c.key != k_str));
                    rl_rev();
                },
            );
        }
    }

    page
}

pub fn advanced(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("advanced");
    let page = k.page(
        "Advanced & Diagnostics",
        "Diagnostics logs, ZIP problem report archives, cache cleanup, and onboarding/wizard controls.",
    );

    let diag_card = k.card(&page, Some("Diagnostics & Support"));
    k.switch_row(
        &diag_card,
        "Enable local diagnostic logging",
        Some(&k.ctx.paths.logs_dir().to_string_lossy()),
        |p| p.general.diagnostics_enabled,
        |p, v| p.general.diagnostics_enabled = v,
    );
    let k_zip = k.clone();
    k.button_row(
        &diag_card,
        "Generate Problem Report Archive (.zip)",
        None,
        "Export Report…",
        move |_| {
            let out_dir = k_zip.ctx.paths.default_export_dir();
            match ProblemReportArchive::make_archive(
                &k_zip.ctx.logger,
                &out_dir,
                &k_zip.ctx.app_version,
            ) {
                Ok(zip) => {
                    k_zip.toast_ok(&format!("Saved {}", zip.display()));
                }
                Err(e) => k_zip.toast_err(&format!("Failed: {e}")),
            }
        },
    );

    let maint_card = k.card(&page, Some("Maintenance & Onboarding"));
    k.switch_row(
        &maint_card,
        "Allow shell/script code steps in Automations",
        Some("Local-only security preference (never imported from config.toml)"),
        |p| p.general.allow_code_steps,
        |p, v| p.general.allow_code_steps = v,
    );
    let k_onb = k.clone();
    k.button_row(
        &maint_card,
        "Show Welcome Onboarding Wizard",
        None,
        "Open Onboarding",
        move |_| {
            k_onb
                .ctx
                .dispatch(AppAction::OpenOnboarding { force: true })
        },
    );
    let k_wn = k.clone();
    k.button_row(
        &maint_card,
        "Show What's New Highlights",
        None,
        "Open What's New",
        move |_| k_wn.ctx.dispatch(AppAction::OpenWhatsNew),
    );
    let k_clr = k.clone();
    k.button_row(
        &maint_card,
        "Clear Thumbnails & Logs Cache",
        None,
        "Clear Cache…",
        move |_| {
            let win = k_clr.parent_window();
            let k2 = k_clr.clone();
            confirm(
                win.as_ref(),
                "Clear Snapshotty Cache?",
                "Removes cached history thumbnails and old diagnostic logs. Your exported files remain untouched.",
                "Clear Cache",
                move || {
                    let _ = k2.ctx.thumbnails.clear_all_thumbnails(Some(&k2.ctx.history_store));
                    let _ = k2.ctx.logger.cleanup_old_logs(0);
                    k2.toast_ok("Cache cleared");
                },
            );
        },
    );

    page
}
