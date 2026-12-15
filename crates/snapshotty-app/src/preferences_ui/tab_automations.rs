//! Automations Management Tab (with Visual Canvas editor launcher, recipe/TOML import/export & run log).

use super::ui_kit::{TabEnv, badge, choose_file_open, confirm, pill_button, primary_button};
use crate::state::AppAction;
use gtk4::prelude::*;
use snapshotty_automations::AutomationRecipeCodec;
use std::fs;

pub fn automations(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("automations");
    let page = k.page(
        "Automations",
        "Build multi-step workflows from triggers, captures, OCR, AI, transformations, and webhooks.",
    );

    let act_card = k.card(&page, Some("Workflow Studio"));
    let header_btns = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let new_btn = primary_button("Open Visual Canvas");
    let import_btn = pill_button("Import Recipe…");

    {
        let e = env.clone();
        new_btn.connect_clicked(move |_| e.open_canvas(None));
    }
    {
        let k_c = k.clone();
        let rl = env.reload.clone();
        import_btn.connect_clicked(move |_| {
            let win = k_c.parent_window();
            let k2 = k_c.clone();
            let rl2 = rl.clone();
            choose_file_open(
                win.as_ref(),
                "Import Automation Recipe",
                &[("Snapshotty Recipe", &["*.json", "*.snapshottyrecipe"])],
                move |path| match fs::read(&path)
                    .map_err(|e| anyhow::anyhow!("{e}"))
                    .and_then(|bytes| {
                        AutomationRecipeCodec::decode(&bytes).map_err(|e| anyhow::anyhow!("{e}"))
                    }) {
                    Ok(autos) => {
                        let count = autos.len();
                        if let Ok(mut store) = k2.ctx.automations.write() {
                            for auto in autos {
                                store.add(auto);
                            }
                        }
                        k2.toast_ok(&format!("Imported {count} automation(s)"));
                        rl2();
                    }
                    Err(err) => k2.toast_err(&format!("Import failed: {err}")),
                },
            );
        });
    }

    header_btns.append(&new_btn);
    header_btns.append(&import_btn);
    k.row(
        &act_card,
        "Visual Node Workflow Editor",
        Some("Create Trigger → Source → Step pipelines or import recipes"),
        &header_btns,
    );

    let autos = k
        .ctx
        .automations
        .read()
        .map(|s| s.automations().to_vec())
        .unwrap_or_default();

    let list_card = k.card(&page, Some("Configured Automations"));
    if autos.is_empty() {
        k.note(
            &list_card,
            "No automations yet — click Open Visual Canvas to create one.",
        );
    } else {
        for auto in autos {
            let ctrls = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            ctrls.append(&badge(
                if auto.enabled { "Active" } else { "Paused" },
                if auto.enabled { "ok" } else { "neutral" },
            ));

            let run_btn = pill_button("Run");
            let edit_btn = pill_button("Canvas");
            let del_btn = pill_button("Delete");

            {
                let k_r = k.clone();
                let id_str = auto.id.to_string();
                run_btn.connect_clicked(move |_| {
                    k_r.ctx.dispatch(AppAction::RunAutomation {
                        ref_str: id_str.clone(),
                        files: Vec::new(),
                        external: false,
                    });
                });
            }
            {
                let e = env.clone();
                let aid = auto.id;
                edit_btn.connect_clicked(move |_| e.open_canvas(Some(aid)));
            }
            {
                let k_d = k.clone();
                let rl = env.reload.clone();
                let aid = auto.id;
                let name = auto.display_name().to_string();
                del_btn.connect_clicked(move |_| {
                    let k_c = k_d.clone();
                    let rl = rl.clone();
                    confirm(
                        k_d.parent_window().as_ref(),
                        &format!("Delete \"{name}\"?"),
                        "The automation and its steps are removed. This cannot be undone.",
                        "Delete",
                        move || {
                            if let Ok(mut store) = k_c.ctx.automations.write() {
                                store.delete(aid);
                            }
                            rl();
                        },
                    );
                });
            }

            ctrls.append(&run_btn);
            ctrls.append(&edit_btn);
            ctrls.append(&del_btn);

            k.row(
                &list_card,
                auto.display_name(),
                Some(&format!("{} step(s)", auto.steps.len())),
                &ctrls,
            );
        }
    }

    page
}
