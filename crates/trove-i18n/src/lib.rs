//! The interface's texts in the system's language. The English text is written at the call site
//! and is the key into `lang/<code>.toml`; a text a catalog lacks shows in English.
//!
//! The language is chosen once, by [`init`]. Until then, and in every test that does not call
//! [`set`], it is English.

use std::fmt::{Display, Write};
use std::sync::OnceLock;

mod locale;

pub use locale::from_tags;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    En,
    Nl,
    Es,
    De,
    Fr,
}

struct Catalog {
    single: &'static [(&'static str, &'static str)],
    plural: &'static [(&'static str, &'static str, &'static str)],
    nd: &'static [(&'static str, &'static str)],
}

include!(concat!(env!("OUT_DIR"), "/catalogs.rs"));

static ACTIVE: OnceLock<Lang> = OnceLock::new();

/// Takes the system's language for the rest of the process. `TROVE_LANG` overrides it: the
/// tests that start the app as its own process set it, and macOS ignores the locale variables.
pub fn init() {
    let asked = std::env::var("TROVE_LANG").ok().filter(|tag| !tag.is_empty());
    let _ = ACTIVE.set(asked.map_or_else(locale::system, |tag| from_tags([tag.as_str()])));
}

/// Takes `lang` for the rest of the process. The first choice stays.
pub fn set(lang: Lang) {
    let _ = ACTIVE.set(lang);
}

pub fn lang() -> Lang {
    ACTIVE.get().copied().unwrap_or_default()
}

fn find(texts: &'static [(&'static str, &'static str)], english: &str) -> Option<&'static str> {
    let found = texts.binary_search_by(|(key, _)| (*key).cmp(english));
    found.ok().map(|i| texts[i].1)
}

impl Lang {
    fn catalog(self) -> Option<&'static Catalog> {
        match self {
            Lang::En => None,
            Lang::Nl => Some(&NL),
            Lang::Es => Some(&ES),
            Lang::De => Some(&DE),
            Lang::Fr => Some(&FR),
        }
    }

    /// Whether `n` takes the singular form.
    pub fn is_one(self, n: u64) -> bool {
        match self {
            Lang::Fr => n <= 1,
            _ => n == 1,
        }
    }

    pub fn decimal(self) -> char {
        if self == Lang::En { '.' } else { ',' }
    }

    /// `n` with its thousands grouped. Spanish leaves four digits together.
    pub fn group(self, n: u64) -> String {
        let separator = match self {
            Lang::En | Lang::Fr => '\u{202f}',
            Lang::Nl | Lang::Es | Lang::De => '.',
        };
        let digits = n.to_string();
        if self == Lang::Es && digits.len() < 5 {
            return digits;
        }
        let mut out = String::with_capacity(digits.len() + digits.len() / 3 * separator.len_utf8());
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push(separator);
            }
            out.push(c);
        }
        out
    }

    /// The translation of `english`, or `english` itself: a message built elsewhere passes as it is.
    pub fn text(self, english: &str) -> &str {
        self.catalog().and_then(|c| find(c.single, english)).unwrap_or(english)
    }

    /// The entries of `lang/nd.<code>.toml`: NativeDesktop's own texts, less those that read the
    /// same in Trove's catalog.
    pub fn framework_texts(self) -> &'static [(&'static str, &'static str)] {
        self.catalog().map_or(&[], |c| c.nd)
    }

    /// The translation of a text NativeDesktop writes itself.
    pub fn framework(self, english: &str) -> Option<&'static str> {
        find(self.framework_texts(), english).or_else(|| find(self.catalog()?.single, english))
    }

    fn plural(self, n: u64, one: &'static str, other: &'static str) -> &'static str {
        let forms = self.catalog().and_then(|c| {
            let found = c.plural.binary_search_by(|(key, ..)| (*key).cmp(other));
            found.ok().map(|i| (c.plural[i].1, c.plural[i].2))
        });
        let (one, other) = forms.unwrap_or((one, other));
        if self.is_one(n) { one } else { other }
    }
}

pub fn text(english: &str) -> &str {
    lang().text(english)
}

/// What `nd::texts::translate_with` takes.
pub fn framework(english: &'static str) -> &'static str {
    lang().framework(english).unwrap_or(english)
}

/// A number formatted with a decimal point, rewritten as the language writes it.
pub fn decimal(mut number: String) -> String {
    let mark = lang().decimal();
    if mark != '.'
        && let Some(at) = number.find('.')
    {
        number.replace_range(at..=at, mark.encode_utf8(&mut [0; 4]));
    }
    number
}

pub fn group(n: u64) -> String {
    lang().group(n)
}

/// `template` with each `{name}` replaced by the argument of that name.
pub fn fill(template: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let arg = rest.find('}').and_then(|close| {
            let name = &rest[1..close];
            args.iter().find(|(n, _)| *n == name).map(|(_, value)| (close, value))
        });
        match arg {
            Some((close, value)) => {
                // Writing into a String only fails when the value's own Display does.
                let _ = write!(out, "{value}");
                rest = &rest[close + 1..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The form of a counted text for `n`, with `{count}` filled in.
pub fn count(n: u64, one: &'static str, other: &'static str, args: &[(&str, &dyn Display)]) -> String {
    let lang = lang();
    let template = lang.plural(n, one, other);
    let grouped;
    let number: &dyn Display = if n < 1000 {
        &n
    } else {
        grouped = lang.group(n);
        &grouped
    };
    // `{count}` is the only placeholder of most counted texts, and every folder row writes one.
    if args.is_empty() {
        return fill(template, &[("count", number)]);
    }
    let mut all: Vec<(&str, &dyn Display)> = vec![("count", number)];
    all.extend_from_slice(args);
    fill(template, &all)
}

/// The text for `english`. With named arguments it fills the `{name}` placeholders into a
/// `String`; without, it is the `&'static str` itself.
#[macro_export]
macro_rules! tr {
    ($english:literal $(,)?) => {
        $crate::text($english)
    };
    ($english:literal, $($name:ident = $value:expr),+ $(,)?) => {
        $crate::fill($crate::text($english), &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),+])
    };
}

/// A counted text: `tr_n!(n, "{count} item", "{count} items")`.
#[macro_export]
macro_rules! tr_n {
    ($n:expr, $one:literal, $other:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::count($n as u64, $one, $other, &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),*])
    };
}

/// An English text that needs its own translation where it means something else, such as a
/// noun that reads like a verb elsewhere: `tr_ctx!("key", "Home")`. Its key is `Home|key`.
#[macro_export]
macro_rules! tr_ctx {
    ($context:literal, $english:literal) => {
        $crate::context(concat!($english, "|", $context), $english)
    };
}

pub fn context(key: &'static str, english: &'static str) -> &'static str {
    let found = text(key);
    if std::ptr::eq(found, key) { english } else { found }
}

/// Marks a text in a constant table for the catalogs; [`text`] translates it where it shows.
#[macro_export]
macro_rules! tr_mark {
    ($english:literal) => {
        $english
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_fill_by_name() {
        assert_eq!(fill("{b} in {a}, {a} {unknown} {", &[("a", &1), ("b", &"two")]), "two in 1, 1 {unknown} {");
    }

    #[test]
    fn numbers_group_as_the_language_writes_them() {
        assert_eq!(Lang::En.group(100_000), "100\u{202f}000");
        assert_eq!(Lang::Nl.group(1_234_567), "1.234.567");
        assert_eq!(Lang::Es.group(1234), "1234");
        assert_eq!(Lang::Es.group(12_345), "12.345");
        assert_eq!(Lang::De.group(999), "999");
    }

    #[test]
    fn french_takes_the_singular_for_nothing() {
        assert!(Lang::Fr.is_one(0) && Lang::Fr.is_one(1) && !Lang::Fr.is_one(2));
        assert!(!Lang::En.is_one(0) && Lang::De.is_one(1));
    }
}
