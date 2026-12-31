# Interface texts

Every text a person reads is written in English at the call site and looked up in
`crates/trove-i18n/lang/{nl,es,de,fr}.toml`. The English text is the key.

| Case | Write |
| --- | --- |
| Fixed text | `tr!("Move to Trash")` |
| Names and numbers in it | `tr!("Copying {name}", name = name)` |
| Counted | `tr_n!(n, "{count} item", "{count} items")` |
| Same English, other meaning | `tr_ctx!("key", "Home")`, catalog key `Home\|key` |
| Constant tables | `tr_mark!("Name")`, then `trove_i18n::text(..)` where it shows |

To add or change a text, edit the call site and the entry in all four catalogs.
`cargo test -p trove-i18n` fails on a missing or unused key, a placeholder that differs from the
English one and an incomplete plural.

NativeDesktop writes some texts itself (menus, tooltips, dialog buttons, the preview). They are
translated in `lang/nd.{nl,es,de,fr}.toml`; one that reads the same in Trove's own catalog needs no
entry. After an nd upgrade `cargo test --test language` names the ones that are missing or gone.

Ids, stored keys (settings, sessions, folder views, saved undo), automation ids, log lines, command
line output and text matched against another program stay English. Never store or compare a
translated text. Sort and group on the enum or id and translate at display.

Tests run in English. A test that wants another language calls `trove_i18n::set` in its own test
binary (`tests/language.rs`); a test that starts the app as a process sets `TROVE_LANG=en`.
