//! Shared lightweight UI language preference & POSIX locale resolution (zero external crates).

use serde::{Deserialize, Serialize};

/// Persisted user preference for UI and tray language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguagePreference {
    /// Follow the host POSIX locale environment variables (`LC_ALL` > `LC_MESSAGES` > `LANG` > `LANGUAGE`).
    #[default]
    Auto,
    /// Force Simplified Chinese (`zh-CN`).
    ZhCn,
    /// Force English (`en`).
    En,
}

impl UiLanguagePreference {
    pub const ALL: [Self; 3] = [Self::Auto, Self::ZhCn, Self::En];

    /// Resolve this preference against the current process environment.
    pub fn resolve_system(self) -> UiLocale {
        resolve_locale_from_env_lookup(self, |key| std::env::var(key).ok())
    }

    /// Resolve this preference using a caller-provided environment lookup (pure, test-friendly).
    pub fn resolve_with<F>(self, get_env: F) -> UiLocale
    where
        F: FnMut(&str) -> Option<String>,
    {
        resolve_locale_from_env_lookup(self, get_env)
    }
}

/// Effective resolved UI locale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiLocale {
    ZhCn,
    #[default]
    En,
}

impl UiLocale {
    pub const ALL: [Self; 2] = [Self::ZhCn, Self::En];

    pub const fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }
}

/// Resolve the effective UI locale from a preference and POSIX environment variables.
///
/// Priority when `pref == UiLanguagePreference::Auto`:
/// `LC_ALL` > `LC_MESSAGES` > `LANG` > `LANGUAGE`.
///
/// Empty/whitespace values are skipped. `LANGUAGE` supports colon-separated lists (the first
/// non-empty entry is inspected). Values matching `zh_CN*`, `zh-CN*`, `zh_Hans*`, `zh-Hans*`,
/// or `zh` map to `UiLocale::ZhCn`; `C`, `POSIX`, `en*`, and all other values fall back to
/// `UiLocale::En`.
pub fn resolve_locale_from_env_lookup<F>(pref: UiLanguagePreference, mut get_env: F) -> UiLocale
where
    F: FnMut(&str) -> Option<String>,
{
    match pref {
        UiLanguagePreference::ZhCn => return UiLocale::ZhCn,
        UiLanguagePreference::En => return UiLocale::En,
        UiLanguagePreference::Auto => {}
    }

    for key in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        let Some(raw) = get_env(key) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let candidate = if key == "LANGUAGE" {
            match trimmed
                .split(':')
                .map(str::trim)
                .find(|part| !part.is_empty())
            {
                Some(first) => first,
                None => continue,
            }
        } else {
            trimmed
        };
        return parse_posix_locale_tag(candidate);
    }

    UiLocale::En
}

/// Resolve the host system locale from the current process environment.
pub fn resolve_system_locale() -> UiLocale {
    UiLanguagePreference::Auto.resolve_system()
}

/// Parse a single POSIX / BCP-47 locale tag into `UiLocale`.
pub fn parse_posix_locale_tag(tag: &str) -> UiLocale {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return UiLocale::En;
    }
    // Strip optional `.encoding` and `@modifier` suffixes (e.g. `zh_CN.UTF-8@euro` -> `zh_cn`).
    let without_modifier = trimmed.split('@').next().unwrap_or(trimmed);
    let base = without_modifier
        .split('.')
        .next()
        .unwrap_or(without_modifier)
        .trim();
    let normalized = base.replace('_', "-").to_ascii_lowercase();

    if normalized == "c" || normalized == "posix" {
        return UiLocale::En;
    }
    if normalized == "zh"
        || normalized == "zh-cn"
        || normalized.starts_with("zh-cn-")
        || normalized == "zh-hans"
        || normalized.starts_with("zh-hans-")
    {
        return UiLocale::ZhCn;
    }
    UiLocale::En
}

/// Returns `true` if `text` contains any CJK Unified Ideograph (`U+4E00..=U+9FFF`)
/// or CJK Compatibility Ideograph (`U+3400..=U+4DBF`, `U+F900..=U+FAFF`) or CJK punctuation (`U+3000..=U+303F`, `U+FF00..=U+FFEF`).
pub fn contains_cjk(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '\u{3000}'..='\u{303F}'
                | '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{F900}'..='\u{FAFF}'
                | '\u{FF00}'..='\u{FFEF}'
        )
    })
}
