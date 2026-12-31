//! Which language the system asks for.

use crate::Lang;

/// The first of `tags` (`nl`, `de_DE.UTF-8`, `fr-CA`) that there is a catalog for, English
/// among them; English when none is.
pub fn from_tags<'a>(tags: impl IntoIterator<Item = &'a str>) -> Lang {
    tags.into_iter()
        .find_map(|tag| {
            let primary = tag.split(['-', '_', '.', '@']).next().unwrap_or_default();
            [
                ("en", Lang::En),
                ("c", Lang::En),
                ("posix", Lang::En),
                ("nl", Lang::Nl),
                ("es", Lang::Es),
                ("de", Lang::De),
                ("fr", Lang::Fr),
            ]
            .into_iter()
            .find(|(code, _)| primary.eq_ignore_ascii_case(code))
            .map(|(_, lang)| lang)
        })
        .unwrap_or_default()
}

/// gettext's order: `LANGUAGE` lists preferences, and counts only when the locale that
/// `LC_ALL`, `LC_MESSAGES` or `LANG` names is not `C` or `POSIX`.
#[cfg_attr(any(target_os = "macos", windows, target_family = "wasm"), allow(dead_code))]
fn from_env(var: impl Fn(&str) -> Option<String>) -> Lang {
    let set = |name| var(name).filter(|v| !v.is_empty());
    let Some(locale) = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(set) else { return Lang::En };
    if matches!(locale.split(['.', '@']).next(), Some("C" | "POSIX")) {
        return Lang::En;
    }
    let preferred = set("LANGUAGE").unwrap_or_default();
    from_tags(preferred.split(':').chain([locale.as_str()]))
}

#[cfg(not(any(target_os = "macos", windows, target_family = "wasm")))]
pub(crate) fn system() -> Lang {
    from_env(|name| std::env::var(name).ok())
}

/// The app's preferred languages on macOS (the per-app setting included), the user's UI
/// languages on Windows, the browser's on the web.
#[cfg(any(target_os = "macos", windows, target_family = "wasm"))]
pub(crate) fn system() -> Lang {
    let tags: Vec<String> = sys_locale::get_locales().collect();
    from_tags(tags.iter().map(String::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Lang {
        from_env(|name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned()))
    }

    #[test]
    fn linux_reads_the_locale_variables() {
        assert_eq!(env(&[]), Lang::En);
        assert_eq!(env(&[("LANG", "nl_BE.UTF-8")]), Lang::Nl);
        assert_eq!(env(&[("LANG", "nl_NL.UTF-8"), ("LC_MESSAGES", "de_DE.UTF-8")]), Lang::De);
        assert_eq!(env(&[("LANG", "nl_NL"), ("LC_MESSAGES", "de_DE"), ("LC_ALL", "es_ES")]), Lang::Es);
        assert_eq!(env(&[("LANG", "fr_FR@euro"), ("LC_ALL", "")]), Lang::Fr);
        assert_eq!(env(&[("LANG", "en_US.UTF-8"), ("LANGUAGE", "pt:de:nl")]), Lang::De);
        assert_eq!(env(&[("LANG", "nl_NL.UTF-8"), ("LANGUAGE", "en_GB:en")]), Lang::En);
        assert_eq!(env(&[("LANG", "de_DE"), ("LANGUAGE", "pt_BR")]), Lang::De);
        assert_eq!(env(&[("LANG", "de_DE"), ("LANGUAGE", "C:fr")]), Lang::En);
        assert_eq!(env(&[("LANG", "de_DE"), ("LANGUAGE", "POSIX:fr")]), Lang::En);
        assert_eq!(env(&[("LANG", "ja_JP.UTF-8")]), Lang::En);
        for c in ["C", "POSIX", "C.UTF-8"] {
            assert_eq!(env(&[("LC_ALL", c), ("LANGUAGE", "nl"), ("LANG", "nl_NL")]), Lang::En, "{c}");
        }
    }

    #[test]
    fn system_lists_take_the_first_known() {
        assert_eq!(from_tags(["pt-BR", "fr-CA", "en-US"]), Lang::Fr);
        assert_eq!(from_tags(["de-Latn-AT"]), Lang::De);
        assert_eq!(from_tags(["ja-JP"]), Lang::En);
    }
}
