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

/// Localized strings for the FileChooser and Access dialogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogStrings {
    pub open_file_title: &'static str,
    pub save_file_title: &'static str,
    pub select_folder_title: &'static str,
    pub open_action: &'static str,
    pub save_action: &'static str,
    pub select_action: &'static str,
    pub cancel: &'static str,
    pub replace: &'static str,
    pub replace_title: &'static str,
    pub replace_message: &'static str,
    pub home: &'static str,
    pub desktop: &'static str,
    pub documents: &'static str,
    pub downloads: &'static str,
    pub music: &'static str,
    pub pictures: &'static str,
    pub videos: &'static str,
    pub templates: &'static str,
    pub public_share: &'static str,
    pub all_files: &'static str,
    pub show_hidden: &'static str,
    pub location: &'static str,
    pub filename: &'static str,
    pub untitled: &'static str,
    pub loading: &'static str,
    pub empty_directory: &'static str,
    pub listing_error: &'static str,
    pub name_column: &'static str,
    pub size_column: &'static str,
    pub modified_column: &'static str,
    pub selected_none: &'static str,
    pub invalid_location: &'static str,
    pub invalid_filename: &'static str,
    pub target_is_directory: &'static str,
    pub deny: &'static str,
    pub grant: &'static str,
    pub yes: &'static str,
    pub no: &'static str,
    pub access_default_title: &'static str,
    pub access_default_subtitle: &'static str,
    pub location_placeholder: &'static str,
    pub filename_placeholder: &'static str,
}

const DIALOG_EN: DialogStrings = DialogStrings {
    open_file_title: "Open File",
    save_file_title: "Save File",
    select_folder_title: "Select Folder",
    open_action: "Open",
    save_action: "Save",
    select_action: "Select",
    cancel: "Cancel",
    replace: "Replace",
    replace_title: "Replace existing file?",
    replace_message: "A file with that name already exists. Replacing it will overwrite it.",
    home: "Home",
    desktop: "Desktop",
    documents: "Documents",
    downloads: "Downloads",
    music: "Music",
    pictures: "Pictures",
    videos: "Videos",
    templates: "Templates",
    public_share: "Public",
    all_files: "All files",
    show_hidden: "Show hidden files",
    location: "Location",
    filename: "File name",
    untitled: "Untitled",
    loading: "Loading\u{2026}",
    empty_directory: "This folder is empty.",
    listing_error: "Could not open this folder.",
    name_column: "Name",
    size_column: "Size",
    modified_column: "Modified",
    selected_none: "No selection",
    invalid_location: "That location is not an accessible folder.",
    invalid_filename: "Enter a valid file name without path separators.",
    target_is_directory: "A folder with that name already exists.",
    deny: "Deny",
    grant: "Grant",
    yes: "Yes",
    no: "No",
    access_default_title: "Permission request",
    access_default_subtitle: "An application is requesting access.",
    location_placeholder: "Enter a folder path",
    filename_placeholder: "Enter a file name",
};

const DIALOG_JA: DialogStrings = DialogStrings {
    open_file_title: "ファイルを開く",
    save_file_title: "ファイルを保存",
    select_folder_title: "フォルダーを選択",
    open_action: "開く",
    save_action: "保存",
    select_action: "選択",
    cancel: "キャンセル",
    replace: "置き換える",
    replace_title: "既存のファイルを置き換えますか？",
    replace_message: "同じ名前のファイルがすでに存在します。置き換えると上書きされます。",
    home: "ホーム",
    desktop: "デスクトップ",
    documents: "ドキュメント",
    downloads: "ダウンロード",
    music: "ミュージック",
    pictures: "ピクチャ",
    videos: "ビデオ",
    templates: "テンプレート",
    public_share: "共有",
    all_files: "すべてのファイル",
    show_hidden: "隠しファイルを表示",
    location: "場所",
    filename: "ファイル名",
    untitled: "名称未設定",
    loading: "読み込み中\u{2026}",
    empty_directory: "このフォルダーは空です。",
    listing_error: "このフォルダーを開けませんでした。",
    name_column: "名前",
    size_column: "サイズ",
    modified_column: "更新日時",
    selected_none: "選択なし",
    invalid_location: "その場所はアクセスできるフォルダーではありません。",
    invalid_filename: "パス区切りを含まない有効なファイル名を入力してください。",
    target_is_directory: "同じ名前のフォルダーがすでに存在します。",
    deny: "拒否",
    grant: "許可",
    yes: "はい",
    no: "いいえ",
    access_default_title: "権限の確認",
    access_default_subtitle: "アプリケーションがアクセスを要求しています。",
    location_placeholder: "フォルダーのパスを入力",
    filename_placeholder: "ファイル名を入力",
};

impl DialogStrings {
    pub fn for_locale(locale: Locale) -> Self {
        match locale {
            Locale::En => DIALOG_EN,
            Locale::Ja => DIALOG_JA,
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

        let en = DialogStrings::for_locale(Locale::En);
        let ja = DialogStrings::for_locale(Locale::Ja);
        for strings in [en, ja] {
            for value in [
                strings.open_file_title,
                strings.save_file_title,
                strings.open_action,
                strings.save_action,
                strings.cancel,
                strings.replace,
                strings.home,
                strings.all_files,
                strings.show_hidden,
                strings.empty_directory,
                strings.listing_error,
                strings.invalid_location,
                strings.invalid_filename,
                strings.deny,
                strings.grant,
                strings.yes,
                strings.no,
            ] {
                assert!(!value.is_empty());
            }
        }
        assert_ne!(en.home, ja.home);
        assert_ne!(en.grant, ja.grant);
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
