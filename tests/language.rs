#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

//! Tier 1 in a second language. The language is chosen once per process, so these tests have a
//! binary of their own.

use std::time::Duration;

use nd::test::{Size, TestApp};
use trove::Root;
use trove_i18n::Lang;

#[test]
fn a_window_shows_dutch_and_keeps_its_ids_english() {
    trove_i18n::set(Lang::Nl);
    nd::texts::translate_with(trove_i18n::framework);
    let dir = tempfile::Builder::new().prefix("trove-language").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = trove::demo_root_in(dir.path());
    let mut cx = TestApp::new();
    let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
        trove::init(cx);
        cx.new(|cx| Root::new(trove::Start::Path(home), window, cx))
    });
    cx.run_until_idle();
    window.root().clone().update(&mut cx, |root, cx| root.drain(Duration::from_secs(5), cx));
    cx.run_until_idle();

    let tree = cx.semantic_tree().snapshot();
    for text in ["Bladwijzers", "Prullenmand", "Persoonlijke map", "Map", "Vandaag, 09:00", "10 onderdelen"] {
        assert!(tree.contains(text), "no {text:?} in\n{tree}");
    }
    assert!(!tree.contains("Favourites"), "{tree}");
    assert!(tree.contains("files-table"), "{tree}");
}

#[test]
fn every_framework_text_is_translated() {
    let placeholders = |text: &'static str| {
        let mut names: Vec<_> = text.split('{').skip(1).filter_map(|rest| rest.split('}').next()).collect();
        names.sort_unstable();
        names
    };
    for lang in [Lang::Nl, Lang::Es, Lang::De, Lang::Fr] {
        let own = lang.framework_texts();
        let gone: Vec<_> = own.iter().filter(|(key, _)| !nd::texts::ALL.contains(key)).collect();
        assert!(gone.is_empty(), "{lang:?}: {gone:?}");
        for english in nd::texts::ALL {
            let translation = lang.framework(english).unwrap_or_else(|| panic!("{lang:?}: {english:?} is missing"));
            assert_eq!(placeholders(translation), placeholders(english), "{lang:?}: {english:?}");
        }
    }
}
