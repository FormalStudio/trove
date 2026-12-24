//! The colours Trove names itself: the disk usage map's, one for each of the extensions that
//! hold the most space and one for every other file. Everything else reads the theme's tokens.

use nd::prelude::*;
use nd::theme::Ground;

use trove_fs::DevTag;

use crate::treemap::SLOTS;

pub fn adwaita() -> bool {
    nd::theme::Preset::current() == nd::theme::Preset::Adwaita
}

/// The theme for what sits on the content pane, which has the view's text colours.
pub fn on_view(cx: &App) -> Theme {
    cx.theme().on(Ground::View)
}

pub fn inset_row(theme: &Theme) -> Div {
    h_flex().items_center().when(!adwaita(), |row| row.px(theme.spacing.sm))
}

/// Mid tones, so each reads against the light and the dark surface alike. The last is the one
/// every unranked file shares.
const MAP: [u32; SLOTS + 1] = [0x4c9be8, 0xe0a13a, 0x4fb37a, 0xb07ae6, 0xd9744a, 0x3fb4b0, 0xe36fa8, 0x8a93a3];

pub fn slot_color(slot: u8) -> Hsla {
    rgb(MAP[usize::from(slot).min(SLOTS)]).into()
}

/// The developer's view borrows four of the same colours.
pub fn tag_color(tag: DevTag) -> Hsla {
    let slot = match tag {
        DevTag::Worktree => 0,
        DevTag::Build => 4,
        DevTag::Deps => 3,
        DevTag::Cache => 5,
    };
    slot_color(slot)
}

/// Every colour above, for the appearance audit to let through.
pub fn map_colors() -> [Hsla; SLOTS + 1] {
    MAP.map(|hex| rgb(hex).into())
}
