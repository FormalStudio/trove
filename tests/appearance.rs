//! Tier 2: the appearance audit. Every window in light, dark and matugen themes on each backend
//! kind; fails on a colour that is not a theme token and on text under WCAG contrast. Runs in
//! `nd check` and `nd test`.

fn main() {
    nd::audit::Audit::new("trove", trove::app)
        .window("main", |cx| trove::open_demo(cx).id())
        .window("panes", trove::open_panes_demo)
        .window("quicklook", trove::open_quicklook_demo)
        .window("conflict", trove::open_conflict_demo)
        .window("picker", trove::open_picker_demo)
        .window("properties", trove::properties::open_demo)
        .window("batch-rename", trove::batch_rename::open_demo)
        .window("apps", trove::app_chooser::open_demo)
        .window("preferences", trove::open_preferences_demo)
        .window("shortcuts", trove::open_shortcuts_demo)
        .window("send", trove::send::open_demo)
        .window("usage", trove::usage::open_demo)
        .window("unlock", trove::drives::open_unlock_demo)
        .window("connect", trove::drives::open_connect_demo)
        .window("erase", trove::drives::open_erase_demo)
        .allow(trove::map_colors())
        .run()
}
