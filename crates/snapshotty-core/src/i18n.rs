use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

/// All 11 supported application locales (`System` + 11 languages).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AppLanguage {
    #[default]
    System,
    En,
    Vi,
    ZhHans,
    ZhHant,
    Es,
    Ja,
    Ko,
    Ru,
    Fr,
    De,
    He,
}

impl AppLanguage {
    pub const ALL: [Self; 12] = [
        Self::System,
        Self::En,
        Self::Vi,
        Self::ZhHans,
        Self::ZhHant,
        Self::Es,
        Self::Ja,
        Self::Ko,
        Self::Ru,
        Self::Fr,
        Self::De,
        Self::He,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::En => "en",
            Self::Vi => "vi",
            Self::ZhHans => "zh-Hans",
            Self::ZhHant => "zh-Hant",
            Self::Es => "es",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::Ru => "ru",
            Self::Fr => "fr",
            Self::De => "de",
            Self::He => "he",
        }
    }

    pub fn native_name(self) -> &'static str {
        match self {
            Self::System => "System Default",
            Self::En => "English",
            Self::Vi => "Tiếng Việt",
            Self::ZhHans => "简体中文",
            Self::ZhHant => "繁體中文",
            Self::Es => "Español",
            Self::Ja => "日本語",
            Self::Ko => "한국어",
            Self::Ru => "Русский",
            Self::Fr => "Français",
            Self::De => "Deutsch",
            Self::He => "עברית",
        }
    }

    pub fn native_greeting(self) -> &'static str {
        match self {
            Self::System | Self::En => "Hello",
            Self::Vi => "Xin chào",
            Self::ZhHans => "你好，欢迎",
            Self::ZhHant => "你好，歡迎",
            Self::Es => "Hola",
            Self::Ja => "ようこそ",
            Self::Ko => "안녕하세요",
            Self::Ru => "Привет",
            Self::Fr => "Bonjour",
            Self::De => "Hallo",
            Self::He => "שלום",
        }
    }

    pub fn from_code(s: &str) -> Self {
        let lower = s.trim().to_ascii_lowercase();
        if lower == "system" || lower == "auto" || lower.is_empty() {
            return Self::System;
        }
        if lower.starts_with("vi") {
            Self::Vi
        } else if lower == "zh-hant" || lower == "zh-tw" || lower == "zh-hk" {
            Self::ZhHant
        } else if lower.starts_with("zh") {
            Self::ZhHans
        } else if lower.starts_with("es") {
            Self::Es
        } else if lower.starts_with("ja") {
            Self::Ja
        } else if lower.starts_with("ko") {
            Self::Ko
        } else if lower.starts_with("ru") {
            Self::Ru
        } else if lower.starts_with("fr") {
            Self::Fr
        } else if lower.starts_with("de") {
            Self::De
        } else if lower.starts_with("he") || lower.starts_with("iw") {
            Self::He
        } else {
            Self::En
        }
    }

    pub fn resolved(self) -> Self {
        if self != Self::System {
            return self;
        }
        let env_lang = std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LC_MESSAGES"))
            .or_else(|_| std::env::var("LANG"))
            .unwrap_or_else(|_| "en".to_string());
        let lang = Self::from_code(&env_lang);
        if lang == Self::System { Self::En } else { lang }
    }
}

pub struct L10n;

static ACTIVE_LANG: OnceLock<RwLock<AppLanguage>> = OnceLock::new();
static CATALOG: OnceLock<HashMap<(&'static str, &'static str), &'static str>> = OnceLock::new();

fn active_lock() -> &'static RwLock<AppLanguage> {
    ACTIVE_LANG.get_or_init(|| RwLock::new(AppLanguage::System))
}

fn catalog() -> &'static HashMap<(&'static str, &'static str), &'static str> {
    CATALOG.get_or_init(build_catalog)
}

impl L10n {
    pub fn set_language(lang: AppLanguage) {
        if let Ok(mut g) = active_lock().write() {
            *g = lang;
        }
    }

    pub fn current_language() -> AppLanguage {
        active_lock()
            .read()
            .map(|g| *g)
            .unwrap_or(AppLanguage::System)
    }

    pub fn tr(key: &str) -> String {
        Self::tr_for(Self::current_language(), key)
    }

    pub fn tr_for(lang: AppLanguage, key: &str) -> String {
        let resolved = lang.resolved();
        let cat = catalog();
        if let Some(val) = cat.get(&(resolved.code(), key)) {
            return (*val).to_string();
        }
        if let Some(val) = cat.get(&("en", key)) {
            return (*val).to_string();
        }
        key.to_string()
    }
}

fn build_catalog() -> HashMap<(&'static str, &'static str), &'static str> {
    let mut m: HashMap<(&'static str, &'static str), &'static str> = HashMap::new();
    let entries: &[(&str, &str, &str)] = &[
        // English
        ("en", "menu.capture_area", "Capture Area"),
        (
            "en",
            "menu.capture_area_annotate",
            "Capture Area & Annotate",
        ),
        ("en", "menu.capture_application", "Capture Window"),
        ("en", "menu.capture_fullscreen", "Capture Fullscreen"),
        ("en", "menu.capture_active_window", "Capture Active Window"),
        ("en", "menu.scrolling_capture", "Scrolling Capture"),
        ("en", "menu.capture_ocr", "Capture Text (OCR)"),
        ("en", "menu.capture_translate", "Snip to Translate"),
        ("en", "menu.capture_smart_element", "Capture Smart Element"),
        ("en", "menu.capture_object_cutout", "Object Cutout"),
        ("en", "menu.record_area", "Record Area"),
        ("en", "menu.record_screen", "Record Screen"),
        ("en", "menu.record_application", "Record Window"),
        ("en", "menu.stop_recording", "Stop Recording"),
        ("en", "menu.pause_recording", "Pause Recording"),
        ("en", "menu.resume_recording", "Resume Recording"),
        ("en", "menu.automations", "Automations"),
        ("en", "menu.open_annotate", "Open Annotate"),
        ("en", "menu.combine_images", "Combine Images"),
        ("en", "menu.edit_video", "Video Editor"),
        ("en", "menu.cloud_uploads", "Cloud Uploads"),
        ("en", "menu.open_history", "Capture History"),
        ("en", "menu.pick_color", "Pick Color"),
        ("en", "menu.measure_screen", "Measure Screen"),
        ("en", "menu.shortcut_list", "Keyboard Shortcuts"),
        ("en", "menu.preferences", "Preferences…"),
        ("en", "menu.check_updates", "Check for Updates…"),
        ("en", "menu.quit", "Quit Snapshotty"),
        ("en", "ocr.copied_title", "Text has been copied"),
        ("en", "ocr.no_text", "No Text Detected"),
        ("en", "ocr.failed", "OCR Failed"),
        ("en", "qa.copy", "Copy"),
        ("en", "qa.save", "Save"),
        ("en", "qa.open", "Show in Folder"),
        ("en", "qa.edit", "Edit"),
        ("en", "qa.upload", "Upload"),
        ("en", "qa.pin", "Pin"),
        ("en", "qa.optimize", "Optimize"),
        ("en", "qa.collapse", "Collapse"),
        ("en", "qa.delete", "Delete"),
        ("en", "qa.dismiss", "Close"),
        ("en", "common.cancel", "Cancel"),
        ("en", "common.done", "Done"),
        ("en", "common.continue", "Continue"),
        ("en", "common.save", "Save"),
        ("en", "common.reset", "Reset"),
        ("en", "onboarding.welcome", "Welcome to Snapshotty"),
        (
            "en",
            "onboarding.subtitle",
            "Native screenshots, screen recording, annotation, and automation.",
        ),
        // Vietnamese
        ("vi", "menu.capture_area", "Chụp vùng"),
        ("vi", "menu.capture_fullscreen", "Chụp toàn màn hình"),
        ("vi", "menu.record_screen", "Quay màn hình"),
        ("vi", "menu.preferences", "Cài đặt…"),
        ("vi", "menu.quit", "Thoát Snapshotty"),
        ("vi", "ocr.copied_title", "Đã sao chép văn bản"),
        ("vi", "ocr.no_text", "Không phát hiện văn bản"),
        ("vi", "common.cancel", "Hủy"),
        ("vi", "common.done", "Xong"),
        ("vi", "onboarding.welcome", "Chào mừng đến với Snapshotty"),
        // Simplified Chinese
        ("zh-Hans", "menu.capture_area", "区域截图"),
        ("zh-Hans", "menu.capture_fullscreen", "全屏截图"),
        ("zh-Hans", "menu.record_screen", "录屏"),
        ("zh-Hans", "menu.preferences", "偏好设置…"),
        ("zh-Hans", "menu.quit", "退出 Snapshotty"),
        ("zh-Hans", "ocr.copied_title", "文本已复制"),
        ("zh-Hans", "common.cancel", "取消"),
        ("zh-Hans", "common.done", "完成"),
        ("zh-Hans", "onboarding.welcome", "欢迎使用 Snapshotty"),
        // Traditional Chinese
        ("zh-Hant", "menu.capture_area", "區域截圖"),
        ("zh-Hant", "menu.capture_fullscreen", "全螢幕截圖"),
        ("zh-Hant", "menu.record_screen", "螢幕錄影"),
        ("zh-Hant", "menu.preferences", "偏好設定…"),
        ("zh-Hant", "menu.quit", "結束 Snapshotty"),
        ("zh-Hant", "ocr.copied_title", "已複製文字"),
        ("zh-Hant", "common.cancel", "取消"),
        ("zh-Hant", "common.done", "完成"),
        ("zh-Hant", "onboarding.welcome", "歡迎使用 Snapshotty"),
        // Spanish
        ("es", "menu.capture_area", "Capturar área"),
        (
            "es",
            "menu.capture_fullscreen",
            "Capturar pantalla completa",
        ),
        ("es", "menu.record_screen", "Grabar pantalla"),
        ("es", "menu.preferences", "Preferencias…"),
        ("es", "menu.quit", "Salir de Snapshotty"),
        ("es", "ocr.copied_title", "Texto copiado"),
        ("es", "common.cancel", "Cancelar"),
        ("es", "common.done", "Listo"),
        ("es", "onboarding.welcome", "Bienvenido a Snapshotty"),
        // Japanese
        ("ja", "menu.capture_area", "範囲をキャプチャ"),
        ("ja", "menu.capture_fullscreen", "全画面をキャプチャ"),
        ("ja", "menu.record_screen", "画面を録画"),
        ("ja", "menu.preferences", "設定…"),
        ("ja", "menu.quit", "Snapshotty を終了"),
        ("ja", "ocr.copied_title", "テキストをコピーしました"),
        ("ja", "common.cancel", "キャンセル"),
        ("ja", "common.done", "完了"),
        ("ja", "onboarding.welcome", "Snapshotty へようこそ"),
        // Korean
        ("ko", "menu.capture_area", "영역 캡처"),
        ("ko", "menu.capture_fullscreen", "전체 화면 캡처"),
        ("ko", "menu.record_screen", "화면 녹화"),
        ("ko", "menu.preferences", "설정…"),
        ("ko", "menu.quit", "Snapshotty 종료"),
        ("ko", "ocr.copied_title", "텍스트가 복사되었습니다"),
        ("ko", "common.cancel", "취소"),
        ("ko", "common.done", "완료"),
        (
            "ko",
            "onboarding.welcome",
            "Snapshotty에 오신 것을 환영합니다",
        ),
        // Russian
        ("ru", "menu.capture_area", "Снимок области"),
        ("ru", "menu.capture_fullscreen", "Снимок всего экрана"),
        ("ru", "menu.record_screen", "Запись экрана"),
        ("ru", "menu.preferences", "Настройки…"),
        ("ru", "menu.quit", "Выйти из Snapshotty"),
        ("ru", "ocr.copied_title", "Текст скопирован"),
        ("ru", "common.cancel", "Отмена"),
        ("ru", "common.done", "Готово"),
        ("ru", "onboarding.welcome", "Добро пожаловать в Snapshotty"),
        // French
        ("fr", "menu.capture_area", "Capturer une zone"),
        ("fr", "menu.capture_fullscreen", "Capturer plein écran"),
        ("fr", "menu.record_screen", "Enregistrer l'écran"),
        ("fr", "menu.preferences", "Préférences…"),
        ("fr", "menu.quit", "Quitter Snapshotty"),
        ("fr", "ocr.copied_title", "Texte copié"),
        ("fr", "common.cancel", "Annuler"),
        ("fr", "common.done", "Terminé"),
        ("fr", "onboarding.welcome", "Bienvenue dans Snapshotty"),
        // German
        ("de", "menu.capture_area", "Bereich aufnehmen"),
        ("de", "menu.capture_fullscreen", "Vollbild aufnehmen"),
        ("de", "menu.record_screen", "Bildschirm aufnehmen"),
        ("de", "menu.preferences", "Einstellungen…"),
        ("de", "menu.quit", "Snapshotty beenden"),
        ("de", "ocr.copied_title", "Text wurde kopiert"),
        ("de", "common.cancel", "Abbrechen"),
        ("de", "common.done", "Fertig"),
        ("de", "onboarding.welcome", "Willkommen bei Snapshotty"),
        // Hebrew
        ("he", "menu.capture_area", "צילום אזור"),
        ("he", "menu.capture_fullscreen", "צילום מסך מלא"),
        ("he", "menu.record_screen", "הקלטת מסך"),
        ("he", "menu.preferences", "הגדרות…"),
        ("he", "menu.quit", "צא מ-Snapshotty"),
        ("he", "ocr.copied_title", "הטקסט הועתק"),
        ("he", "common.cancel", "ביטול"),
        ("he", "common.done", "בוצע"),
        ("he", "onboarding.welcome", "ברוכים הבאים ל-Snapshotty"),
    ];
    for &(lang, key, val) in entries {
        m.insert((lang, key), val);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_ten_locales_resolve_welcome_copy() {
        for lang in AppLanguage::ALL {
            let text = L10n::tr_for(lang, "onboarding.welcome");
            assert!(!text.is_empty());
            assert_ne!(text, "onboarding.welcome");
        }
    }
}
