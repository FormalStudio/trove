# Custom menu actions

A file in `~/.local/share/trove/actions/` adds an item to the context menu on files and
folders (Linux and macOS). `trove/actions/` under each `$XDG_DATA_DIRS` entry is read too; a file
in your own folder hides a system one of the same name. The files are read when the menu opens.

The file name ends in `.desktop`:

```ini
[Desktop Entry]
Type=Action
Name=Halve the width
MimeType=image/jpeg;image/png;
Exec=magick mogrify -resize 50%% %F
```

| Key | Meaning |
| --- | --- |
| `Name` | The menu item. |
| `Exec` | The command, with the Desktop Entry field codes: `%F` every selected file, `%f` one run per file, `%U` and `%u` the same as URIs. |
| `MimeType` | The types it applies to, `;` separated. `image/*` takes a whole group, `inode/directory` folders, `all/allfiles` any file and `all/all` anything. The item shows when every selected item matches. |
| `TryExec` | A program that has to be installed. The first word of `Exec` has to be in any case. |
| `Icon` | An icon theme name (Linux). |
| `Terminal` | `true` runs it in your terminal. |
| `Hidden` | `true` turns it off. |

Write a file code as an argument of its own (`%F`, or `--input=%f`). A file name must never
run as code, so with a shell or interpreter only two forms take file codes:

- `sh -c "…" …` (bash, zsh or fish too), with `-c` first and the script right after it. Names
  inside the script reach it through the environment; arguments after it are `$0`, `$1` and so on.
- a script file, as in `python3 tool.py %F`.

An action with a file code in any other such line (`nice sh -c "…"`, `python3 -c …`), in a
quoted command, or after `-c`, `-e`, `--command` or `--eval` is not shown. The check does not
know every program that runs its arguments; `su`, `runuser`, `flock`, `script`, `ssh` and `watch`
lines never take a file code. Inside your script, pass a name
to a second interpreter as an argument, never as part of its code (`python3 -c "print('%f')"`).
