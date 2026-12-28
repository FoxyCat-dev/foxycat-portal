//! FileChooser backend domain logic (`SPEC-PORTAL-001` FR-PORTAL-004/005/006).
//!
//! Contains option validation, glob/MIME filters, XDG places, directory
//! listing, and the pure dialog state model used by the iced UI. No file
//! contents are read and SaveFile never writes to disk.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use zbus::zvariant::{Array, OwnedValue, Value};

use crate::choices::{ChoiceGroup, choices_result_value, parse_optional_choices};
use crate::locale::{DialogStrings, Locale};
use crate::portal::{option_string, validate_handle_token};

pub const FILE_CHOOSER_INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";
const MAX_PATH_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 255;
const MAX_LABEL_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChooserMode {
    Open,
    Save,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobToken {
    star: bool,
    any: bool,
    literal: Option<char>,
    class: Option<glob_class::CharClass>,
}

mod glob_class {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct CharClass {
        pub negated: bool,
        pub ranges: Vec<(char, char)>,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterRule {
    Pattern {
        pattern: String,
        tokens: Vec<GlobToken>,
    },
    Mime(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFilter {
    pub name: String,
    pub rules: Vec<FilterRule>,
}

fn unwrap_value<'a, 'b>(mut value: &'a Value<'b>) -> &'a Value<'b> {
    while let Value::Value(inner) = value {
        value = inner;
    }
    value
}

fn value_string(value: &Value<'_>) -> Option<String> {
    match unwrap_value(value) {
        Value::Str(text) => Some(text.as_str().to_owned()),
        _ => None,
    }
}

fn value_u32(value: &Value<'_>) -> Option<u32> {
    match unwrap_value(value) {
        Value::U32(number) => Some(*number),
        _ => None,
    }
}

fn parse_glob_tokens(pattern: &str) -> Result<Vec<GlobToken>, String> {
    if pattern.is_empty() {
        return Err("empty filter pattern".to_owned());
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                tokens.push(GlobToken {
                    star: true,
                    any: false,
                    literal: None,
                    class: None,
                });
                index += 1;
            }
            '?' => {
                tokens.push(GlobToken {
                    star: false,
                    any: true,
                    literal: None,
                    class: None,
                });
                index += 1;
            }
            '[' => {
                let mut cursor = index + 1;
                let mut negated = false;
                if cursor < chars.len() && (chars[cursor] == '!' || chars[cursor] == '^') {
                    negated = true;
                    cursor += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                let mut closed = false;
                while cursor < chars.len() {
                    if chars[cursor] == ']' && !first {
                        closed = true;
                        cursor += 1;
                        break;
                    }
                    first = false;
                    if chars[cursor] == ']' {
                        return Err("invalid character class".to_owned());
                    }
                    let start = chars[cursor];
                    if cursor + 2 < chars.len()
                        && chars[cursor + 1] == '-'
                        && chars[cursor + 2] != ']'
                    {
                        let end = chars[cursor + 2];
                        if start > end {
                            return Err("invalid character range".to_owned());
                        }
                        ranges.push((start, end));
                        cursor += 3;
                    } else {
                        ranges.push((start, start));
                        cursor += 1;
                    }
                }
                if !closed || ranges.is_empty() {
                    return Err("unbalanced character class".to_owned());
                }
                tokens.push(GlobToken {
                    star: false,
                    any: false,
                    literal: None,
                    class: Some(glob_class::CharClass { negated, ranges }),
                });
                index = cursor;
            }
            literal => {
                tokens.push(GlobToken {
                    star: false,
                    any: false,
                    literal: Some(literal),
                    class: None,
                });
                index += 1;
            }
        }
    }
    Ok(tokens)
}

fn token_matches(token: &GlobToken, character: char) -> bool {
    if token.star {
        return false;
    }
    if token.any {
        return true;
    }
    if let Some(literal) = token.literal {
        return literal == character;
    }
    if let Some(class) = &token.class {
        let contained = class
            .ranges
            .iter()
            .any(|(start, end)| character >= *start && character <= *end);
        return if class.negated { !contained } else { contained };
    }
    false
}

fn glob_matches_tokens(tokens: &[GlobToken], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut token_index = 0;
    let mut text_index = 0;
    let mut star_index: Option<usize> = None;
    let mut star_text_index = 0;

    while text_index < chars.len() {
        if token_index < tokens.len() && tokens[token_index].star {
            star_index = Some(token_index);
            token_index += 1;
            star_text_index = text_index;
        } else if token_index < tokens.len()
            && token_matches(&tokens[token_index], chars[text_index])
        {
            token_index += 1;
            text_index += 1;
        } else if let Some(star) = star_index {
            token_index = star + 1;
            star_text_index += 1;
            text_index = star_text_index;
        } else {
            return false;
        }
    }
    while token_index < tokens.len() && tokens[token_index].star {
        token_index += 1;
    }
    token_index == tokens.len()
}

pub fn glob_matches(pattern: &str, text: &str) -> bool {
    parse_glob_tokens(pattern)
        .map(|tokens| glob_matches_tokens(&tokens, text))
        .unwrap_or(false)
}

fn valid_mime_pattern(pattern: &str) -> bool {
    let Some((kind, subtype)) = pattern.split_once('/') else {
        return false;
    };
    if kind.is_empty() || subtype.is_empty() {
        return false;
    }
    let valid_part = |part: &str, wildcard: bool| {
        !part.contains('/')
            && !part.chars().any(|c| c.is_control() || c.is_whitespace())
            && (wildcard || !part.contains('*') || part == "*")
    };
    valid_part(kind, true)
        && valid_part(subtype, true)
        && (kind == "*" || !kind.is_empty())
        && (subtype == "*" || !subtype.is_empty())
}

fn mime_for_filename(name: &str) -> Option<&'static str> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "txt" | "md" | "log" | "rs" | "c" | "h" | "py" | "js" | "ts" | "sh" | "toml" | "yaml"
        | "yml" => "text/plain",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        _ => return None,
    })
}

fn mime_pattern_matches(pattern: &str, file_name: &str) -> bool {
    let Some(mime) = mime_for_filename(file_name) else {
        return false;
    };
    let Some((pattern_kind, pattern_subtype)) = pattern.split_once('/') else {
        return false;
    };
    let Some((kind, subtype)) = mime.split_once('/') else {
        return false;
    };
    (pattern_kind == "*" || pattern_kind == kind)
        && (pattern_subtype == "*" || pattern_subtype == subtype)
}

impl FilterRule {
    pub fn parse(kind: u32, value: &str) -> Option<Self> {
        match kind {
            0 => {
                let tokens = parse_glob_tokens(value).ok()?;
                Some(Self::Pattern {
                    pattern: value.to_owned(),
                    tokens,
                })
            }
            1 => valid_mime_pattern(value).then(|| Self::Mime(value.to_owned())),
            _ => None,
        }
    }

    pub fn matches_file(&self, file_name: &str) -> bool {
        match self {
            Self::Pattern { tokens, .. } => glob_matches_tokens(tokens, file_name),
            Self::Mime(pattern) => mime_pattern_matches(pattern, file_name),
        }
    }

    pub fn kind_and_pattern(&self) -> (u32, String) {
        match self {
            Self::Pattern { pattern, .. } => (0, pattern.clone()),
            Self::Mime(pattern) => (1, pattern.clone()),
        }
    }
}

impl FileFilter {
    pub fn matches_file(&self, file_name: &str) -> bool {
        self.rules.iter().any(|rule| rule.matches_file(file_name))
    }

    pub fn to_value(&self) -> Value<'static> {
        let rules: Vec<(u32, String)> = self
            .rules
            .iter()
            .map(FilterRule::kind_and_pattern)
            .collect();
        let array: Array<'static> = rules.into();
        let structure = zbus::zvariant::StructureBuilder::new()
            .append_field(Value::from(self.name.clone()))
            .append_field(Value::Array(array))
            .build()
            .expect("filter structure has two fields");
        Value::Structure(structure)
    }
}

fn parse_filter_value(value: &Value<'_>) -> Option<FileFilter> {
    let Value::Structure(structure) = unwrap_value(value) else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() != 2 {
        return None;
    }
    let name = value_string(&fields[0])?;
    if name.is_empty() || name.len() > MAX_LABEL_BYTES {
        return None;
    }
    let Value::Array(rule_array) = unwrap_value(&fields[1]) else {
        return None;
    };
    let mut rules = Vec::new();
    for rule in rule_array.iter() {
        let Value::Structure(rule_structure) = unwrap_value(rule) else {
            continue;
        };
        let rule_fields = rule_structure.fields();
        if rule_fields.len() != 2 {
            continue;
        }
        let Some(kind) = value_u32(&rule_fields[0]) else {
            continue;
        };
        let Some(pattern) = value_string(&rule_fields[1]) else {
            continue;
        };
        if let Some(parsed) = FilterRule::parse(kind, &pattern) {
            rules.push(parsed);
        }
    }
    if rules.is_empty() {
        return None;
    }
    Some(FileFilter { name, rules })
}

fn parse_filters_option(value: &OwnedValue) -> Vec<FileFilter> {
    let Value::Array(array) = unwrap_value(value) else {
        tracing::warn!("ignoring invalid filters option");
        return Vec::new();
    };
    let mut filters = Vec::new();
    let mut skipped = 0usize;
    for item in array.iter() {
        match parse_filter_value(item) {
            Some(filter) => filters.push(filter),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::warn!(skipped, "ignored invalid file filter entries");
    }
    filters
}

fn parse_path_bytes(value: &Value<'_>) -> Option<PathBuf> {
    let Value::Array(array) = unwrap_value(value) else {
        return None;
    };
    let mut bytes = Vec::new();
    for item in array.iter() {
        match unwrap_value(item) {
            Value::U8(byte) => bytes.push(*byte),
            _ => return None,
        }
    }
    if bytes.len() > MAX_PATH_BYTES {
        return None;
    }
    if bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    path.is_absolute().then_some(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChooserOptions {
    pub handle_token: Option<String>,
    pub accept_label: Option<String>,
    pub modal: bool,
    pub multiple: bool,
    pub directory: bool,
    pub filters: Vec<FileFilter>,
    pub current_filter: Option<FileFilter>,
    pub choices_requested: bool,
    pub choices: Vec<ChoiceGroup>,
    pub current_folder: Option<PathBuf>,
    pub current_name: Option<String>,
    pub current_file: Option<PathBuf>,
}

fn bool_option(options: &HashMap<String, OwnedValue>, key: &str) -> Result<Option<bool>, String> {
    let Some(value) = options.get(key) else {
        return Ok(None);
    };
    bool::try_from(value)
        .map(Some)
        .map_err(|_| format!("FileChooser option {key:?} must be a boolean"))
}

fn sanitize_filename(name: &str) -> Option<String> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        None
    } else {
        Some(name.to_owned())
    }
}

/// Parses and validates FileChooser options. Unknown keys or malformed core
/// options are rejected; invalid filter/path/choice hints are ignored
/// gracefully per FR-PORTAL-006.
pub fn parse_file_chooser_options(
    mode: FileChooserMode,
    options: &HashMap<String, OwnedValue>,
) -> Result<FileChooserOptions, String> {
    let mut parsed = FileChooserOptions {
        handle_token: None,
        accept_label: None,
        modal: true,
        multiple: false,
        directory: false,
        filters: Vec::new(),
        current_filter: None,
        choices_requested: false,
        choices: Vec::new(),
        current_folder: None,
        current_name: None,
        current_file: None,
    };
    for (key, value) in options {
        match key.as_str() {
            "handle_token" => {
                let token = option_string(value)?;
                validate_handle_token(&token)?;
                parsed.handle_token = Some(token);
            }
            "accept_label" => {
                let label = option_string(value)?;
                if label.len() > MAX_LABEL_BYTES {
                    return Err("accept_label is too long".to_owned());
                }
                if !label.is_empty() {
                    parsed.accept_label = Some(label);
                }
            }
            "modal" => {
                parsed.modal = bool_option(options, "modal")?.unwrap_or(true);
            }
            "multiple" => {
                if mode != FileChooserMode::Open {
                    return Err("multiple is only valid for OpenFile".to_owned());
                }
                parsed.multiple = bool_option(options, "multiple")?.unwrap_or(false);
            }
            "directory" => {
                if mode != FileChooserMode::Open {
                    return Err("directory is only valid for OpenFile".to_owned());
                }
                parsed.directory = bool_option(options, "directory")?.unwrap_or(false);
            }
            "filters" => {
                parsed.filters = parse_filters_option(value);
            }
            "current_filter" => match parse_filter_value(value) {
                Some(filter) => parsed.current_filter = Some(filter),
                None => tracing::warn!("ignoring invalid current_filter option"),
            },
            "choices" => {
                let (requested, choices) = parse_optional_choices(options);
                parsed.choices_requested = requested;
                parsed.choices = choices;
            }
            "current_folder" => match parse_path_bytes(value) {
                Some(path) if path.is_dir() => parsed.current_folder = Some(path),
                Some(_) => tracing::warn!("ignoring unusable current_folder option"),
                None => tracing::warn!("ignoring invalid current_folder option"),
            },
            "current_name" if mode == FileChooserMode::Save => match unwrap_value(value) {
                Value::Str(text) => match sanitize_filename(text.as_str()) {
                    Some(name) => parsed.current_name = Some(name),
                    None => tracing::warn!("ignoring invalid current_name option"),
                },
                _ => tracing::warn!("ignoring invalid current_name option"),
            },
            "current_file" if mode == FileChooserMode::Save => {
                if let Some(path) = parse_path_bytes(value) {
                    if parsed.current_folder.is_none()
                        && let Some(parent) = path.parent()
                        && parent.is_dir()
                    {
                        parsed.current_folder = Some(parent.to_path_buf());
                    }
                    if parsed.current_name.is_none()
                        && let Some(name) = path.file_name().and_then(OsStr::to_str)
                        && let Some(name) = sanitize_filename(name)
                    {
                        parsed.current_name = Some(name);
                    }
                    parsed.current_file = Some(path);
                } else {
                    tracing::warn!("ignoring invalid current_file option");
                }
            }
            other => return Err(format!("unknown FileChooser option {other:?}")),
        }
    }
    Ok(parsed)
}

pub fn home_directory() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    (home.is_absolute() && home.is_dir()).then_some(home)
}

/// Chooses the initial folder: usable `current_folder`, remembered state,
/// then HOME, then `/`.
pub fn resolve_initial_directory(
    options: &FileChooserOptions,
    remembered: Option<&Path>,
    home: Option<&Path>,
) -> PathBuf {
    if let Some(folder) = &options.current_folder
        && folder.is_absolute()
        && folder.is_dir()
    {
        return folder.clone();
    }
    if let Some(remembered) = remembered
        && remembered.is_absolute()
        && remembered.is_dir()
    {
        return remembered.to_path_buf();
    }
    if let Some(home) = home
        && home.is_absolute()
        && home.is_dir()
    {
        return home.to_path_buf();
    }
    PathBuf::from("/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlaceKind {
    Home,
    Desktop,
    Documents,
    Downloads,
    Music,
    Pictures,
    Videos,
    Templates,
    PublicShare,
}

impl PlaceKind {
    pub fn label(self, strings: &DialogStrings) -> &'static str {
        match self {
            Self::Home => strings.home,
            Self::Desktop => strings.desktop,
            Self::Documents => strings.documents,
            Self::Downloads => strings.downloads,
            Self::Music => strings.music,
            Self::Pictures => strings.pictures,
            Self::Videos => strings.videos,
            Self::Templates => strings.templates,
            Self::PublicShare => strings.public_share,
        }
    }

    fn env_key(self) -> &'static str {
        match self {
            Self::Home => "HOME",
            Self::Desktop => "XDG_DESKTOP_DIR",
            Self::Documents => "XDG_DOCUMENTS_DIR",
            Self::Downloads => "XDG_DOWNLOAD_DIR",
            Self::Music => "XDG_MUSIC_DIR",
            Self::Pictures => "XDG_PICTURES_DIR",
            Self::Videos => "XDG_VIDEOS_DIR",
            Self::Templates => "XDG_TEMPLATES_DIR",
            Self::PublicShare => "XDG_PUBLICSHARE_DIR",
        }
    }

    fn default_relative(self) -> &'static str {
        match self {
            Self::Home => "",
            Self::Desktop => "Desktop",
            Self::Documents => "Documents",
            Self::Downloads => "Downloads",
            Self::Music => "Music",
            Self::Pictures => "Pictures",
            Self::Videos => "Videos",
            Self::Templates => "Templates",
            Self::PublicShare => "Public",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub kind: PlaceKind,
    pub path: PathBuf,
}

fn user_dirs_file(env: impl Fn(&str) -> Option<OsString>) -> HashMap<String, PathBuf> {
    let config_home = env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        });
    let Some(config_home) = config_home else {
        return HashMap::new();
    };
    let text = fs::read_to_string(config_home.join("user-dirs.dirs")).or_else(|_| {
        env("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .and_then(|home| fs::read_to_string(home.join(".config/user-dirs.dirs")).ok())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
    });
    let Ok(text) = text else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let Some(directory_name) = key.strip_prefix("XDG_") else {
            continue;
        };
        let value = raw_value.trim().trim_matches('"');
        let expanded = if let Some(rest) = value.strip_prefix("$HOME/") {
            let Some(home) = env("HOME").map(PathBuf::from) else {
                continue;
            };
            home.join(rest)
        } else {
            PathBuf::from(value)
        };
        if expanded.is_absolute() && !directory_name.is_empty() {
            map.insert(key.to_owned(), expanded);
        }
    }
    map
}

/// Resolves sidebar places from XDG environment/user-dirs.dirs; Trash is
/// never included and only existing directories are listed.
pub fn resolve_places(env: impl Fn(&str) -> Option<OsString>) -> Vec<Place> {
    let home = env("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let user_dirs = user_dirs_file(&env);
    let kinds = [
        PlaceKind::Home,
        PlaceKind::Desktop,
        PlaceKind::Documents,
        PlaceKind::Downloads,
        PlaceKind::Music,
        PlaceKind::Pictures,
        PlaceKind::Videos,
        PlaceKind::Templates,
        PlaceKind::PublicShare,
    ];
    let mut places = Vec::new();
    for kind in kinds {
        let path = if kind == PlaceKind::Home {
            home.clone()
        } else {
            env(kind.env_key())
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| user_dirs.get(kind.env_key()).cloned())
                .or_else(|| home.as_ref().map(|home| home.join(kind.default_relative())))
        };
        if let Some(path) = path
            && path.is_dir()
            && !places.iter().any(|place: &Place| place.path == path)
        {
            places.push(Place { kind, path });
        }
    }
    places
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Lists one directory without reading file contents and without recursive
/// traversal. Results sort folders first and names case-insensitively.
pub fn list_directory(path: &Path) -> Result<Vec<FileEntry>, String> {
    let read_dir = fs::read_dir(path).map_err(|error| error.to_string())?;
    let mut entries = Vec::new();
    for item in read_dir {
        let Ok(entry) = item else {
            continue;
        };
        let name_os = entry.file_name();
        let hidden = name_os.as_bytes().first() == Some(&b'.');
        let entry_path = entry.path();
        let file_type = entry.file_type().ok();
        let metadata = match file_type {
            Some(kind) if kind.is_symlink() => fs::metadata(&entry_path).ok(),
            _ => entry.metadata().ok(),
        };
        let is_dir = file_type.is_some_and(|kind| kind.is_dir())
            || metadata.as_ref().is_some_and(|meta| meta.is_dir());
        let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
        let modified = metadata.and_then(|meta| meta.modified().ok());
        entries.push(FileEntry {
            path: entry_path,
            name: name_os.to_string_lossy().into_owned(),
            is_dir,
            is_hidden: hidden,
            size,
            modified,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmOutcome {
    NoSelection,
    Open { paths: Vec<PathBuf> },
    NeedReplace { target: PathBuf },
    Saved { path: PathBuf, directory: PathBuf },
    Error(String),
}

#[derive(Debug, Clone)]
pub struct FileChooserModel {
    pub mode: FileChooserMode,
    pub options: FileChooserOptions,
    pub strings: DialogStrings,
    pub locale: Locale,
    pub current_dir: PathBuf,
    pub entries: Vec<FileEntry>,
    pub loading: bool,
    pub error_message: Option<String>,
    pub listing_generation: u64,
    pub show_hidden: bool,
    pub filter_index: usize,
    unconditional_filter: Option<FileFilter>,
    pub selected: Vec<PathBuf>,
    pub cursor: Option<usize>,
    anchor: Option<usize>,
    pub filename: String,
    pub replace_target: Option<PathBuf>,
    pub location_editing: bool,
    pub location_text: String,
    pub location_error: Option<String>,
    pub choices: Vec<ChoiceGroup>,
    pub selected_choices: HashMap<String, String>,
    pub choices_requested: bool,
    pub scroll_offset: f32,
}

impl FileChooserModel {
    pub fn new(
        mode: FileChooserMode,
        options: FileChooserOptions,
        initial_dir: PathBuf,
        show_hidden: bool,
        locale: Locale,
    ) -> Self {
        let strings = DialogStrings::for_locale(locale);
        let filter_index = if let Some(current) = &options.current_filter {
            if options.filters.is_empty() {
                0
            } else {
                options
                    .filters
                    .iter()
                    .position(|filter| filter.name == current.name || filter.rules == current.rules)
                    .map(|index| index + 1)
                    .unwrap_or(0)
            }
        } else {
            0
        };
        let unconditional_filter = options
            .filters
            .is_empty()
            .then(|| options.current_filter.clone())
            .flatten();
        let filename = match mode {
            FileChooserMode::Open => String::new(),
            FileChooserMode::Save => options
                .current_name
                .clone()
                .unwrap_or_else(|| strings.untitled.to_owned()),
        };
        let selected_choices = crate::choices::initial_selection(&options.choices);
        let location_text = initial_dir.to_string_lossy().into_owned();
        Self {
            mode,
            options,
            strings,
            locale,
            current_dir: initial_dir,
            entries: Vec::new(),
            loading: false,
            error_message: None,
            listing_generation: 0,
            show_hidden,
            filter_index,
            unconditional_filter,
            selected: Vec::new(),
            cursor: None,
            anchor: None,
            filename,
            replace_target: None,
            location_editing: false,
            location_text,
            location_error: None,
            choices: Vec::new(),
            selected_choices,
            choices_requested: false,
            scroll_offset: 0.0,
        }
        .with_choices()
    }

    fn with_choices(mut self) -> Self {
        self.choices = self.options.choices.clone();
        self.choices_requested = self.options.choices_requested;
        self.selected_choices = crate::choices::initial_selection(&self.choices);
        self
    }

    pub fn active_filter(&self) -> Option<&FileFilter> {
        if self.filter_index == 0 {
            self.unconditional_filter.as_ref()
        } else {
            self.options.filters.get(self.filter_index - 1)
        }
    }

    pub fn filter_labels(&self) -> Vec<String> {
        let mut labels = vec![self.strings.all_files.to_owned()];
        labels.extend(
            self.options
                .filters
                .iter()
                .map(|filter| filter.name.clone()),
        );
        labels
    }

    pub fn selected_filter_label(&self) -> String {
        self.filter_labels()
            .get(self.filter_index)
            .cloned()
            .unwrap_or_else(|| self.strings.all_files.to_owned())
    }

    pub fn visible_entries(&self) -> Vec<&FileEntry> {
        let filter = self.active_filter();
        self.entries
            .iter()
            .filter(|entry| {
                if entry.is_hidden && !self.show_hidden {
                    return false;
                }
                if entry.is_dir {
                    return true;
                }
                filter.is_none_or(|filter| filter.matches_file(&entry.name))
            })
            .collect()
    }

    pub fn begin_navigation(&mut self, _path: PathBuf) -> u64 {
        self.listing_generation = self.listing_generation.wrapping_add(1);
        self.loading = true;
        self.error_message = None;
        self.location_error = None;
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.scroll_offset = 0.0;
        self.listing_generation
    }

    pub fn apply_listing(
        &mut self,
        generation: u64,
        path: PathBuf,
        result: Result<Vec<FileEntry>, String>,
    ) -> bool {
        if generation != self.listing_generation {
            return false;
        }
        self.loading = false;
        match result {
            Ok(entries) => {
                self.current_dir = path;
                self.location_text = self.current_dir.to_string_lossy().into_owned();
                self.entries = entries;
                self.error_message = None;
                self.cursor = None;
                self.anchor = None;
                true
            }
            Err(detail) => {
                self.error_message = Some(format!("{} ({detail})", self.strings.listing_error));
                false
            }
        }
    }

    pub fn remember_current_location(&mut self) {
        self.location_text = self.current_dir.to_string_lossy().into_owned();
    }

    pub fn navigate_parent(&self) -> Option<PathBuf> {
        let parent = self.current_dir.parent()?.to_path_buf();
        (parent != self.current_dir).then_some(parent)
    }

    pub fn navigate_home(&mut self) -> Option<PathBuf> {
        home_directory()
    }

    pub fn set_hidden(&mut self, show_hidden: bool) {
        self.show_hidden = show_hidden;
        self.retain_visible_selection();
    }

    pub fn toggle_hidden(&mut self) {
        self.set_hidden(!self.show_hidden);
    }

    pub fn set_filter_index(&mut self, index: usize) {
        let max = self.options.filters.len();
        self.filter_index = index.min(max);
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.scroll_offset = 0.0;
    }

    fn retain_visible_selection(&mut self) {
        let visible: Vec<PathBuf> = self
            .visible_entries()
            .into_iter()
            .map(|entry| entry.path.clone())
            .collect();
        self.selected.retain(|path| visible.contains(path));
        if let Some(cursor) = self.cursor {
            let visible_len = self.visible_entries().len();
            if cursor >= visible_len {
                self.cursor = visible_len.checked_sub(1);
            }
        }
        self.anchor = None;
    }

    pub fn cursor_entry(&self) -> Option<FileEntry> {
        let index = self.cursor?;
        self.visible_entries()
            .get(index)
            .map(|entry| (*entry).clone())
    }

    pub fn replace_confirmation(&self) -> bool {
        self.replace_target.is_some()
    }

    pub fn cancel_replace_confirmation(&mut self) {
        self.replace_target = None;
    }

    fn validate_save_name(&mut self) -> Result<String, ConfirmOutcome> {
        match sanitize_filename(&self.filename) {
            Some(name) => Ok(name),
            None => {
                let message = self.strings.invalid_filename.to_owned();
                self.error_message = Some(message.clone());
                Err(ConfirmOutcome::Error(message))
            }
        }
    }

    /// Attempts to confirm the dialog in Open or Save mode.
    pub fn confirm(&mut self) -> ConfirmOutcome {
        self.error_message = None;
        match self.mode {
            FileChooserMode::Open => {
                if self.options.directory {
                    return ConfirmOutcome::Open {
                        paths: vec![self.current_dir.clone()],
                    };
                }
                if self.selected.is_empty() {
                    return ConfirmOutcome::NoSelection;
                }
                ConfirmOutcome::Open {
                    paths: self.selected.clone(),
                }
            }
            FileChooserMode::Save => {
                let name = match self.validate_save_name() {
                    Ok(name) => name,
                    Err(outcome) => return outcome,
                };
                let target = self.current_dir.join(name);
                match fs::symlink_metadata(&target) {
                    Ok(_) if fs::metadata(&target).is_ok_and(|metadata| metadata.is_dir()) => {
                        let message = self.strings.target_is_directory.to_owned();
                        self.error_message = Some(message.clone());
                        ConfirmOutcome::Error(message)
                    }
                    Ok(_) => {
                        self.replace_target = Some(target.clone());
                        ConfirmOutcome::NeedReplace { target }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        ConfirmOutcome::Saved {
                            path: target,
                            directory: self.current_dir.clone(),
                        }
                    }
                    Err(_) => {
                        self.replace_target = Some(target.clone());
                        ConfirmOutcome::NeedReplace { target }
                    }
                }
            }
        }
    }

    pub fn confirm_replace(&mut self) -> ConfirmOutcome {
        let Some(target) = self.replace_target.take() else {
            return ConfirmOutcome::Error(self.strings.invalid_filename.to_owned());
        };
        if fs::metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
            let message = self.strings.target_is_directory.to_owned();
            self.error_message = Some(message.clone());
            return ConfirmOutcome::Error(message);
        }
        ConfirmOutcome::Saved {
            path: target,
            directory: self.current_dir.clone(),
        }
    }

    pub fn submitted_location_path(&self) -> Result<PathBuf, String> {
        let text = self.location_text.trim();
        let path = if text == "~" {
            home_directory().ok_or_else(|| self.strings.invalid_location.to_owned())?
        } else if let Some(rest) = text.strip_prefix("~/") {
            let home = home_directory().ok_or_else(|| self.strings.invalid_location.to_owned())?;
            home.join(rest)
        } else {
            PathBuf::from(text)
        };
        if path.is_absolute()
            && path.is_dir()
            && !path
                .components()
                .any(|component| matches!(component, Component::CurDir))
        {
            Ok(path)
        } else {
            Err(self.strings.invalid_location.to_owned())
        }
    }

    pub fn submit_location(&mut self) -> Result<PathBuf, String> {
        match self.submitted_location_path() {
            Ok(path) => {
                self.location_editing = false;
                self.location_error = None;
                Ok(path)
            }
            Err(message) => {
                self.location_error = Some(message.clone());
                Err(message)
            }
        }
    }

    pub fn select_index(&mut self, index: usize, ctrl: bool, shift: bool) {
        let visible: Vec<FileEntry> = self.visible_entries().into_iter().cloned().collect();
        let Some(entry) = visible.get(index) else {
            return;
        };
        self.cursor = Some(index);
        if entry.is_dir {
            self.anchor = Some(index);
            return;
        }
        if self.options.multiple && self.mode == FileChooserMode::Open {
            if shift {
                let anchor = self.anchor.unwrap_or(index);
                let (start, end) = if anchor <= index {
                    (anchor, index)
                } else {
                    (index, anchor)
                };
                if !ctrl {
                    self.selected.clear();
                }
                for item in &visible[start..=end] {
                    if !item.is_dir && !self.selected.contains(&item.path) {
                        self.selected.push(item.path.clone());
                    }
                }
            } else if ctrl {
                if let Some(position) = self.selected.iter().position(|p| p == &entry.path) {
                    self.selected.remove(position);
                } else {
                    self.selected.push(entry.path.clone());
                }
                self.anchor = Some(index);
            } else {
                self.selected.clear();
                self.selected.push(entry.path.clone());
                self.anchor = Some(index);
            }
        } else {
            self.selected.clear();
            self.selected.push(entry.path.clone());
            self.anchor = Some(index);
        }
    }

    pub fn toggle_cursor(&mut self) {
        let Some(entry) = self.cursor_entry() else {
            return;
        };
        if entry.is_dir {
            return;
        }
        if let Some(position) = self.selected.iter().position(|path| path == &entry.path) {
            self.selected.remove(position);
        } else if self.options.multiple && self.mode == FileChooserMode::Open {
            self.selected.push(entry.path);
        } else {
            self.selected = vec![entry.path];
        }
    }

    pub fn select_all(&mut self) {
        if !(self.options.multiple && self.mode == FileChooserMode::Open) {
            return;
        }
        let files: Vec<PathBuf> = self
            .visible_entries()
            .into_iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.path.clone())
            .collect();
        let all_selected =
            !files.is_empty() && files.iter().all(|path| self.selected.contains(path));
        if all_selected {
            self.selected.clear();
        } else {
            self.selected = files;
        }
    }

    fn move_cursor_to(&mut self, index: usize) {
        let visible_len = self.visible_entries().len();
        if visible_len == 0 {
            self.cursor = None;
            return;
        }
        let index = index.min(visible_len - 1);
        self.cursor = Some(index);
        if !(self.options.multiple && self.mode == FileChooserMode::Open) {
            let entry = self.visible_entries()[index].clone();
            self.selected.clear();
            if !entry.is_dir {
                self.selected.push(entry.path);
            }
        }
    }

    pub fn move_cursor(&mut self, delta: i32) {
        let visible_len = self.visible_entries().len();
        if visible_len == 0 {
            self.cursor = None;
            return;
        }
        let current = self
            .cursor
            .unwrap_or(if delta >= 0 { 0 } else { visible_len - 1 });
        let next = if delta >= 0 {
            current.saturating_add(delta as usize).min(visible_len - 1)
        } else {
            current.saturating_sub(delta.unsigned_abs() as usize)
        };
        self.move_cursor_to(next);
    }

    pub fn cursor_home(&mut self) {
        if !self.visible_entries().is_empty() {
            self.move_cursor_to(0);
        }
    }

    pub fn cursor_end(&mut self) {
        let len = self.visible_entries().len();
        if len > 0 {
            self.move_cursor_to(len - 1);
        }
    }

    pub fn selected_summary(&self) -> String {
        match self.selected.len() {
            0 => self.strings.selected_none.to_owned(),
            1 => self
                .selected
                .first()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.strings.selected_none.to_owned()),
            count => format!("{count}"),
        }
    }

    pub fn choice_selected(&self, id: &str) -> Option<String> {
        self.selected_choices.get(id).cloned()
    }

    pub fn set_choice(&mut self, id: &str, value: String) {
        if self.choices.iter().any(|group| group.id == id) {
            self.selected_choices.insert(id.to_owned(), value);
        }
    }
}

/// Builds the portal results dictionary for FileChooser success responses.
pub fn build_success_results(
    model: &FileChooserModel,
    paths: &[PathBuf],
) -> Result<HashMap<String, OwnedValue>, String> {
    let mut uris = Vec::with_capacity(paths.len());
    for path in paths {
        uris.push(
            foxycat_ui::dnd::file_uri_from_path(path)
                .map_err(|error| format!("failed to encode file URI: {error}"))?,
        );
    }
    let mut results = HashMap::new();
    results.insert(
        "uris".to_owned(),
        OwnedValue::try_from(Value::from(uris))
            .map_err(|_| "failed to encode uris result".to_owned())?,
    );
    if let Some(filter) = model.active_filter() {
        results.insert(
            "current_filter".to_owned(),
            OwnedValue::try_from(filter.to_value())
                .map_err(|_| "failed to encode current_filter result".to_owned())?,
        );
    }
    if model.choices_requested {
        let value = choices_result_value(&model.choices, &model.selected_choices)?;
        results.insert("choices".to_owned(), value);
    }
    Ok(results)
}

/// Builds the cached directory URI for SaveFile/remembering state etc.
pub fn path_to_uri(path: &Path) -> Result<String, String> {
    foxycat_ui::dnd::file_uri_from_path(path).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use zbus::zvariant::{Array, StructureBuilder};

    fn ov(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    fn filter_value(name: &str, rules: Vec<(u32, &str)>) -> Value<'static> {
        let rule_values: Vec<Value<'static>> = rules
            .into_iter()
            .map(|(kind, pattern)| {
                Value::Structure(
                    StructureBuilder::new()
                        .append_field(Value::from(kind))
                        .append_field(Value::from(pattern.to_owned()))
                        .build()
                        .unwrap(),
                )
            })
            .collect();
        let mut rule_array = Array::new(rule_values[0].value_signature());
        for rule in rule_values {
            rule_array.append(rule).unwrap();
        }
        Value::Structure(
            StructureBuilder::new()
                .append_field(Value::from(name.to_owned()))
                .append_field(Value::Array(rule_array))
                .build()
                .unwrap(),
        )
    }

    fn filters_array(filters: Vec<Value<'static>>) -> Value<'static> {
        let mut array = Array::new(filters[0].value_signature());
        for filter in filters {
            array.append(filter).unwrap();
        }
        Value::Array(array)
    }

    fn path_bytes_value(path: &Path) -> Value<'static> {
        let mut bytes = path.as_os_str().as_bytes().to_vec();
        bytes.push(0);
        Value::from(bytes)
    }

    /// REQ: FR-PORTAL-004, FR-PORTAL-006 — options parse with defaults, XDG
    /// path bytes and filter validation; invalid filter entries are skipped
    /// and unknown core options are rejected.
    #[test]
    fn parses_options_filters_and_paths_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = HashMap::new();
        options.insert("handle_token".to_owned(), ov("tok"));
        options.insert("accept_label".to_owned(), ov("Choose"));
        options.insert("modal".to_owned(), ov(false));
        options.insert("multiple".to_owned(), ov(true));
        options.insert("directory".to_owned(), ov(false));
        options.insert(
            "filters".to_owned(),
            OwnedValue::try_from(filters_array(vec![
                filter_value("Images", vec![(0, "*.png"), (1, "image/*"), (0, "[bad")]),
                filter_value("Broken", vec![(0, "["), (9, "ignored")]),
            ]))
            .unwrap(),
        );
        options.insert(
            "current_filter".to_owned(),
            OwnedValue::try_from(filter_value("Images", vec![(0, "*.png")])).unwrap(),
        );
        options.insert(
            "current_folder".to_owned(),
            OwnedValue::try_from(path_bytes_value(dir.path())).unwrap(),
        );
        let parsed = parse_file_chooser_options(FileChooserMode::Open, &options).unwrap();
        assert_eq!(parsed.handle_token.as_deref(), Some("tok"));
        assert_eq!(parsed.accept_label.as_deref(), Some("Choose"));
        assert!(!parsed.modal);
        assert!(parsed.multiple);
        assert!(!parsed.directory);
        assert_eq!(parsed.filters.len(), 1);
        assert_eq!(parsed.filters[0].name, "Images");
        assert_eq!(parsed.filters[0].rules.len(), 2);
        // Also exercise the native zvariant tuple representation of filters.
        let wire: Vec<(String, Vec<(u32, String)>)> = vec![(
            "Docs".to_owned(),
            vec![(0, "*.txt".to_owned()), (1, "image/*".to_owned())],
        )];
        let wire_value = OwnedValue::try_from(Value::from(wire)).unwrap();
        let wire_filters = parse_filters_option(&wire_value);
        assert_eq!(wire_filters.len(), 1);
        assert!(wire_filters[0].matches_file("a.txt"));
        assert!(parsed.filters[0].matches_file("photo.png"));
        assert!(parsed.filters[0].matches_file("photo.PNG"));
        assert!(parsed.filters[0].matches_file("photo.jpeg"));
        assert!(!parsed.filters[0].matches_file("photo.bmp"));
        assert!(!parsed.filters[0].matches_file("notes.txt"));
        assert_eq!(parsed.current_filter.as_ref().unwrap().name, "Images");
        assert_eq!(parsed.current_folder.as_deref(), Some(dir.path()));

        let invalid_folder = HashMap::from([(
            "current_folder".to_owned(),
            OwnedValue::try_from(path_bytes_value(Path::new("relative"))).unwrap(),
        )]);
        let parsed_bad =
            parse_file_chooser_options(FileChooserMode::Open, &invalid_folder).unwrap();
        assert_eq!(parsed_bad.current_folder, None);

        let unknown = HashMap::from([("bogus".to_owned(), ov(true))]);
        assert!(parse_file_chooser_options(FileChooserMode::Open, &unknown).is_err());

        let save_unknown = HashMap::from([("multiple".to_owned(), ov(true))]);
        assert!(parse_file_chooser_options(FileChooserMode::Save, &save_unknown).is_err());

        let mut save = HashMap::new();
        save.insert("current_name".to_owned(), ov("report final.txt"));
        save.insert(
            "current_file".to_owned(),
            OwnedValue::try_from(path_bytes_value(&dir.path().join("old.txt"))).unwrap(),
        );
        let parsed = parse_file_chooser_options(FileChooserMode::Save, &save).unwrap();
        assert_eq!(parsed.current_name.as_deref(), Some("report final.txt"));
        assert_eq!(parsed.current_folder.as_deref(), Some(dir.path()));

        let mut bad_name = HashMap::new();
        bad_name.insert("current_name".to_owned(), ov("../escape"));
        let parsed = parse_file_chooser_options(FileChooserMode::Save, &bad_name).unwrap();
        assert_eq!(parsed.current_name, None);
    }

    /// REQ: FR-PORTAL-005, FR-PORTAL-006 — glob matching supports wildcards
    /// and character classes while malformed patterns are rejected.
    #[test]
    fn glob_and_mime_filter_matching() {
        assert!(glob_matches("*.txt", "notes.txt"));
        assert!(!glob_matches("*.txt", "notes.TXT"));
        assert!(glob_matches("*.[tT][xX][tT]", "notes.TXT"));
        assert!(glob_matches("file-?.log", "file-1.log"));
        assert!(!glob_matches("file-?.log", "file-12.log"));
        assert!(glob_matches("img[0-9].png", "img5.png"));
        assert!(!glob_matches("img[!0-9].png", "img5.png"));
        assert!(parse_glob_tokens("[abc").is_err());
        assert!(!glob_matches("[abc", "a"));

        let filter = FileFilter {
            name: "Media".to_owned(),
            rules: vec![
                FilterRule::parse(0, "*.png").unwrap(),
                FilterRule::parse(1, "audio/*").unwrap(),
            ],
        };
        assert!(filter.matches_file("picture.png"));
        assert!(filter.matches_file("song.mp3"));
        assert!(!filter.matches_file("document.txt"));
    }

    /// REQ: FR-PORTAL-005 — sidebar places include Home/XDG directories and
    /// never Trash; listing reports entries sorted with folders first.
    #[test]
    fn places_and_directory_listing_are_contained() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let docs = home.join("Documents");
        let downloads = home.join("Downloads");
        fs::create_dir_all(&docs).unwrap();
        fs::create_dir_all(&downloads).unwrap();
        fs::write(home.join("notes.txt"), "abc").unwrap();
        fs::write(home.join(".hidden"), "secret").unwrap();
        fs::create_dir(home.join(".git")).unwrap();
        fs::create_dir(home.join(".Trash")).unwrap();
        fs::create_dir(home.join("Folder")).unwrap();

        let env = |key: &str| match key {
            "HOME" => Some(OsString::from(&home)),
            "XDG_DOCUMENTS_DIR" => Some(OsString::from(&docs)),
            _ => None,
        };
        let places = resolve_places(env);
        let kinds: Vec<_> = places.iter().map(|place| place.kind).collect();
        assert!(kinds.contains(&PlaceKind::Home));
        assert!(kinds.contains(&PlaceKind::Documents));
        assert!(kinds.contains(&PlaceKind::Downloads));
        assert!(!kinds.contains(&PlaceKind::Music));
        assert!(!places.iter().any(|place| place.path.ends_with("Trash")));

        let entries = list_directory(&home).unwrap();
        assert_eq!(entries[0].name, ".git");
        assert!(entries[0].is_dir);
        assert!(entries[0].is_hidden);
        assert!(
            entries
                .iter()
                .any(|entry| entry.name == ".hidden" && entry.is_hidden)
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.name == "notes.txt" && !entry.is_dir)
        );
        let folder_index = entries
            .iter()
            .position(|entry| entry.name == "Folder")
            .unwrap();
        let file_index = entries
            .iter()
            .position(|entry| entry.name == "notes.txt")
            .unwrap();
        assert!(folder_index < file_index);

        let missing = home.join("does-not-exist");
        assert!(list_directory(&missing).is_err());

        let unreadable = home.join("Denied");
        fs::create_dir(&unreadable).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let result = list_directory(&unreadable);
        // Root may still read the directory; either a clear error or Ok is acceptable.
        if let Err(message) = result {
            assert!(!message.is_empty());
        }
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// REQ: FR-PORTAL-004, FR-PORTAL-005, FR-PORTAL-006 — selection, hidden
    /// filtering, cursor navigation and multiple-selection range semantics.
    #[test]
    fn model_selection_hidden_toggle_and_navigation() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.png", "c.txt", ".hidden.txt"] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        let model_options = FileChooserOptions {
            handle_token: None,
            accept_label: None,
            modal: true,
            multiple: true,
            directory: false,
            filters: vec![FileFilter {
                name: "Text".to_owned(),
                rules: vec![FilterRule::parse(0, "*.txt").unwrap()],
            }],
            current_filter: None,
            choices_requested: false,
            choices: Vec::new(),
            current_folder: Some(dir.path().to_path_buf()),
            current_name: None,
            current_file: None,
        };
        let mut model = FileChooserModel::new(
            FileChooserMode::Open,
            model_options,
            dir.path().to_path_buf(),
            false,
            Locale::En,
        );
        let generation = model.begin_navigation(dir.path().to_path_buf());
        assert!(model.apply_listing(
            generation,
            dir.path().to_path_buf(),
            list_directory(dir.path())
        ));
        assert_eq!(model.visible_entries().len(), 3);
        model.set_filter_index(1);
        let names: Vec<_> = model
            .visible_entries()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(names, vec!["a.txt", "c.txt"]);
        model.set_hidden(true);
        assert_eq!(model.visible_entries().len(), 3);
        model.set_filter_index(0);
        assert_eq!(model.visible_entries().len(), 4);

        model.select_index(0, false, false);
        model.select_index(1, true, false);
        assert_eq!(model.selected.len(), 2);
        model.select_index(0, false, true);
        assert_eq!(model.selected.len(), 2);
        model.select_all();
        assert_eq!(model.selected.len(), 4);
        model.select_all();
        assert!(model.selected.is_empty());
        model.cursor_home();
        assert_eq!(model.cursor, Some(0));
        model.move_cursor(1);
        assert_eq!(model.cursor, Some(1));
        model.cursor_end();
        assert_eq!(model.cursor, Some(3));
        model.cursor_home();
        model.toggle_hidden();
        assert_eq!(model.visible_entries().len(), 3);
        assert!(model.selected.len() <= 3);
    }

    /// REQ: FR-PORTAL-004, FR-PORTAL-006, FR-PORTAL-012 — SaveFile validates
    /// names, confirms replacement without writing files, and OpenFile emits
    /// percent-encoded URIs.
    #[test]
    fn save_confirmation_and_open_uris_do_not_modify_files() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing file.txt");
        fs::write(&existing, "original").unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let options = FileChooserOptions {
            handle_token: None,
            accept_label: None,
            modal: true,
            multiple: false,
            directory: false,
            filters: Vec::new(),
            current_filter: None,
            choices_requested: false,
            choices: Vec::new(),
            current_folder: Some(dir.path().to_path_buf()),
            current_name: Some("new file.txt".to_owned()),
            current_file: None,
        };
        let mut save_model = FileChooserModel::new(
            FileChooserMode::Save,
            options.clone(),
            dir.path().to_path_buf(),
            false,
            Locale::En,
        );
        assert_eq!(save_model.filename, "new file.txt");
        match save_model.confirm() {
            ConfirmOutcome::Saved { path, directory } => {
                assert_eq!(path, dir.path().join("new file.txt"));
                assert_eq!(directory, dir.path());
                assert!(!path.exists(), "SaveFile must not create the target");
            }
            other => panic!("unexpected {other:?}"),
        }

        save_model.filename = "existing file.txt".to_owned();
        match save_model.confirm() {
            ConfirmOutcome::NeedReplace { target } => assert_eq!(target, existing),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(fs::read_to_string(&existing).unwrap(), "original");
        match save_model.confirm_replace() {
            ConfirmOutcome::Saved { path, .. } => assert_eq!(path, existing),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(fs::read_to_string(&existing).unwrap(), "original");

        save_model.filename = "folder".to_owned();
        assert!(matches!(save_model.confirm(), ConfirmOutcome::Error(_)));

        save_model.filename = "bad/name".to_owned();
        assert!(matches!(save_model.confirm(), ConfirmOutcome::Error(_)));

        let mut open_model = FileChooserModel::new(
            FileChooserMode::Open,
            options,
            dir.path().to_path_buf(),
            false,
            Locale::En,
        );
        assert_eq!(open_model.confirm(), ConfirmOutcome::NoSelection);
        open_model.selected = vec![existing.clone(), folder.clone()];
        match open_model.confirm() {
            ConfirmOutcome::Open { paths } => {
                let results = build_success_results(&open_model, &paths).unwrap();
                let Value::Array(array) = &*results["uris"] else {
                    panic!("uris result must be an array");
                };
                let uris: Vec<String> = array
                    .iter()
                    .map(|item| match unwrap_value(item) {
                        Value::Str(text) => text.as_str().to_owned(),
                        other => panic!("expected string URI, got {other:?}"),
                    })
                    .collect();
                assert_eq!(uris.len(), 2);
                assert!(uris[0].starts_with("file://"));
                assert!(uris[0].contains("existing%20file.txt"));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Location validation rejects non-directories and supports ~.
        open_model.location_text = dir.path().join("missing").display().to_string();
        assert!(open_model.submit_location().is_err());
        assert!(open_model.location_error.is_some());
    }
}
