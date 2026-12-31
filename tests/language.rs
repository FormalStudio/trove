#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 1 in a second language. The language is chosen once per process, so these tests have a
//! binary of their own.

use std::time::Duration;

use nd::test::{Size, TestApp};
use trove::Root;
use trove_i18n::Lang;

#[test]
fn a_window_shows_dutch_and_keeps_its_ids_english() {
    trove_i18n::set(Lang::Nl);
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
