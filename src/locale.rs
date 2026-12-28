//! Localizable UI string catalog (`SPEC-PORTAL-001` FR-PORTAL-010).
//!
//! Locale resolution follows `SPEC-DM-001` FR-DM-018: `LC_ALL`, then
//! `LC_MESSAGES`, then `LANG`; values such as `ja_JP.UTF-8` normalize to `ja`,
//! and `C`/`POSIX`/unsupported values fall back to English.

/// Supported locales with screenshot overlay catalogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    En,
    Ja,
}

/// User-visible strings for the screenshot overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenshotStrings {
    pub title: &'static str,
    pub select_area: &'static str,
    pub full_screen: &'static str,
    pub cancel: &'static str,
    pub area_hint: &'static str,
}

const EN: ScreenshotStrings = ScreenshotStrings {
    title: "Take a screenshot",
    select_area: "Select Area",
    full_screen: "Full Screen",
    cancel: "Cancel",
    area_hint: "Drag to select an area. Press Esc to cancel.",
};

const JA: ScreenshotStrings = ScreenshotStrings {
    title: "スクリーンショットを撮影",
    select_area: "範囲を選択",
    full_screen: "全画面",
    cancel: "キャンセル",
    area_hint: "ドラッグして範囲を選択してください。Esc でキャンセルします。",
};

impl ScreenshotStrings {
    pub fn for_locale(locale: Locale) -> Self {
        match locale {
            Locale::En => EN,
            Locale::Ja => JA,
        }
    }
}

/// Normalizes a raw locale environment value to a supported catalog locale.
pub fn locale_from_env_value(value: &str) -> Locale {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Locale::En;
    }
    let language = trimmed
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .split(['_', '-'])
        .next()
        .unwrap_or("");
    if language.eq_ignore_ascii_case("ja") {
        Locale::Ja
    } else {
        Locale::En
    }
}

/// Resolves the effective locale from environment variables using the
/// FR-DM-018 precedence (`LC_ALL` > `LC_MESSAGES` > `LANG`).
pub fn resolve_locale(env: impl Fn(&str) -> Option<String>) -> Locale {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(value) = env(key)
            && !value.is_empty()
        {
            return locale_from_env_value(&value);
        }
    }
    Locale::En
}

/// Resolves the effective locale from the current process environment.
pub fn current_locale() -> Locale {
    resolve_locale(|key| std::env::var(key).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-PORTAL-010 — English and Japanese catalogs provide all overlay
    /// strings with non-empty translations.
    #[test]
    fn catalogs_cover_required_strings() {
        let en = ScreenshotStrings::for_locale(Locale::En);
        let ja = ScreenshotStrings::for_locale(Locale::Ja);
        for strings in [en, ja] {
            assert!(!strings.title.is_empty());
            assert!(!strings.select_area.is_empty());
            assert!(!strings.full_screen.is_empty());
            assert!(!strings.cancel.is_empty());
            assert!(!strings.area_hint.is_empty());
        }
        assert_ne!(en.select_area, ja.select_area);
        assert_ne!(en.cancel, ja.cancel);
    }

    /// REQ: FR-PORTAL-010 — locale parsing normalizes forms and unsupported or
    /// C/POSIX values fall back to English.
    #[test]
    fn locale_value_normalization_and_fallback() {
        for value in ["ja", "ja_JP", "ja_JP.UTF-8", "ja-JP", "JA"] {
            assert_eq!(locale_from_env_value(value), Locale::Ja, "{value}");
        }
        for value in ["en_US.UTF-8", "C", "POSIX", "fr_FR.UTF-8", "", "  "] {
            assert_eq!(locale_from_env_value(value), Locale::En, "{value}");
        }
    }

    /// REQ: FR-PORTAL-010 — environment precedence is LC_ALL, LC_MESSAGES,
    /// then LANG.
    #[test]
    fn locale_environment_precedence() {
        let env = |key: &str| match key {
            "LC_ALL" => Some("ja_JP.UTF-8".to_owned()),
            "LC_MESSAGES" => Some("en_US.UTF-8".to_owned()),
            "LANG" => Some("en_US.UTF-8".to_owned()),
            _ => None,
        };
        assert_eq!(resolve_locale(env), Locale::Ja);

        let env = |key: &str| match key {
            "LC_ALL" => Some(String::new()),
            "LC_MESSAGES" => Some("ja_JP.UTF-8".to_owned()),
            "LANG" => Some("en_US.UTF-8".to_owned()),
            _ => None,
        };
        assert_eq!(resolve_locale(env), Locale::Ja);

        let env = |key: &str| match key {
            "LANG" => Some("ja_JP.UTF-8".to_owned()),
            _ => None,
        };
        assert_eq!(resolve_locale(env), Locale::Ja);

        let env = |_: &str| None;
        assert_eq!(resolve_locale(env), Locale::En);
    }
}
