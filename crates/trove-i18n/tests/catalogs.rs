//! Holds every `lang/*.toml` to the texts the code asks for.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::{TokenStream, TokenTree};

/// A key of the catalogs: one text, or the English singular of a counted one.
#[derive(Debug, PartialEq)]
enum Used {
    Text,
    Counted { one: String },
}

fn literal(token: Option<&TokenTree>) -> Option<String> {
    let token = TokenStream::from(token?.clone());
    syn::parse2::<syn::LitStr>(token).ok().map(|s| s.value())
}

/// The string literals among the macro's arguments, in order, up to the first named argument.
fn literals(args: TokenStream) -> Vec<String> {
    let args: Vec<TokenTree> = args.into_iter().collect();
    args.split(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','))
        .filter_map(|arg| match arg {
            [one] => literal(Some(one)),
            _ => None,
        })
        .collect()
}

fn scan(tokens: TokenStream, used: &mut BTreeMap<String, Used>) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    for (i, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => scan(group.stream(), used),
            TokenTree::Ident(name) => {
                let bang = matches!(tokens.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!');
                let Some(TokenTree::Group(args)) = tokens.get(i + 2).filter(|_| bang) else { continue };
                let found = literals(args.stream());
                match (name.to_string().as_str(), found.as_slice()) {
                    ("tr" | "tr_mark", [english, ..]) => {
                        used.insert(english.clone(), Used::Text);
                    }
                    ("tr_ctx", [context, english]) => {
                        used.insert(format!("{english}|{context}"), Used::Text);
                    }
                    ("tr_n", [one, other, ..]) => {
                        used.insert(other.clone(), Used::Counted { one: one.clone() });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn walk(dir: &Path, used: &mut BTreeMap<String, Used>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            // This crate only defines the macros.
            if !path.ends_with("trove-i18n") {
                walk(&path, used);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            scan(source.parse().unwrap_or_else(|e| panic!("{}: {e}", path.display())), used);
        }
    }
}

fn used() -> BTreeMap<String, Used> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut used = BTreeMap::new();
    walk(&root.join("src"), &mut used);
    walk(&root.join("crates"), &mut used);
    used
}

fn catalog(code: &str) -> toml::Table {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("lang/{code}.toml"));
    std::fs::read_to_string(path).unwrap().parse().unwrap()
}

/// The `{name}`s of `text`.
fn placeholders(text: &str) -> BTreeSet<&str> {
    text.split('{')
        .skip(1)
        .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
        .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        .collect()
}

const CODES: [&str; 4] = ["nl", "es", "de", "fr"];

#[test]
fn every_catalog_holds_exactly_the_texts_in_use() {
    let used = used();
    assert!(used.len() > 500, "only {} texts found in the sources", used.len());
    for code in CODES {
        let catalog = catalog(code);
        let missing: Vec<_> = used.keys().filter(|key| !catalog.contains_key(*key)).collect();
        let unused: Vec<_> = catalog.keys().filter(|key| !used.contains_key(*key)).collect();
        assert!(missing.is_empty() && unused.is_empty(), "{code}: missing {missing:#?}, unused {unused:#?}");
    }
}

#[test]
fn translations_keep_the_placeholders_and_every_plural_form() {
    let used = used();
    for code in CODES {
        let catalog = catalog(code);
        for (key, used) in &used {
            let Some(value) = catalog.get(key) else { continue };
            // A context after `|` is part of the key, not of the text.
            let english = key.split_once('|').map_or(key.as_str(), |(text, _)| text);
            let pairs = match used {
                Used::Text => vec![(english, value.as_str())],
                Used::Counted { one } => {
                    let form = |name| value.get(name).and_then(|v| v.as_str());
                    vec![(one.as_str(), form("one")), (english, form("other"))]
                }
            };
            for (english, translation) in pairs {
                let translation = translation.unwrap_or_else(|| panic!("{code}: {key}: a form is missing"));
                assert!(!translation.is_empty(), "{code}: {key}: empty");
                assert_eq!(placeholders(translation), placeholders(english), "{code}: {key}: {translation}");
            }
        }
    }
}
