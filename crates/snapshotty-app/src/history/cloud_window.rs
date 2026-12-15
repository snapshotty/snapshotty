use crate::backend::SystemClipboard;
use crate::state::{AppAction, AppContext};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use gtk4::gdk;
use gtk4::glib;
use gtk4::pango;
use gtk4::prelude::*;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use snapshotty_cloud::{
    CloudConfig, CloudCredentials, CloudExpireTime, CloudLinkFormat, CloudProvider,
    CloudProviderType, CloudShareLinkStyle, CloudShareService, CloudUploadResult, CloudUsageInfo,
    CloudUsageService, CustomHttpCloudProvider, CustomHttpMethod, CustomUploaderBody,
    CustomUploaderDefinition, GoogleDriveCloudProvider, ImgbbCloudProvider, KeyValue,
    R2CloudProvider, ResponseExtractor, S3CloudProvider, SecretLookup, format_byte_count,
    mime_type_for_path,
};
use snapshotty_config::SecretStore;
use snapshotty_core::{DiagnosticLogCategory, DiagnosticLogLevel, SnapshottyPaths};
use snapshotty_db::{CloudProviderType as DbCloudProviderType, CloudUploadRecord};
use std::cell::{Cell, RefCell};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::Duration;
use uuid::Uuid;

const CLOUD_SECRET_SERVICE: &str = "snapshotty.cloud";
const CUSTOM_UPLOADER_SECRET_SERVICE: &str = "snapshotty.custom_uploader";
const CLOUD_THUMBNAIL_MAX_DIM: u32 = 240;
const CLOUD_THUMBNAIL_JPEG_QUALITY: u8 = 74;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderFilter {
    All,
    AwsS3,
    CloudflareR2,
    GoogleDrive,
    Imgbb,
    CustomHttp,
}

impl ProviderFilter {
    const ALL: [Self; 6] = [
        Self::All,
        Self::AwsS3,
        Self::CloudflareR2,
        Self::GoogleDrive,
        Self::Imgbb,
        Self::CustomHttp,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::AwsS3 => "AWS S3",
            Self::CloudflareR2 => "Cloudflare R2",
            Self::GoogleDrive => "Google Drive",
            Self::Imgbb => "ImgBB",
            Self::CustomHttp => "Custom HTTP",
        }
    }

    fn matches(self, provider: &DbCloudProviderType) -> bool {
        match self {
            Self::All => true,
            Self::AwsS3 => *provider == DbCloudProviderType::AwsS3,
            Self::CloudflareR2 => *provider == DbCloudProviderType::CloudflareR2,
            Self::GoogleDrive => *provider == DbCloudProviderType::GoogleDrive,
            Self::Imgbb => *provider == DbCloudProviderType::Imgbb,
            Self::CustomHttp => *provider == DbCloudProviderType::CustomHttp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiLinkFormat {
    Direct,
    Markdown,
    Html,
}

impl UiLinkFormat {
    fn from_index(idx: u32) -> Self {
        match idx {
            1 => Self::Markdown,
            2 => Self::Html,
            _ => Self::Direct,
        }
    }

    fn to_cloud_format(self) -> CloudLinkFormat {
        match self {
            Self::Direct => CloudLinkFormat::Url,
            Self::Markdown => CloudLinkFormat::Markdown,
            Self::Html => CloudLinkFormat::Html,
        }
    }
}

struct AppSecretLookup {
    paths: SnapshottyPaths,
}

impl SecretLookup for AppSecretLookup {
    fn secret_value(&self, name: &str) -> Option<String> {
        let auto_secrets = snapshotty_automations::AutomationSecretStore::new(&self.paths);
        if let Some(val) = auto_secrets.value(name) {
            return Some(val);
        }
        let store = SecretStore::new(&self.paths);
        if let Ok(Some(val)) = store.get(CUSTOM_UPLOADER_SECRET_SERVICE, name) {
            return Some(val);
        }
        store.get(CLOUD_SECRET_SERVICE, name).ok().flatten()
    }
}

/// Uploads `path` using the currently configured provider in `ctx.prefs().cloud` and `ctx.secrets`,
/// persists a `CloudUploadRecord` in `ctx.cloud_history`, generates a thumbnail in
/// `ctx.paths.cloud_thumbnails_dir()`, copies the formatted share link via `CloudShareService`,
/// and plays `"complete"`.
pub fn upload_file_with_configured_provider(
    ctx: &AppContext,
    path: &Path,
) -> Result<CloudUploadResult> {
    upload_file_with_cloud_prefs(ctx, path, &ctx.prefs().cloud)
}

/// Uploads with one specific Custom HTTP uploader instead of the provider chosen in Settings.
/// Fails when that uploader no longer exists (it never falls back to another destination).
pub fn upload_file_to_custom_uploader(
    ctx: &AppContext,
    path: &Path,
    uploader_id: Uuid,
) -> Result<CloudUploadResult> {
    let mut cloud_prefs = ctx.prefs().cloud.clone();
    cloud_prefs.provider = snapshotty_config::CloudProviderType::CustomHttp;
    cloud_prefs.custom_uploader_id = Some(uploader_id);
    upload_file_with_cloud_prefs(ctx, path, &cloud_prefs)
}

fn upload_file_with_cloud_prefs(
    ctx: &AppContext,
    path: &Path,
    cloud_prefs: &snapshotty_config::CloudPreferences,
) -> Result<CloudUploadResult> {
    if !path.exists() {
        return Err(anyhow!("File does not exist: {}", path.display()));
    }

    let expire_time = map_config_expire_time(cloud_prefs.expire_time);
    let provider = build_configured_cloud_provider(ctx, cloud_prefs)?;
    let db_provider = map_config_provider_to_db(cloud_prefs.provider);

    let content_type = mime_type_for_path(path);
    let result = provider
        .upload(path, content_type, expire_time, None, None)
        .with_context(|| format!("Cloud upload failed for {}", path.display()))?;

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("upload")
        .to_string();

    let record = CloudUploadRecord {
        id: Uuid::new_v4(),
        file_name: file_name.clone(),
        public_url: result.public_url.clone(),
        key: result.key.clone(),
        file_size: result.file_size,
        uploaded_at: Utc::now(),
        provider_type: db_provider,
        expire_days: expire_time.days(),
        content_type: Some(result.content_type.clone()),
        delete_url: result.delete_url.clone(),
    };

    ctx.cloud_history
        .insert(&record)
        .context("Failed to record cloud upload in history database")?;

    if record.is_image_type() {
        let _ = generate_cloud_thumbnail(path, record.id, &ctx.paths);
    }

    let formatted_link =
        CloudShareService::format_link(&CloudLinkFormat::Url, &result.public_url, &file_name);
    let _ = SystemClipboard::copy_text(&formatted_link);

    ctx.play_sound("complete");
    ctx.logger.log(
        DiagnosticLogLevel::Inf,
        DiagnosticLogCategory::Cloud,
        &format!(
            "Uploaded '{}' ({} bytes) via {}",
            file_name,
            result.file_size,
            record.provider_type.as_str()
        ),
        None,
    );

    Ok(result)
}

/// Deletes a cloud upload record remotely (when supported by its provider) and removes
/// its local SQLite record and cached thumbnail.
pub fn delete_remote_cloud_record(ctx: &AppContext, record: &CloudUploadRecord) -> Result<()> {
    if record.provider_type.supports_remote_delete() {
        let prefs = ctx.prefs();
        if let Ok(provider) =
            build_provider_for_record_delete(ctx, &prefs.cloud, &record.provider_type)
        {
            provider
                .delete(&record.key)
                .with_context(|| format!("Remote delete failed for key '{}'", record.key))?;
        }
    }

    if let Some(thumb) = record.thumbnail_path(&ctx.paths) {
        let _ = std::fs::remove_file(thumb);
    }

    ctx.cloud_history
        .delete_by_id(record.id)
        .context("Failed to remove cloud upload record from database")?;

    ctx.logger.log(
        DiagnosticLogLevel::Inf,
        DiagnosticLogCategory::Cloud,
        &format!("Deleted cloud upload record '{}'", record.file_name),
        None,
    );

    Ok(())
}

fn load_cloud_credentials(secrets: &SecretStore) -> CloudCredentials {
    let access_key = secrets
        .get(CLOUD_SECRET_SERVICE, "access_key")
        .ok()
        .flatten()
        .unwrap_or_default();
    let secret_key = secrets
        .get(CLOUD_SECRET_SERVICE, "secret_key")
        .ok()
        .flatten()
        .unwrap_or_default();
    let google_refresh_token = secrets
        .get(CLOUD_SECRET_SERVICE, "google_refresh_token")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let google_client_id = secrets
        .get(CLOUD_SECRET_SERVICE, "google_client_id")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let google_client_secret = secrets
        .get(CLOUD_SECRET_SERVICE, "google_client_secret")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let imgbb_api_key = secrets
        .get(CLOUD_SECRET_SERVICE, "imgbb_api_key")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());

    if access_key.is_empty()
        && secret_key.is_empty()
        && google_refresh_token.is_none()
        && imgbb_api_key.is_none()
        && let Ok(Some(raw_json)) = secrets.get(CLOUD_SECRET_SERVICE, "credentials")
        && let Ok(parsed) = serde_json::from_str::<CloudCredentials>(&raw_json)
    {
        return parsed;
    }

    CloudCredentials {
        access_key,
        secret_key,
        google_refresh_token,
        google_client_id,
        google_client_secret,
        imgbb_api_key,
    }
}

fn build_cloud_config(cloud_prefs: &snapshotty_config::CloudPreferences) -> CloudConfig {
    CloudConfig {
        provider_type: map_config_provider(cloud_prefs.provider),
        bucket: cloud_prefs.bucket.trim().to_string(),
        region: cloud_prefs.region.trim().to_string(),
        endpoint: (!cloud_prefs.endpoint.trim().is_empty())
            .then(|| cloud_prefs.endpoint.trim().to_string()),
        custom_domain: (!cloud_prefs.custom_domain.trim().is_empty())
            .then(|| cloud_prefs.custom_domain.trim().to_string()),
        expire_time: map_config_expire_time(cloud_prefs.expire_time),
    }
}

fn build_configured_cloud_provider(
    ctx: &AppContext,
    cloud_prefs: &snapshotty_config::CloudPreferences,
) -> Result<Box<dyn CloudProvider>> {
    let config = build_cloud_config(cloud_prefs);
    let creds = load_cloud_credentials(&ctx.secrets);
    let link_style = map_config_link_style(cloud_prefs.share_link_style);

    match config.provider_type {
        CloudProviderType::AwsS3 => {
            if !config.is_valid()
                || creds.access_key.trim().is_empty()
                || creds.secret_key.trim().is_empty()
            {
                return Err(anyhow!(
                    "AWS S3 is not fully configured; check Cloud settings"
                ));
            }
            Ok(Box::new(S3CloudProvider::with_link_style(
                &config,
                creds.access_key.trim(),
                creds.secret_key.trim(),
                link_style,
            )))
        }
        CloudProviderType::CloudflareR2 => {
            if !config.is_valid()
                || creds.access_key.trim().is_empty()
                || creds.secret_key.trim().is_empty()
            {
                return Err(anyhow!(
                    "Cloudflare R2 is not fully configured; check Cloud settings"
                ));
            }
            Ok(Box::new(R2CloudProvider::with_link_style(
                &config,
                creds.access_key.trim(),
                creds.secret_key.trim(),
                link_style,
            )))
        }
        CloudProviderType::GoogleDrive => {
            let client_id = creds
                .google_client_id
                .clone()
                .unwrap_or_else(|| creds.access_key.clone());
            let client_secret = creds
                .google_client_secret
                .clone()
                .unwrap_or_else(|| creds.secret_key.clone());
            let refresh_token = creds.google_refresh_token.unwrap_or_default();
            if client_id.trim().is_empty()
                || client_secret.trim().is_empty()
                || refresh_token.trim().is_empty()
            {
                return Err(anyhow!(
                    "Google Drive is not authorized; connect Google Drive in Preferences"
                ));
            }
            let paths = ctx.paths.clone();
            let provider = GoogleDriveCloudProvider::new(
                client_id,
                client_secret,
                refresh_token,
                cloud_prefs.google_drive_folder.clone(),
            )
            .with_refresh_callback(move |rotated| {
                let store = SecretStore::new(&paths);
                let _ = store.set(CLOUD_SECRET_SERVICE, "google_refresh_token", rotated);
            });
            Ok(Box::new(provider))
        }
        CloudProviderType::Imgbb => {
            let api_key = creds
                .imgbb_api_key
                .unwrap_or(creds.access_key)
                .trim()
                .to_string();
            if api_key.is_empty() {
                return Err(anyhow!(
                    "ImgBB API key is missing; configure it in Cloud settings"
                ));
            }
            Ok(Box::new(ImgbbCloudProvider::new(api_key)))
        }
        CloudProviderType::CustomHttp => {
            let selected = if let Some(wanted_id) = cloud_prefs.custom_uploader_id {
                cloud_prefs
                    .custom_uploaders
                    .iter()
                    .find(|u| u.id == wanted_id)
            } else {
                cloud_prefs.custom_uploaders.first()
            };
            let Some(def) = selected else {
                return Err(anyhow!("No Custom HTTP uploader is configured"));
            };
            let converted = convert_custom_uploader(def);
            let lookup = AppSecretLookup {
                paths: ctx.paths.clone(),
            };
            Ok(Box::new(CustomHttpCloudProvider::new(
                converted,
                Some(Box::new(lookup)),
            )))
        }
    }
}

fn build_provider_for_record_delete(
    ctx: &AppContext,
    cloud_prefs: &snapshotty_config::CloudPreferences,
    record_provider: &DbCloudProviderType,
) -> Result<Box<dyn CloudProvider>> {
    let mut overridden = cloud_prefs.clone();
    overridden.provider = match record_provider {
        DbCloudProviderType::AwsS3 => snapshotty_config::CloudProviderType::AwsS3,
        DbCloudProviderType::CloudflareR2 => snapshotty_config::CloudProviderType::CloudflareR2,
        DbCloudProviderType::GoogleDrive => snapshotty_config::CloudProviderType::GoogleDrive,
        DbCloudProviderType::Imgbb => snapshotty_config::CloudProviderType::Imgbb,
        DbCloudProviderType::CustomHttp => snapshotty_config::CloudProviderType::CustomHttp,
    };
    build_configured_cloud_provider(ctx, &overridden)
}

fn map_config_provider(p: snapshotty_config::CloudProviderType) -> CloudProviderType {
    match p {
        snapshotty_config::CloudProviderType::AwsS3 => CloudProviderType::AwsS3,
        snapshotty_config::CloudProviderType::CloudflareR2 => CloudProviderType::CloudflareR2,
        snapshotty_config::CloudProviderType::GoogleDrive => CloudProviderType::GoogleDrive,
        snapshotty_config::CloudProviderType::Imgbb => CloudProviderType::Imgbb,
        snapshotty_config::CloudProviderType::CustomHttp => CloudProviderType::CustomHttp,
    }
}

fn map_config_provider_to_db(p: snapshotty_config::CloudProviderType) -> DbCloudProviderType {
    match p {
        snapshotty_config::CloudProviderType::AwsS3 => DbCloudProviderType::AwsS3,
        snapshotty_config::CloudProviderType::CloudflareR2 => DbCloudProviderType::CloudflareR2,
        snapshotty_config::CloudProviderType::GoogleDrive => DbCloudProviderType::GoogleDrive,
        snapshotty_config::CloudProviderType::Imgbb => DbCloudProviderType::Imgbb,
        snapshotty_config::CloudProviderType::CustomHttp => DbCloudProviderType::CustomHttp,
    }
}

fn map_config_expire_time(e: snapshotty_config::CloudExpireTime) -> CloudExpireTime {
    match e {
        snapshotty_config::CloudExpireTime::Day1 => CloudExpireTime::Days1,
        snapshotty_config::CloudExpireTime::Day3 => CloudExpireTime::Days3,
        snapshotty_config::CloudExpireTime::Day7 => CloudExpireTime::Days7,
        snapshotty_config::CloudExpireTime::Day14 => CloudExpireTime::Days14,
        snapshotty_config::CloudExpireTime::Day30 => CloudExpireTime::Days30,
        snapshotty_config::CloudExpireTime::Day60 => CloudExpireTime::Days60,
        snapshotty_config::CloudExpireTime::Day90 => CloudExpireTime::Days90,
        snapshotty_config::CloudExpireTime::Permanent => CloudExpireTime::Permanent,
    }
}

fn map_config_link_style(s: snapshotty_config::CloudShareLinkStyle) -> CloudShareLinkStyle {
    match s {
        snapshotty_config::CloudShareLinkStyle::Descriptive => CloudShareLinkStyle::Descriptive,
        snapshotty_config::CloudShareLinkStyle::Short => CloudShareLinkStyle::Short,
    }
}

fn convert_custom_uploader(
    src: &snapshotty_config::CustomUploaderDefinition,
) -> CustomUploaderDefinition {
    let method = match src.method {
        snapshotty_config::CustomHttpMethod::Post => CustomHttpMethod::Post,
        snapshotty_config::CustomHttpMethod::Put => CustomHttpMethod::Put,
        snapshotty_config::CustomHttpMethod::Patch => CustomHttpMethod::Patch,
    };
    let headers = src
        .headers
        .iter()
        .map(|kv| KeyValue::new(kv.key.clone(), kv.value.clone()))
        .collect();
    let query = src
        .query
        .iter()
        .map(|kv| KeyValue::new(kv.key.clone(), kv.value.clone()))
        .collect();
    let body = match &src.body {
        snapshotty_config::CustomUploaderBody::Multipart { file_field, fields } => {
            CustomUploaderBody::Multipart {
                file_field: file_field.clone(),
                extra_fields: fields
                    .iter()
                    .map(|kv| KeyValue::new(kv.key.clone(), kv.value.clone()))
                    .collect(),
            }
        }
        snapshotty_config::CustomUploaderBody::Binary => CustomUploaderBody::Binary,
        snapshotty_config::CustomUploaderBody::FormURLEncoded { fields } => {
            CustomUploaderBody::FormUrlEncoded {
                fields: fields
                    .iter()
                    .map(|kv| KeyValue::new(kv.key.clone(), kv.value.clone()))
                    .collect(),
            }
        }
    };

    CustomUploaderDefinition {
        id: src.id,
        name: src.name.clone(),
        method,
        url: src.url.clone(),
        headers,
        query,
        body,
        response_url: convert_extractor(&src.response_url),
        thumbnail_url: src.thumbnail_url.as_ref().map(convert_extractor),
        deletion_url: src.deletion_url.as_ref().map(convert_extractor),
        error_message: src.error_message.as_ref().map(convert_extractor),
        timeout: src.timeout,
    }
}

fn convert_extractor(
    src: &snapshotty_config::CustomUploaderResponseExtractor,
) -> ResponseExtractor {
    match src {
        snapshotty_config::CustomUploaderResponseExtractor::PlainText => {
            ResponseExtractor::PlainText
        }
        snapshotty_config::CustomUploaderResponseExtractor::JsonPath(s) => {
            ResponseExtractor::JsonPath(s.clone())
        }
        snapshotty_config::CustomUploaderResponseExtractor::Regex(s) => {
            ResponseExtractor::Regex(s.clone())
        }
        snapshotty_config::CustomUploaderResponseExtractor::Template(s) => {
            ResponseExtractor::Template(s.clone())
        }
    }
}

fn generate_cloud_thumbnail(source: &Path, id: Uuid, paths: &SnapshottyPaths) -> Result<PathBuf> {
    let decoded = image::open(source)?;
    let thumb_dir = paths.cloud_thumbnails_dir();
    std::fs::create_dir_all(&thumb_dir)?;

    let (w, h) = (decoded.width(), decoded.height());
    let scaled = if w > CLOUD_THUMBNAIL_MAX_DIM || h > CLOUD_THUMBNAIL_MAX_DIM {
        decoded.resize(
            CLOUD_THUMBNAIL_MAX_DIM,
            CLOUD_THUMBNAIL_MAX_DIM,
            FilterType::Triangle,
        )
    } else {
        decoded
    };

    let rgb = scaled.to_rgb8();
    let mut bytes = Vec::new();
    {
        let mut cursor = Cursor::new(&mut bytes);
        let mut encoder = JpegEncoder::new_with_quality(&mut cursor, CLOUD_THUMBNAIL_JPEG_QUALITY);
        encoder.encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )?;
    }

    let dest = thumb_dir.join(format!("{id}.jpg"));
    std::fs::write(&dest, bytes)?;
    Ok(dest)
}

fn load_texture_from_path(path: &Path) -> Option<gdk::MemoryTexture> {
    let decoded = image::open(path).ok()?;
    let rgba = decoded.to_rgba8();
    let w = rgba.width() as i32;
    let h = rgba.height() as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    let stride = (w as usize) * 4;
    let bytes = glib::Bytes::from(rgba.as_raw());
    Some(gdk::MemoryTexture::new(
        w,
        h,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        stride,
    ))
}

fn provider_badge_label(p: &DbCloudProviderType) -> &'static str {
    match p {
        DbCloudProviderType::AwsS3 => "AWS S3",
        DbCloudProviderType::CloudflareR2 => "Cloudflare R2",
        DbCloudProviderType::GoogleDrive => "Google Drive",
        DbCloudProviderType::Imgbb => "ImgBB",
        DbCloudProviderType::CustomHttp => "Custom HTTP",
    }
}

fn format_expiration_status(record: &CloudUploadRecord) -> (String, bool) {
    let now = Utc::now();
    if record.is_expired(now) {
        return ("Expired".to_string(), true);
    }
    let Some(days) = record.expire_days else {
        return ("Permanent".to_string(), false);
    };
    let expires_at = record.uploaded_at + chrono::Duration::days(i64::from(days));
    let remaining_hours = (expires_at - now).num_hours().max(0);
    let remaining_days = (remaining_hours + 23) / 24;
    if remaining_days <= 0 {
        ("Expires today".to_string(), false)
    } else if remaining_days == 1 {
        ("Expires in 1 day".to_string(), false)
    } else {
        (format!("Expires in {remaining_days} days"), false)
    }
}

/// Dedicated `1040×680` Cloud Upload History window with provider filters, search,
/// S3/R2 storage usage meter, 1-click file upload picker, link formatting, and remote delete.
pub struct CloudUploadHistoryWindow {
    ctx: Arc<AppContext>,
    usage_service: Arc<CloudUsageService>,
    window: gtk4::Window,
    filter_buttons: RefCell<Vec<(ProviderFilter, gtk4::Button)>>,
    active_filter: Cell<ProviderFilter>,
    search_entry: gtk4::SearchEntry,
    usage_label: gtk4::Label,
    usage_bar: gtk4::LevelBar,
    refresh_usage_btn: gtk4::Button,
    upload_btn: gtk4::Button,
    default_format_dd: gtk4::DropDown,
    count_label: gtk4::Label,
    cards_box: gtk4::Box,
    empty_box: gtk4::Box,
    stack: gtk4::Stack,
}

impl CloudUploadHistoryWindow {
    pub fn new(app: &gtk4::Application, ctx: Arc<AppContext>) -> Rc<Self> {
        let window = gtk4::Window::new();
        window.set_application(Some(app));
        window.set_title(Some("Snapshotty Cloud Uploads"));
        window.set_default_size(1040, 680);
        window.set_hide_on_close(true);
        window.add_css_class("snapshotty-window");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

        // Top toolbar: Provider filter pills + Search + Upload File...
        let top_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        top_bar.add_css_class("snapshotty-toolbar");
        top_bar.set_margin_top(4);

        let filter_strip = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let mut filter_buttons = Vec::with_capacity(ProviderFilter::ALL.len());
        for kind in ProviderFilter::ALL {
            let btn = gtk4::Button::with_label(kind.label());
            if kind == ProviderFilter::All {
                btn.add_css_class("snapshotty-pill-primary");
            } else {
                btn.add_css_class("snapshotty-pill");
            }
            filter_strip.append(&btn);
            filter_buttons.push((kind, btn));
        }
        top_bar.append(&filter_strip);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        top_bar.append(&spacer);

        let search_entry = gtk4::SearchEntry::new();
        search_entry.set_placeholder_text(Some("Search cloud uploads…"));
        search_entry.set_width_chars(22);
        top_bar.append(&search_entry);

        let default_format_dd = gtk4::DropDown::from_strings(&["Direct", "Markdown", "HTML"]);
        default_format_dd.set_selected(0);
        default_format_dd.set_tooltip_text(Some("Default Copy Link Format"));
        top_bar.append(&default_format_dd);

        let upload_btn = gtk4::Button::with_label("Upload File…");
        upload_btn.add_css_class("snapshotty-pill-primary");
        top_bar.append(&upload_btn);

        root.append(&top_bar);

        // Sub-header: Storage usage meter + Refresh Usage + Count summary
        let usage_strip = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        usage_strip.set_margin_start(16);
        usage_strip.set_margin_end(16);
        usage_strip.set_margin_top(10);
        usage_strip.set_margin_bottom(8);

        let usage_label = gtk4::Label::new(Some("Bucket Usage: Not queried yet"));
        usage_label.add_css_class("snapshotty-muted");
        usage_label.set_halign(gtk4::Align::Start);
        usage_strip.append(&usage_label);

        let usage_bar = gtk4::LevelBar::for_interval(0.0, 1.0);
        usage_bar.set_value(0.0);
        usage_bar.set_size_request(180, 10);
        usage_bar.set_valign(gtk4::Align::Center);
        usage_strip.append(&usage_bar);

        let refresh_usage_btn = gtk4::Button::with_label("Refresh Usage");
        refresh_usage_btn.add_css_class("snapshotty-pill");
        usage_strip.append(&refresh_usage_btn);

        let usage_spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        usage_spacer.set_hexpand(true);
        usage_strip.append(&usage_spacer);

        let count_label = gtk4::Label::new(Some("0 uploads"));
        count_label.add_css_class("snapshotty-muted");
        usage_strip.append(&count_label);

        root.append(&usage_strip);

        // Main stack: scrollable list vs empty state
        let stack = gtk4::Stack::new();
        stack.set_vexpand(true);
        stack.set_hexpand(true);

        let scroller = gtk4::ScrolledWindow::new();
        scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        scroller.set_vexpand(true);

        let cards_box = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        cards_box.set_margin_start(16);
        cards_box.set_margin_end(16);
        cards_box.set_margin_top(6);
        cards_box.set_margin_bottom(18);
        scroller.set_child(Some(&cards_box));

        let empty_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        empty_box.set_valign(gtk4::Align::Center);
        empty_box.set_halign(gtk4::Align::Center);
        let empty_title = gtk4::Label::new(Some("No Cloud Uploads Found"));
        let empty_sub = gtk4::Label::new(Some(
            "Upload captures from Quick Access, Annotate, or click “Upload File…” above.",
        ));
        empty_sub.add_css_class("snapshotty-muted");
        empty_box.append(&empty_title);
        empty_box.append(&empty_sub);

        stack.add_named(&scroller, Some("list"));
        stack.add_named(&empty_box, Some("empty"));
        stack.set_visible_child_name("empty");

        root.append(&stack);
        window.set_child(Some(&root));

        let this = Rc::new(Self {
            ctx,
            usage_service: Arc::new(CloudUsageService::new()),
            window,
            filter_buttons: RefCell::new(filter_buttons),
            active_filter: Cell::new(ProviderFilter::All),
            search_entry,
            usage_label,
            usage_bar,
            refresh_usage_btn,
            upload_btn,
            default_format_dd,
            count_label,
            cards_box,
            empty_box,
            stack,
        });

        this.wire_signals();
        this
    }

    pub fn present(self: &Rc<Self>) {
        self.reload_records();
        self.refresh_usage(false);
        self.window.present();
    }

    fn wire_signals(self: &Rc<Self>) {
        // Provider filter buttons
        for (kind, btn) in self.filter_buttons.borrow().iter() {
            let kind = *kind;
            let weak = Rc::downgrade(self);
            btn.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.active_filter.set(kind);
                    this.sync_filter_button_styles();
                    this.reload_records();
                }
            });
        }

        // Search entry with 150ms debounce
        let debounce_source: Rc<Cell<Option<glib::SourceId>>> = Rc::new(Cell::new(None));
        {
            let weak = Rc::downgrade(self);
            let debounce_source = debounce_source.clone();
            self.search_entry.connect_search_changed(move |_| {
                if let Some(prev) = debounce_source.take() {
                    prev.remove();
                }
                let weak_inner = weak.clone();
                let debounce_inner = debounce_source.clone();
                let id = glib::timeout_add_local_once(Duration::from_millis(150), move || {
                    debounce_inner.set(None);
                    if let Some(this) = weak_inner.upgrade() {
                        this.reload_records();
                    }
                });
                debounce_source.set(Some(id));
            });
        }

        // Default link format selector
        {
            let weak = Rc::downgrade(self);
            self.default_format_dd.connect_selected_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.reload_records();
                }
            });
        }

        // Refresh Usage button
        {
            let weak = Rc::downgrade(self);
            self.refresh_usage_btn.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.refresh_usage(true);
                }
            });
        }

        // Upload File... picker button
        {
            let weak = Rc::downgrade(self);
            self.upload_btn.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.prompt_and_upload_file();
                }
            });
        }

        // Escape closes window cleanly
        let key_ctrl = gtk4::EventControllerKey::new();
        {
            let win = self.window.clone();
            key_ctrl.connect_key_pressed(move |_ctrl, keyval, _code, _state| {
                if keyval == gdk::Key::Escape {
                    win.set_visible(false);
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        self.window.add_controller(key_ctrl);
    }

    fn sync_filter_button_styles(&self) {
        let active = self.active_filter.get();
        for (kind, btn) in self.filter_buttons.borrow().iter() {
            btn.remove_css_class("snapshotty-pill-primary");
            btn.remove_css_class("snapshotty-pill");
            if *kind == active {
                btn.add_css_class("snapshotty-pill-primary");
            } else {
                btn.add_css_class("snapshotty-pill");
            }
        }
    }

    fn prompt_and_upload_file(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::new();
        dialog.set_title("Select File to Upload");
        let weak = Rc::downgrade(self);
        dialog.open(
            Some(&self.window),
            gtk4::gio::Cancellable::NONE,
            move |res| {
                let Ok(file) = res else {
                    return;
                };
                let Some(path) = file.path() else {
                    return;
                };
                let Some(this) = weak.upgrade() else {
                    return;
                };
                this.run_background_upload(path);
            },
        );
    }

    fn run_background_upload(self: &Rc<Self>, path: PathBuf) {
        self.upload_btn.set_sensitive(false);
        self.upload_btn.set_label("Uploading…");

        let ctx = self.ctx.clone();
        let (tx, rx) = mpsc::channel::<Result<CloudUploadResult>>();
        std::thread::spawn(move || {
            let res = upload_file_with_configured_provider(&ctx, &path);
            let _ = tx.send(res);
        });

        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(40), move || match rx.try_recv() {
            Ok(outcome) => {
                if let Some(this) = weak.upgrade() {
                    this.upload_btn.set_sensitive(true);
                    this.upload_btn.set_label("Upload File…");
                    match outcome {
                        Ok(uploaded) => {
                            this.usage_service.invalidate_cache();
                            this.reload_records();
                            this.refresh_usage(true);
                            this.ctx.dispatch(AppAction::ShowToast {
                                title: "Uploaded to Cloud".to_string(),
                                body: Some(uploaded.public_url),
                                is_error: false,
                            });
                        }
                        Err(err) => {
                            this.ctx.dispatch(AppAction::ShowToast {
                                title: "Cloud Upload Failed".to_string(),
                                body: Some(err.to_string()),
                                is_error: true,
                            });
                        }
                    }
                }
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                if let Some(this) = weak.upgrade() {
                    this.upload_btn.set_sensitive(true);
                    this.upload_btn.set_label("Upload File…");
                }
                glib::ControlFlow::Break
            }
        });
    }

    fn refresh_usage(self: &Rc<Self>, force_refresh: bool) {
        let prefs = self.ctx.prefs();
        let config = build_cloud_config(&prefs.cloud);
        if !config.provider_type.uses_object_storage() {
            self.usage_label.set_text(&format!(
                "Active Provider: {} (bucket usage meter applies to S3 / R2)",
                config.provider_type.display_name()
            ));
            self.usage_bar.set_value(0.0);
            return;
        }

        let creds = load_cloud_credentials(&self.ctx.secrets);
        if !config.is_valid()
            || creds.access_key.trim().is_empty()
            || creds.secret_key.trim().is_empty()
        {
            self.usage_label.set_text(&format!(
                "{}: Configure credentials in Preferences to view storage usage",
                config.provider_type.display_name()
            ));
            self.usage_bar.set_value(0.0);
            return;
        }

        if !force_refresh && let Some(cached) = self.usage_service.get_cached(&config) {
            self.apply_usage_info(&cached);
            return;
        }

        self.refresh_usage_btn.set_sensitive(false);
        self.usage_label.set_text("Refreshing bucket usage…");

        let svc = self.usage_service.clone();
        let access_key = creds.access_key;
        let secret_key = creds.secret_key;
        let (tx, rx) = mpsc::channel::<std::result::Result<CloudUsageInfo, String>>();

        std::thread::spawn(move || {
            let res = svc
                .fetch_usage(&config, access_key.trim(), secret_key.trim(), force_refresh)
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
        });

        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(45), move || match rx.try_recv() {
            Ok(res) => {
                if let Some(this) = weak.upgrade() {
                    this.refresh_usage_btn.set_sensitive(true);
                    match res {
                        Ok(info) => this.apply_usage_info(&info),
                        Err(msg) => {
                            this.usage_label
                                .set_text(&format!("Usage check failed: {msg}"));
                            this.usage_bar.set_value(0.0);
                        }
                    }
                }
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                if let Some(this) = weak.upgrade() {
                    this.refresh_usage_btn.set_sensitive(true);
                }
                glib::ControlFlow::Break
            }
        });
    }

    fn apply_usage_info(&self, info: &CloudUsageInfo) {
        let free_cap = match info.provider_type {
            CloudProviderType::CloudflareR2 => CloudUsageService::R2_FREE_STORAGE_BYTES,
            _ => CloudUsageService::S3_FREE_STORAGE_BYTES,
        };
        let fraction = (info.total_storage_bytes as f64 / free_cap as f64).clamp(0.0, 1.0);
        self.usage_bar.set_value(fraction);

        let cost = CloudUsageService::estimated_monthly_cost(info);
        let lifecycle = match info.lifecycle_rule_days {
            Some(d) => format!(" · Lifecycle {d}d"),
            None => String::new(),
        };
        self.usage_label.set_text(&format!(
            "{}: {} across {} objects ({cost}{lifecycle})",
            info.provider_type.display_name(),
            info.formatted_storage(),
            info.object_count
        ));
    }

    fn reload_records(self: &Rc<Self>) {
        while let Some(child) = self.cards_box.first_child() {
            self.cards_box.remove(&child);
        }

        let all_records = self.ctx.cloud_history.fetch_all().unwrap_or_default();
        let filter = self.active_filter.get();
        let query = self.search_entry.text().trim().to_ascii_lowercase();

        let filtered: Vec<CloudUploadRecord> = all_records
            .into_iter()
            .filter(|rec| {
                let provider_ok = filter.matches(&rec.provider_type);
                let query_ok = query.is_empty()
                    || rec.file_name.to_ascii_lowercase().contains(&query)
                    || rec.public_url.to_ascii_lowercase().contains(&query)
                    || rec.key.to_ascii_lowercase().contains(&query);
                provider_ok && query_ok
            })
            .collect();

        let total_bytes: u64 = filtered.iter().map(|r| r.file_size).sum();
        self.count_label.set_text(&format!(
            "{} {} · {}",
            filtered.len(),
            if filtered.len() == 1 {
                "upload"
            } else {
                "uploads"
            },
            format_byte_count(total_bytes)
        ));

        if filtered.is_empty() {
            self.stack.set_visible_child_name("empty");
            let _ = &self.empty_box;
            return;
        }

        let default_fmt_idx = self.default_format_dd.selected();
        for record in filtered {
            let card = self.build_record_card(record, default_fmt_idx);
            self.cards_box.append(&card);
        }
        self.stack.set_visible_child_name("list");
    }

    fn build_record_card(
        self: &Rc<Self>,
        record: CloudUploadRecord,
        default_format_idx: u32,
    ) -> gtk4::Box {
        let card = gtk4::Box::new(gtk4::Orientation::Horizontal, 14);
        card.add_css_class("snapshotty-glass-card");
        card.set_margin_top(2);
        card.set_margin_bottom(2);

        // Thumbnail frame (120x84)
        let thumb_frame = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        thumb_frame.set_size_request(120, 84);
        thumb_frame.set_margin_start(10);
        thumb_frame.set_margin_top(10);
        thumb_frame.set_margin_bottom(10);
        thumb_frame.set_valign(gtk4::Align::Center);

        if let Some(thumb_path) = record.thumbnail_path(&self.ctx.paths)
            && let Some(tex) = load_texture_from_path(&thumb_path)
        {
            let pic = gtk4::Picture::new();
            pic.set_paintable(Some(&tex));
            pic.set_content_fit(gtk4::ContentFit::Cover);
            pic.set_can_shrink(true);
            pic.set_size_request(120, 84);
            thumb_frame.append(&pic);
        } else {
            let fallback = gtk4::Label::new(Some(if record.is_image_type() {
                "IMAGE"
            } else {
                "VIDEO / FILE"
            }));
            fallback.add_css_class("snapshotty-keycap");
            fallback.set_valign(gtk4::Align::Center);
            fallback.set_halign(gtk4::Align::Center);
            fallback.set_vexpand(true);
            thumb_frame.append(&fallback);
        }
        card.append(&thumb_frame);

        // Metadata column
        let meta_col = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        meta_col.set_hexpand(true);
        meta_col.set_valign(gtk4::Align::Center);
        meta_col.set_margin_top(10);
        meta_col.set_margin_bottom(10);

        let title_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let name_label = gtk4::Label::new(Some(&record.file_name));
        name_label.set_ellipsize(pango::EllipsizeMode::Middle);
        name_label.set_max_width_chars(38);
        name_label.set_halign(gtk4::Align::Start);
        title_row.append(&name_label);

        let provider_badge = gtk4::Label::new(Some(provider_badge_label(&record.provider_type)));
        provider_badge.add_css_class("snapshotty-keycap");
        title_row.append(&provider_badge);

        let (exp_text, is_expired) = format_expiration_status(&record);
        let exp_badge = gtk4::Label::new(Some(&exp_text));
        exp_badge.add_css_class(if is_expired {
            "snapshotty-muted"
        } else {
            "snapshotty-keycap"
        });
        title_row.append(&exp_badge);

        meta_col.append(&title_row);

        let local_ts = record
            .uploaded_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        let detail_text = format!(
            "{} · Uploaded {} · {}",
            format_byte_count(record.file_size),
            local_ts,
            record.public_url
        );
        let detail_label = gtk4::Label::new(Some(&detail_text));
        detail_label.add_css_class("snapshotty-muted");
        detail_label.set_ellipsize(pango::EllipsizeMode::End);
        detail_label.set_halign(gtk4::Align::Start);
        meta_col.append(&detail_label);

        card.append(&meta_col);

        // Actions column: Link format selector + Copy Link + Open in Browser + Delete
        let actions_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        actions_row.set_valign(gtk4::Align::Center);
        actions_row.set_margin_end(12);

        let format_dd = gtk4::DropDown::from_strings(&["Direct", "Markdown", "HTML"]);
        format_dd.set_selected(default_format_idx);
        actions_row.append(&format_dd);

        let copy_btn = gtk4::Button::with_label("Copy Link");
        copy_btn.add_css_class("snapshotty-pill");
        {
            let url = record.public_url.clone();
            let fname = record.file_name.clone();
            let is_img = record.is_image_type();
            let dd = format_dd.clone();
            let ctx = self.ctx.clone();
            copy_btn.connect_clicked(move |btn| {
                let fmt = UiLinkFormat::from_index(dd.selected()).to_cloud_format();
                let formatted =
                    CloudShareService::format_link_with_media_kind(&fmt, &url, &fname, is_img);
                if SystemClipboard::copy_text(&formatted).is_ok() {
                    ctx.play_sound("copy");
                    btn.set_label("Copied!");
                    let btn_reset = btn.clone();
                    glib::timeout_add_local_once(Duration::from_millis(1200), move || {
                        btn_reset.set_label("Copy Link");
                    });
                }
            });
        }
        actions_row.append(&copy_btn);

        let open_btn = gtk4::Button::with_label("Open in Browser");
        open_btn.add_css_class("snapshotty-pill");
        {
            let url = record.public_url.clone();
            let delete_url = record.delete_url.clone();
            open_btn.set_tooltip_text(Some(
                delete_url
                    .as_deref()
                    .map(|_| "Open public URL in default browser")
                    .unwrap_or("Open public URL in default browser"),
            ));
            open_btn.connect_clicked(move |_| {
                AppContext::open_url(&url);
            });
        }
        actions_row.append(&open_btn);

        let delete_btn = gtk4::Button::with_label("Delete");
        delete_btn.add_css_class("snapshotty-pill-destructive");
        {
            let weak = Rc::downgrade(self);
            let record_for_del = record.clone();
            delete_btn.connect_clicked(move |btn| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                btn.set_sensitive(false);
                btn.set_label("Deleting…");

                let ctx = this.ctx.clone();
                let rec = record_for_del.clone();
                let (tx, rx) = mpsc::channel::<Result<()>>();
                std::thread::spawn(move || {
                    let res = delete_remote_cloud_record(&ctx, &rec);
                    let _ = tx.send(res);
                });

                let weak_inner = Rc::downgrade(&this);
                let btn_clone = btn.clone();
                let delete_url = record_for_del.delete_url.clone();
                let supports_remote_delete = record_for_del.provider_type.supports_remote_delete();
                glib::timeout_add_local(Duration::from_millis(40), move || match rx.try_recv() {
                    Ok(res) => {
                        if let Some(win_rc) = weak_inner.upgrade() {
                            match res {
                                Ok(()) => {
                                    if let Some(ref del_url) = delete_url
                                        && !supports_remote_delete
                                    {
                                        AppContext::open_url(del_url);
                                    }
                                    win_rc.usage_service.invalidate_cache();
                                    win_rc.reload_records();
                                }
                                Err(err) => {
                                    btn_clone.set_sensitive(true);
                                    btn_clone.set_label("Delete");
                                    win_rc.ctx.dispatch(AppAction::ShowToast {
                                        title: "Cloud Delete Failed".to_string(),
                                        body: Some(err.to_string()),
                                        is_error: true,
                                    });
                                }
                            }
                        }
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                });
            });
        }
        actions_row.append(&delete_btn);

        card.append(&actions_row);
        card
    }
}
