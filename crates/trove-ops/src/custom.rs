//! Menu actions the user declares in files, one desktop entry of `Type=Action` each. The format
//! is described in docs/actions.md.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::desktop::{AppInfo, Entry, Env, parse_desktop, read_text, script_arg, tokenize_exec};

/// Whether an action's command can be started here.
pub const RUNS_ACTIONS: bool = cfg!(unix);

/// The folders actions are read from, the user's first.
pub fn dirs() -> Vec<PathBuf> {
    let env = Env::from_env();
    std::iter::once(env.data_home).chain(env.data_dirs).map(|d| d.join("trove/actions")).collect()
}

/// The actions under `dirs` that apply to every one of `paths`, by name. A file name in an
/// earlier folder hides the same name in a later one.
pub fn matching(dirs: &[PathBuf], paths: &[PathBuf]) -> Vec<AppInfo> {
    if !RUNS_ACTIONS || paths.is_empty() {
        return Vec::new();
    }
    let env = Env::from_env();
    let mut entries = read(dirs);
    entries.retain(|e| {
        let tokens = tokenize_exec(&e.info.exec).unwrap_or_default();
        let program = tokens.first().filter(|_| names_stay_data(&tokens));
        !e.hidden
            && !e.no_display
            && e.try_exec.as_deref().is_none_or(|t| env.has_tool(t))
            && program.is_some_and(|p| env.has_tool(p))
    });
    for path in paths {
        if entries.is_empty() {
            break;
        }
        let mime = crate::open_with::mime_of(path);
        entries.retain(|e| e.mime_types.iter().any(|wanted| covers(wanted, &mime)));
    }
    let mut found: Vec<AppInfo> = entries.into_iter().map(|e| e.info).collect();
    found.sort_by_cached_key(|a| (a.name.to_lowercase(), a.id.clone()));
    found
}

/// Programs that run one of their arguments as code.
const INTERPRETERS: [&str; 24] = [
    "sh", "bash", "rbash", "dash", "zsh", "ksh", "mksh", "ash", "csh", "tcsh", "fish", "nu", "pwsh", "python", "perl",
    "ruby", "node", "nodejs", "php", "lua", "luajit", "julia", "Rscript", "gawk",
];

/// Programs that hand their arguments to a shell, so a file code is safe nowhere on their line.
const RUNNERS: [&str; 6] = ["su", "runuser", "flock", "script", "ssh", "watch"];

/// Whether no file name can become code. This allows a few shapes and refuses the rest, since
/// every program reads its flags its own way. A shell or interpreter gets file codes only as
/// `sh -c SCRIPT ...`, where the script gets the names through the environment, or after a script
/// file (`python3 tool.py %F`). Any other program gets them as arguments of their own.
fn names_stay_data(tokens: &[String]) -> bool {
    let named = |t: &String| ["%f", "%F", "%u", "%U"].iter().any(|code| t.contains(code));
    if !tokens.iter().any(named) {
        return true;
    }
    let program = |t: &str| t.rsplit('/').next().unwrap_or_default().to_owned();
    if tokens.iter().any(|t| RUNNERS.contains(&program(t).as_str())) {
        return false;
    }
    let interpreter = |t: &String| {
        let program = program(t);
        INTERPRETERS.contains(&program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'))
    };
    if let Some(at) = tokens.iter().position(interpreter) {
        let operand = |t: &&String| !t.starts_with(['-', '+']) && !named(t);
        return at == 0
            && match tokens.get(1).map(String::as_str) {
                Some("-c") => {
                    script_arg(tokens).is_some_and(|(script, _)| script == 2)
                        && tokens.get(2).is_some_and(|t| !t.starts_with(['-', '+', '%']))
                }
                _ => tokens.get(1).filter(operand).is_some(),
            };
    }
    tokens.iter().enumerate().filter(|(_, t)| named(t)).all(|(at, t)| {
        let code_flag = |f: &String| matches!(f.as_str(), "-c" | "-e" | "--command" | "--eval");
        let looks = t.contains(|c: char| c.is_whitespace() || "'\"()$;|&<>`".contains(c));
        let option = ["--command=", "--eval=", "--session-command="].iter().any(|o| t.starts_with(o));
        !looks && !option && !at.checked_sub(1).is_some_and(|before| code_flag(&tokens[before]))
    })
}

fn read(dirs: &[PathBuf]) -> Vec<Entry> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for dir in dirs {
        let Ok(files) = fs::read_dir(dir) else { continue };
        for path in files.flatten().map(|f| f.path()) {
            if path.extension().is_none_or(|x| x != "desktop") {
                continue;
            }
            let Some(id) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            if !seen.insert(id.clone()) {
                continue;
            }
            entries.extend(read_text(&path).and_then(|text| parse_desktop(&id, Path::new(&path), &text, "Action")));
        }
    }
    entries
}

fn covers(wanted: &str, mime: &str) -> bool {
    match wanted {
        "all/all" => true,
        "all/allfiles" => mime != "inode/directory",
        _ => match wanted.strip_suffix("/*") {
            Some(major) => mime.split_once('/').is_some_and(|(m, _)| m == major),
            None => wanted == mime,
        },
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_example_halves_the_width() {
        let doc = include_str!("../../../docs/actions.md");
        let example = doc.split("```ini").nth(1).unwrap().split("```").next().unwrap();
        let entry = parse_desktop("x.desktop", Path::new("/x.desktop"), example, "Action").unwrap();
        let run = crate::desktop::expand_exec(&entry.info, &[PathBuf::from("/a.png")]).unwrap().remove(0);
        assert_eq!(run.argv, ["magick", "mogrify", "-resize", "50%", "/a.png"]);
    }

    #[test]
    fn an_action_shows_only_when_it_covers_every_file_and_its_program_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let action = |file: &str, body: &str| {
            fs::write(dir.path().join(file), format!("[Desktop Entry]\nType=Action\n{body}")).unwrap();
        };
        action("images.desktop", "Name=Images\nExec=true %F\nMimeType=image/*;\n");
        action("any.desktop", "Name=Any file\nExec=true %F\nMimeType=all/allfiles;\n");
        action("missing.desktop", "Name=Missing\nExec=trove-no-such-tool %F\nMimeType=all/all;\n");
        action("off.desktop", "Name=Off\nExec=true\nMimeType=all/all;\nHidden=true\n");
        let names = |paths: &[&str]| -> Vec<String> {
            let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            matching(&[dir.path().to_path_buf()], &paths).into_iter().map(|a| a.name).collect()
        };
        assert_eq!(names(&["a.png", "b.jpg"]), ["Any file", "Images"]);
        assert_eq!(names(&["a.png", "b.txt"]), ["Any file"]);
        action("wrapped.desktop", "Name=Wrapped\nExec=env nice sh -c \"echo %f\"\nMimeType=all/all;\n");
        action("script.desktop", "Name=Script\nExec=sh -c \"echo %f\"\nMimeType=all/all;\n");
        action("eval.desktop", "Name=Eval\nExec=env nice sh -c %f\nMimeType=all/all;\n");
        assert_eq!(names(&["a.txt"]), ["Any file", "Script"]);

        let stays_data = |exec: &str| names_stay_data(&tokenize_exec(exec).unwrap());
        for exec in [
            "nice sh -cx %f",
            "nice sh -c -- %f",
            "sh -c -- %f",
            "sh -c %f",
            "bash -c -- \"cat %f\"",
            "bash -c -o pipefail \"cat %f\"",
            "python3 -c%f",
            "/usr/bin/python3.12 -c %f",
            "tool --command=%f",
            "tool -c %f",
            "su root -c \"cat %f\"",
            "su root -c %f",
            "flock /tmp/l -c \"cat %f\"",
            "flock /tmp/l sh -c \"cat %f\"",
            "script out.log -c \"cat %f\"",
            "watch cat %f",
        ] {
            assert!(!stays_data(exec), "{exec}");
        }
        for exec in [r#"sh -c "cat \"$1\"" _ %f"#, "python3 tool.py %F", "magick -resize 50%% %F"] {
            assert!(stays_data(exec), "{exec}");
        }
    }
}
