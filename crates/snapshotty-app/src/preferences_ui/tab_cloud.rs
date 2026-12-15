//! Cloud Storage & Link Sharing Settings Tab.

use super::ui_kit::{PromptField, TabEnv, badge, opts, prompt_fields};
use crate::state::AppAction;
use gtk4::prelude::*;
use snapshotty_config::{CloudExpireTime, CloudProviderType, CloudShareLinkStyle};

pub fn cloud(env: &TabEnv) -> gtk4::Box {
    let k = env.kit_for("cloud");
    let page = k.page(
        "Cloud Uploads",
        "Configure S3, Cloudflare R2, Google Drive, imgbb, or Custom HTTP uploaders and link styling.",
    );

    let prov_card = k.card(&page, Some("Active Provider"));
    let rl = env.reload.clone();
    k.dropdown_row(
        &prov_card,
        "Cloud Provider",
        None,
        opts(&[
            (CloudProviderType::AwsS3, "Amazon S3"),
            (CloudProviderType::CloudflareR2, "Cloudflare R2"),
            (CloudProviderType::GoogleDrive, "Google Drive"),
            (CloudProviderType::Imgbb, "imgbb"),
            (CloudProviderType::CustomHttp, "Custom HTTP"),
        ]),
        |p| p.cloud.provider,
        move |p, v| {
            p.cloud.provider = v;
            let _ = &rl;
        },
    );
    k.entry_row(
        &prov_card,
        "Bucket / Container",
        None,
        "my-snapshotty-bucket",
        |p| p.cloud.bucket.clone(),
        |p, v| p.cloud.bucket = v,
    );
    k.entry_row(
        &prov_card,
        "Region",
        Some("e.g. us-east-1 or auto"),
        "us-east-1",
        |p| p.cloud.region.clone(),
        |p, v| p.cloud.region = v,
    );
    k.entry_row(
        &prov_card,
        "Custom Endpoint URL",
        Some("S3-compatible endpoint (e.g. https://<acct>.r2.cloudflarestorage.com)"),
        "https://...",
        |p| p.cloud.endpoint.clone(),
        |p, v| p.cloud.endpoint = v,
    );
    k.entry_row(
        &prov_card,
        "Public CDN / Custom Domain",
        None,
        "https://cdn.example.com",
        |p| p.cloud.custom_domain.clone(),
        |p, v| p.cloud.custom_domain = v,
    );
    k.entry_row(
        &prov_card,
        "Google Drive Folder ID",
        None,
        "optional folder id",
        |p| p.cloud.google_drive_folder.clone(),
        |p, v| p.cloud.google_drive_folder = v,
    );

    let cred_card = k.card(&page, Some("Credentials & Link Policy"));
    let has_s3 = k
        .ctx
        .secrets
        .get("snapshotty.cloud", "s3_access_key")
        .ok()
        .flatten()
        .is_some();
    let cred_status = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    cred_status.append(&badge(
        if has_s3 { "Stored securely" } else { "Not set" },
        if has_s3 { "ok" } else { "neutral" },
    ));
    let k_cred = k.clone();
    k.button_row(
        &cred_card,
        "Configure Access Credentials",
        Some(&format!(
            "S3/R2 Access Key + Secret Key, or API token. Kept in {}.",
            k.ctx.secrets.active_backend().label()
        )),
        "Edit Credentials…",
        move |_| {
            let win = k_cred.parent_window();
            let k2 = k_cred.clone();
            prompt_fields(
                win.as_ref(),
                "Cloud Credentials",
                "Credentials are stored in your system keyring",
                vec![
                    PromptField::text("S3 / R2 Access Key ID", ""),
                    PromptField::secret("S3 / R2 Secret Access Key"),
                    PromptField::secret("imgbb / Bearer API Key"),
                ],
                "Save Credentials",
                move |vals| {
                    if !vals[0].trim().is_empty() {
                        let _ =
                            k2.ctx
                                .secrets
                                .set("snapshotty.cloud", "s3_access_key", vals[0].trim());
                    }
                    if !vals[1].trim().is_empty() {
                        let _ =
                            k2.ctx
                                .secrets
                                .set("snapshotty.cloud", "s3_secret_key", vals[1].trim());
                    }
                    if !vals[2].trim().is_empty() {
                        let _ =
                            k2.ctx
                                .secrets
                                .set("snapshotty.cloud", "imgbb_api_key", vals[2].trim());
                    }
                    k2.toast_ok(&format!(
                        "Saved cloud credentials to {}",
                        k2.ctx.secrets.active_backend().label()
                    ));
                    Ok(())
                },
            );
        },
    );

    k.dropdown_row(
        &cred_card,
        "Link Expiration",
        None,
        opts(&[
            (CloudExpireTime::Day1, "1 Day"),
            (CloudExpireTime::Day3, "3 Days"),
            (CloudExpireTime::Day7, "7 Days"),
            (CloudExpireTime::Day14, "14 Days"),
            (CloudExpireTime::Day30, "30 Days"),
            (CloudExpireTime::Permanent, "Never Expire"),
        ]),
        |p| p.cloud.expire_time,
        |p, v| p.cloud.expire_time = v,
    );
    k.dropdown_row(
        &cred_card,
        "Share Link Format",
        None,
        opts(&[
            (CloudShareLinkStyle::Descriptive, "Descriptive"),
            (CloudShareLinkStyle::Short, "Short"),
        ]),
        |p| p.cloud.share_link_style,
        |p, v| p.cloud.share_link_style = v,
    );

    let k_hist = k.clone();
    k.button_row(
        &cred_card,
        "Upload History & Links",
        None,
        "Open Cloud History",
        move |_| k_hist.ctx.dispatch(AppAction::OpenCloudUploads),
    );

    page
}
