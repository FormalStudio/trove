<p align="center"><img src="packaging/linux/dev.formalsnake.trove.png" width="160" alt="Trove icon"></p>

# Trove

A file manager for Linux, macOS and Windows that opens at once, even with a dead network mount
in the sidebar. Rust on [NativeDesktop](https://github.com/FormalStudio/NativeDesktop) (GPUI on
Linux, AppKit on macOS, Fluent on Windows), with tabs, three views, a preview pane, Quick Look
and search across Home.

![The list view with the preview pane on a picture](docs/images/list.png)

```
┌────────────────────────┐  flume   ┌───────────────────────────────────────────────┐
│ trove (nd, GPUI)       │ ───────▶ │ trove-fs       listing threads, watchers      │
│ window, tabs, sidebar, │          │ trove-ops      the operation queue            │
│ views, preview pane    │ ◀─────── │ trove-preview  previews, thumbnail pool       │
└────────────────────────┘          │ trove-search   index of Home, query engine    │
                                    └───────────────────────────────────────────────┘
```

The window thread never touches the disk: listings, stats, previews, thumbnails, copies and
search run on the core crates' own threads and report back over channels. Pinned to g815's
E-cores, a release build reaches its first frame in 178 ms whatever is mounted, shows the first
names of a 100k-entry folder 10 ms after you enter it, and ranks search results across 343k
entries in 0.4 to 2.4 ms per keystroke. Left alone it used at most one 10 ms tick of CPU in a
minute, focused or behind another window.

| | |
|---|---|
| ![Grid view with thumbnails](docs/images/grid.png) | ![Search across Home](docs/images/search.png) |
| ![Quick Look](docs/images/quicklook.png) | ![Columns view](docs/images/columns.png) |

## Features

- Tabs with their own history, folder, selection, sort and view: Ctrl+T, Ctrl+W, Ctrl+Tab,
  Alt+1..9. Middle-click a folder to open it in a tab, or a tab to close it.
- List, grid and columns views. Thumbnails are made off the main thread.
- Search from the second character, across the folder or all of Home, with a query language:
  `ext:pdf`, `kind:image`, `size:>10mb`, `modified:week`, `in:projects`, `"exact phrase"`,
  `*.rs` globs. Ranked results update per keystroke from a background index of Home.
- A preview pane (Ctrl+I) for pictures, video, audio, PDF, Markdown, text, archives and fonts, and
  Quick Look on Space.
- A sidebar of places, bookmarks, devices and network mounts with their free space, each row
  with its own menu.
  The sidebar and the preview pane resize, and keep their widths.
- Disk Usage (Ctrl+U, or a folder's or volume's menu): a folder's items largest first beside a
  treemap coloured by the extensions that hold the most space. Double-click a folder to go into
  it, and move what you find to the Trash from there. `trove --usage <folder>` opens it alone.
  Its Developer view lists linked git worktrees, build output (`target`, CMake trees, `.next`),
  dependencies (`node_modules`, virtual environments) and caches wherever they sit under the
  folder, largest first, and paints them on the map; `--usage <folder> --dev` starts there.
- `trove du [--dev] [--json] [--depth N] [--top N] [folder]` runs the same walk without a
  window and prints it, for a shell, a script or an agent. `--dev --json` gives each find's
  path, kind and bytes, and `reclaimable_bytes` with nested finds counted once.
- A network mount's folders are never read until clicked; only its free space is asked for,
  off the window thread. A folder that is slow to answer says "Waiting for server" after one
  second and the window stays responsive.
- Copy, move, rename, trash, restore, compress and extract run as queued jobs with progress,
  conflict handling and undo. A drag moves within a file system and copies to another; hold
  Ctrl to copy, or Shift to move. Dropping files from another app goes by what that app and the
  desktop agreed on. On GNOME, Ctrl copies, and Shift is the same as no key, so a drop on another
  file system copies. On wlroots compositors (Sway, labwc) a key pressed after the drag began is
  not seen, and the drop does what the other app prefers.
  What is outlined under the drag gets the files, and where nothing is outlined nothing takes them.
  Items that could not come along are counted in a notice.
  A drag held on a folder, a place or a part of the path opens it, on every platform, and one held
  near an edge scrolls.
  Make link in a file's menu puts a symbolic link beside it.
- The status bar adds up the selected files and, once walked, the selected folders, and its
  slider sets the size of the rows or tiles.
- Interop with the rest of the desktop on Linux: the freedesktop Trash, the shared thumbnail
  cache, GTK bookmarks, `recently-used.xbel`, and the GNOME Files clipboard format. On macOS and
  Windows it uses the system Trash and keeps its bookmarks and thumbnails in its own folders;
  Recent and Open with's app list are Linux only.
- Follows the system: light and dark, the accent colour, and matugen palettes, live.
- Writes an incident bundle when it crashes or hangs, with the last inputs and what was on screen.

## Install

### Linux

Needs Rust 1.98 (pinned by `rust-toolchain.toml`) and, to build, `libxkbcommon`, `wayland`,
`vulkan-loader`, `fontconfig`, `freetype`, `alsa-lib`.

```sh
git clone https://github.com/FormalStudio/trove
cd trove
fspec dev -- cargo build --release     # or plain `cargo build --release` where it links
install -Dm755 target/release/trove ~/.local/bin/trove
install -Dm644 packaging/linux/dev.formalsnake.trove.desktop ~/.local/share/applications/dev.formalsnake.trove.desktop
install -Dm644 packaging/linux/dev.formalsnake.trove.png ~/.local/share/icons/hicolor/512x512/apps/dev.formalsnake.trove.png
```

`trove %U` takes paths and `file://` URIs, so the desktop entry can be the default handler for
`inode/directory`: `xdg-mime default dev.formalsnake.trove.desktop inode/directory`.

### As the system file chooser

`trove --portal` is a D-Bus service: xdg-desktop-portal's FileChooser backend, so apps' Open
and Save dialogs open a Trove window. Trove is also `org.freedesktop.FileManager1`, so "Show in
folder" in a browser opens Trove with the file selected: a running Trove opens the window
itself, and with none running D-Bus starts `trove --file-manager`. To install both next to the
binary above:

```sh
mkdir -p ~/.local/share/dbus-1/services
for name in org.freedesktop.impl.portal.desktop.trove org.freedesktop.FileManager1; do
  sed "s|/usr/bin/trove|$HOME/.local/bin/trove|" packaging/linux/$name.service \
    > ~/.local/share/dbus-1/services/$name.service
done
install -Dm644 packaging/linux/trove.portal ~/.local/share/xdg-desktop-portal/portals/trove.portal
```

Then pick it for file choosing under `[preferred]` in your desktop's portals config (for
Hyprland, `~/.config/xdg-desktop-portal/hyprland-portals.conf`, keeping its `default=` line):
`org.freedesktop.impl.portal.FileChooser=trove`. xdg-desktop-portal reads its config when it
starts, so log out and back in (or `systemctl --user restart xdg-desktop-portal`).

### As the desktop's file preview

`trove --preview` is Quick Look for Trove and every other app: a D-Bus service,
`org.dwerg.FilePreview`, that shows an app's files in one window over the app and ends 30 seconds
after the last was closed. An app built with NativeDesktop calls it with `nd::system::quick_look`.
Without the service file Trove opens a simpler preview of its own. Install it as the two above:

```sh
sed "s|/usr/bin/trove|$HOME/.local/bin/trove|" packaging/linux/org.dwerg.FilePreview.service \
  > ~/.local/share/dbus-1/services/org.dwerg.FilePreview.service
```

`nd package linux` builds an AppImage into `target/nd/`.

### macOS

Needs Rust 1.98 and the Xcode command line tools.

```sh
cargo build --release
nd package mac            # .app, .pkg and .dmg in target/nd/
```

### Windows

Needs Rust 1.98 with the MSVC toolchain. From a Windows shell, `cargo build --release`; from
macOS or Linux, `cargo xwin build --release --target x86_64-pc-windows-msvc`.
`nd package windows` builds `Setup.exe`.

## Configuration

Preferences live in `~/.config/trove/config.toml` on Linux and in the platform's config folder
elsewhere, or per key as `TROVE_<KEY>`:

```toml
show_hidden = false
folders_first = true
default_view = "list"     # or "grid"
single_click = false
confirm_trash = false
network_thumbnails = false
list_zoom = 0             # 0 to 2, Ctrl+= and Ctrl+- in the list and columns views
grid_zoom = 1             # 0 to 4, the same in the grid
usage_developer = false   # Disk Usage opens on its Developer view
```

| Variable | Effect |
| --- | --- |
| `TROVE_DEMO=1` | start on fixed demo state |
| `TROVE_TRACE=1` | print milestones from process start to the first frame |

## Keyboard

The full table is in [docs/design.md](docs/design.md#keys). The ones to know: Enter opens,
Backspace goes up, Space is Quick Look, F2 renames, Ctrl+F searches, Ctrl+L edits the path,
Ctrl+H shows hidden files, Ctrl+1/2/3 switch view, Ctrl+= and Ctrl+- resize rows and tiles (Ctrl+0
resets), Alt+1..9 switch tab. `Cmd` replaces `Ctrl` on macOS.

## Development

```sh
just dev                  # run it; TROVE_DEMO=1 just dev for demo state
nd check                  # fmt, clippy, framework lints, appearance audit
nd test                   # tiers 1 and 2, parallel, no window
nd test --tier real       # tier 3, real windows
scripts/shots linux       # regenerate docs/images/ and docs/shots/linux.png
```

`src/root.rs` is the window and `src/tab.rs` one tab. `crates/` holds the file system, operations,
preview and search code, none of which depends on the UI. `docs/design.md` has the budgets and
contracts, and `CLAUDE.md` and `docs/agents/` the rules for agents working here.

## License

[MIT](LICENSE).
