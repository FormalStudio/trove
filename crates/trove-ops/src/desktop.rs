//! Desktop entries, `mimeapps.list`, and Exec field codes, per the freedesktop.org Desktop Entry,
//! Association and Menu specifications.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use trove_i18n::tr;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};

const PATH_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'/').remove(b'-').remove(b'_').remove(b'.').remove(b'~');

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppInfo {
    /// Desktop file id, e.g. "org.gnome.TextEditor.desktop".
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    /// The Exec line, unexpanded.
    pub exec: String,
    pub terminal: bool,
    pub desktop_file: Option<PathBuf>,
}

/// The apps that can open a type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Apps {
    pub list: Vec<AppInfo>,
    /// The first of `list` is the default. False when there is none, or it is one that is not listed.
    pub default_first: bool,
}

impl Apps {
    /// The default, when it is listed, and the others.
    pub fn split(&self) -> (Option<&AppInfo>, &[AppInfo]) {
        match self.list.split_first() {
            Some((first, others)) if self.default_first => (Some(first), others),
            _ => (None, &self.list),
        }
    }
}

/// Where everything is looked up. Built from the environment in production; tests pass their own.
#[derive(Clone, Debug)]
pub struct Env {
    pub data_home: PathBuf,
    pub data_dirs: Vec<PathBuf>,
    pub config_home: PathBuf,
    pub config_dirs: Vec<PathBuf>,
    pub path: Vec<PathBuf>,
    /// `$TERMINAL`.
    pub terminal: Option<String>,
}

impl Env {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        let home = var("HOME").map(PathBuf::from).unwrap_or_default();
        let abs = |v: Option<std::ffi::OsString>, fallback: PathBuf| {
            v.map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or(fallback)
        };
        let split = |v: Option<std::ffi::OsString>, fallback: &[&str]| -> Vec<PathBuf> {
            match v {
                Some(v) => std::env::split_paths(&v).filter(|p| p.is_absolute()).collect(),
                None => fallback.iter().map(PathBuf::from).collect(),
            }
        };
        let data_home = abs(var("XDG_DATA_HOME"), home.join(".local/share"));
        let mut data_dirs = split(var("XDG_DATA_DIRS"), &["/usr/local/share", "/usr/share"]);
        // Flatpak exports its launchers here whether or not XDG_DATA_DIRS lists them.
        let flatpak_user = abs(var("FLATPAK_USER_DIR"), data_home.join("flatpak"));
        let flatpak_system = abs(var("FLATPAK_SYSTEM_DIR"), PathBuf::from("/var/lib/flatpak"));
        for exports in [flatpak_user, flatpak_system].map(|dir| dir.join("exports/share")) {
            if !data_dirs.contains(&exports) {
                data_dirs.push(exports);
            }
        }
        Self {
            data_home,
            data_dirs,
            config_home: abs(var("XDG_CONFIG_HOME"), home.join(".config")),
            config_dirs: split(var("XDG_CONFIG_DIRS"), &["/etc/xdg"]),
            path: var("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default(),
            terminal: var("TERMINAL").map(|t| t.to_string_lossy().into_owned()),
        }
    }

    /// Application directories, highest priority first.
    pub fn application_dirs(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.data_home.clone()];
        roots.extend(self.data_dirs.iter().cloned());
        roots.into_iter().map(|r| r.join("applications")).collect()
    }

    /// `mimeapps.list` files, highest priority first: user config, system config, then the
    /// legacy locations under the data directories.
    pub fn mimeapps_files(&self) -> Vec<PathBuf> {
        let mut out = vec![self.config_home.join("mimeapps.list")];
        out.extend(self.config_dirs.iter().map(|d| d.join("mimeapps.list")));
        out.push(self.data_home.join("applications/mimeapps.list"));
        out.extend(self.data_dirs.iter().map(|d| d.join("applications/mimeapps.list")));
        out
    }

    pub fn has_tool(&self, tool: &str) -> bool {
        self.find_tool(tool).is_some()
    }

    pub fn find_tool(&self, tool: &str) -> Option<PathBuf> {
        if tool.contains('/') {
            return Path::new(tool).is_file().then(|| PathBuf::from(tool));
        }
        self.path.iter().map(|d| d.join(tool)).find(|p| p.is_file())
    }
}

#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) info: AppInfo,
    pub(crate) mime_types: Vec<String>,
    pub(crate) no_display: bool,
    pub(crate) hidden: bool,
    pub(crate) try_exec: Option<String>,
}

#[derive(Debug, Default)]
struct MimeApps {
    default: HashMap<String, Vec<String>>,
    added: HashMap<String, Vec<String>>,
    removed: HashMap<String, Vec<String>>,
}

#[derive(Debug)]
pub struct Registry {
    pub env: Env,
    entries: Vec<Entry>,
    by_id: HashMap<String, usize>,
    base: HashMap<String, Vec<String>>,
    /// Highest priority first.
    mimeapps: Vec<MimeApps>,
    stamp: Vec<(PathBuf, Option<SystemTime>)>,
}

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn stamp_of(env: &Env) -> Vec<(PathBuf, Option<SystemTime>)> {
    env.application_dirs().into_iter().chain(env.mimeapps_files()).map(|p| (p.clone(), mtime(&p))).collect()
}

impl Registry {
    pub fn load(env: Env) -> Self {
        let mut entries: Vec<Entry> = Vec::new();
        let mut by_id: HashMap<String, usize> = HashMap::new();
        let dirs = env.application_dirs();
        for dir in &dirs {
            let mut files = collect_desktop_files(dir);
            files.sort();
            for (id, path) in files {
                if by_id.contains_key(&id) {
                    continue;
                }
                let Some(text) = read_text(&path) else { continue };
                if let Some(entry) = parse_desktop(&id, &path, &text, "Application") {
                    by_id.insert(id, entries.len());
                    entries.push(entry);
                }
            }
        }
        let mut base: HashMap<String, Vec<String>> = HashMap::new();
        for e in &entries {
            for mime in &e.mime_types {
                push_unique(base.entry(mime.clone()).or_default(), &e.info.id);
            }
        }
        for dir in &dirs {
            let Some(text) = read_text(&dir.join("mimeinfo.cache")) else { continue };
            for (mime, ids) in parse_group(&text, "MIME Cache") {
                for id in ids {
                    if by_id.contains_key(&id) {
                        push_unique(base.entry(mime.clone()).or_default(), &id);
                    }
                }
            }
        }
        let mimeapps = env
            .mimeapps_files()
            .iter()
            .filter_map(|p| read_text(p))
            .map(|text| MimeApps {
                default: parse_group(&text, "Default Applications").into_iter().collect(),
                added: parse_group(&text, "Added Associations").into_iter().collect(),
                removed: parse_group(&text, "Removed Associations").into_iter().collect(),
            })
            .collect();
        let stamp = stamp_of(&env);
        Self { env, entries, by_id, base, mimeapps, stamp }
    }

    pub fn is_stale(&self) -> bool {
        stamp_of(&self.env) != self.stamp
    }

    pub fn app(&self, id: &str) -> Option<&AppInfo> {
        self.by_id.get(id).map(|&i| &self.entries[i].info)
    }

    fn ids_for(&self, mime: &str) -> Vec<String> {
        let mut list = self.base.get(mime).cloned().unwrap_or_default();
        for f in self.mimeapps.iter().rev() {
            if let Some(removed) = f.removed.get(mime) {
                list.retain(|id| !removed.contains(id));
            }
            if let Some(added) = f.added.get(mime) {
                for id in added.iter().rev() {
                    list.retain(|x| x != id);
                    list.insert(0, id.clone());
                }
            }
        }
        list
    }

    fn configured_default(&self, mime: &str) -> Option<String> {
        self.mimeapps
            .iter()
            .filter_map(|f| f.default.get(mime))
            .flatten()
            .find(|id| self.by_id.contains_key(id.as_str()))
            .cloned()
    }

    /// The app that opens `mime`, whether or not it is listed (a NoDisplay one still opens).
    pub fn default_app(&self, mime: &str) -> Option<&AppInfo> {
        let id = self
            .configured_default(mime)
            .or_else(|| self.ids_for(mime).into_iter().find(|id| self.by_id.contains_key(id.as_str())))
            .or_else(|| {
                (mime.starts_with("text/") && mime != "text/plain")
                    .then(|| self.default_app("text/plain").map(|a| a.id.clone()))
                    .flatten()
            })?;
        self.app(&id)
    }

    /// Apps that can open `mime`, default first. NoDisplay, Hidden and entries whose TryExec is
    /// missing are left out.
    pub fn apps_for(&self, mime: &str) -> Apps {
        let mut ids = self.ids_for(mime);
        if mime.starts_with("text/") && mime != "text/plain" {
            for id in self.ids_for("text/plain") {
                push_unique(&mut ids, &id);
            }
        }
        let default = self.default_app(mime).map(|a| a.id.clone());
        if let Some(default) = &default {
            ids.retain(|id| id != default);
            ids.insert(0, default.clone());
        }
        let list: Vec<_> = ids
            .iter()
            .filter_map(|id| self.by_id.get(id.as_str()).map(|&i| &self.entries[i]))
            .filter(|e| !e.no_display && !e.hidden && e.try_exec.as_deref().is_none_or(|t| self.env.has_tool(t)))
            .map(|e| e.info.clone())
            .collect();
        let default_first = list.first().is_some_and(|app| Some(&app.id) == default.as_ref());
        Apps { list, default_first }
    }
}

impl Registry {
    /// Every app a launcher would show, by name.
    pub fn all_apps(&self) -> Vec<AppInfo> {
        let mut all: Vec<AppInfo> = self
            .by_id
            .values()
            .map(|&i| &self.entries[i])
            .filter(|e| !e.no_display && !e.hidden && e.try_exec.as_deref().is_none_or(|t| self.env.has_tool(t)))
            .map(|e| e.info.clone())
            .collect();
        all.sort_by_cached_key(|a| (a.name.to_lowercase(), a.id.clone()));
        all
    }
}

fn push_unique(v: &mut Vec<String>, id: &str) {
    if !v.iter().any(|x| x == id) {
        v.push(id.to_owned());
    }
}

/// A regular file's text. Opening a FIFO waits for a writer that never comes.
pub(crate) fn read_text(path: &Path) -> Option<String> {
    fs::metadata(path).ok()?.is_file().then(|| fs::read_to_string(path).ok())?
}

/// The desktop files under `root`, each with its id. An id is the path from `root`, so a file
/// that links also lead to keeps the id of its own place: links are followed only once every
/// real folder is walked, in order, and never into a folder walked before.
fn collect_desktop_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut folders = vec![root.to_path_buf()];
    let mut links = BTreeSet::new();
    while let Some(dir) = folders.pop().or_else(|| links.pop_first()) {
        if !fs::canonicalize(&dir).is_ok_and(|real| seen.insert(real)) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let kind = entry.file_type().ok();
            if kind.is_some_and(|t| t.is_dir()) {
                folders.push(path);
            } else if kind.is_some_and(|t| t.is_symlink()) && path.is_dir() {
                links.insert(path);
            } else if path.extension() == Some(OsStr::new("desktop"))
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push((rel.to_string_lossy().replace('/', "-"), path));
            }
        }
    }
    out
}

/// Values of one group of an INI-like file, each split on unescaped `;`.
fn parse_group(text: &str, group: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            inside = rest.strip_suffix(']') == Some(group);
        } else if inside
            && !line.starts_with('#')
            && let Some((k, v)) = line.split_once('=')
        {
            let ids = v.split(';').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
            out.push((k.trim().to_owned(), ids));
        }
    }
    out
}

fn unescape_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

pub(crate) fn parse_desktop(id: &str, path: &Path, text: &str, kind: &str) -> Option<Entry> {
    let mut inside = false;
    let (mut name, mut exec, mut icon, mut mime, mut try_exec) = (None, None, None, String::new(), None);
    let (mut no_display, mut hidden, mut terminal, mut kind_ok) = (false, false, false, true);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            if inside {
                break;
            }
            inside = line == "[Desktop Entry]";
            continue;
        }
        if !inside || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "Type" => kind_ok = v == kind,
            "Name" => name = Some(unescape_value(v)),
            "Exec" => exec = Some(unescape_value(v)),
            "Icon" => icon = Some(v.to_owned()).filter(|i| !i.is_empty()),
            "MimeType" => mime = v.to_owned(),
            "TryExec" => try_exec = Some(v.to_owned()).filter(|t| !t.is_empty()),
            "NoDisplay" => no_display = v == "true",
            "Hidden" => hidden = v == "true",
            "Terminal" => terminal = v == "true",
            _ => {}
        }
    }
    if !kind_ok {
        return None;
    }
    let exec = exec?;
    let name = name.unwrap_or_else(|| id.trim_end_matches(".desktop").to_owned());
    Some(Entry {
        info: AppInfo { id: id.to_owned(), name, icon, exec, terminal, desktop_file: Some(path.to_path_buf()) },
        mime_types: mime.split(';').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect(),
        no_display,
        hidden,
        try_exec,
    })
}

/// Splits an Exec value into arguments: spaces separate, double quotes group, and inside quotes
/// a backslash escapes `"`, `` ` ``, `$` and `\`.
pub(crate) fn tokenize_exec(exec: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_arg = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' => quoted = false,
                '\\' => match chars.next() {
                    Some(n @ ('"' | '`' | '$' | '\\')) => cur.push(n),
                    Some(n) => {
                        cur.push('\\');
                        cur.push(n);
                    }
                    None => cur.push('\\'),
                },
                _ => cur.push(c),
            }
        } else {
            match c {
                '"' => {
                    quoted = true;
                    in_arg = true;
                }
                ' ' | '\t' => {
                    if in_arg {
                        args.push(std::mem::take(&mut cur));
                        in_arg = false;
                    }
                }
                _ => {
                    cur.push(c);
                    in_arg = true;
                }
            }
        }
    }
    if quoted {
        return Err(tr!("Unterminated quote in the Exec line").into());
    }
    if in_arg {
        args.push(cur);
    }
    Ok(args)
}

fn file_uri(p: &Path) -> String {
    format!("file://{}", percent_encode(p.as_os_str().as_encoded_bytes(), PATH_SET))
}

/// A command to spawn. `env` carries the file-derived values that the Exec line's shell script
/// reads through `$TROVE_ARG_n` references.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Launch {
    pub argv: Vec<OsString>,
    pub env: Vec<(String, OsString)>,
    pub cwd: Option<PathBuf>,
}

const SHELLS: [&str; 8] = ["sh", "bash", "dash", "zsh", "ksh", "mksh", "ash", "fish"];

fn basename(t: &str) -> &str {
    t.rsplit('/').next().unwrap_or(t)
}

fn is_env_assignment(t: &str) -> bool {
    t.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The script argument of `[env [-flags] [NAME=value]...] <shell> [-flags] -c <script>`: its index
/// and whether the shell is fish.
pub(crate) fn script_arg(tokens: &[String]) -> Option<(usize, bool)> {
    let mut i = 0;
    if tokens.first().map(|t| basename(t)) == Some("env") {
        i = 1;
        while let Some(t) = tokens.get(i) {
            if matches!(t.as_str(), "-u" | "-C" | "--unset" | "--chdir") {
                i += 2;
            } else if (t.starts_with('-') && t != "-") || is_env_assignment(t) {
                i += 1;
            } else {
                break;
            }
        }
    }
    let shell = basename(tokens.get(i)?);
    if !SHELLS.contains(&shell) {
        return None;
    }
    let mut j = i + 1;
    while let Some(t) = tokens.get(j) {
        let flags = t.strip_prefix('-').filter(|f| !f.is_empty())?;
        j += 1;
        if flags == "-" {
            return None;
        }
        if flags.starts_with('-') {
            continue;
        }
        if flags.contains('c') {
            return (j < tokens.len()).then_some((j, shell == "fish"));
        }
        // `-o name` and `-O name` take the next token.
        if flags.ends_with(['o', 'O']) {
            j += 1;
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq)]
enum Quoting {
    Bare,
    Single,
    Double,
}

// File names must never become script text: any quoting of them is a bet on which shell parses it
// and how, and fish, nested double quotes and `$(...)` have each lost that bet. The child's
// environment carries the value, and the script only ever holds a reference to it.
struct Script<'a> {
    text: String,
    env: &'a mut Vec<(String, OsString)>,
    state: Quoting,
    escaped: bool,
    fish: bool,
}

impl<'a> Script<'a> {
    fn new(env: &'a mut Vec<(String, OsString)>, fish: bool) -> Self {
        Self { text: String::new(), env, state: Quoting::Bare, escaped: false, fish }
    }

    /// Tracks the quote the script text so far is in, so a reference can close and reopen it.
    fn literal(&mut self, c: char) {
        self.text.push(c);
        if self.escaped {
            self.escaped = false;
            return;
        }
        match (self.state, c) {
            (Quoting::Bare | Quoting::Double, '\\') => self.escaped = true,
            (Quoting::Single, '\\') if self.fish => self.escaped = true,
            (Quoting::Bare, '\'') => self.state = Quoting::Single,
            (Quoting::Bare, '"') => self.state = Quoting::Double,
            (Quoting::Double, '"') | (Quoting::Single, '\'') => self.state = Quoting::Bare,
            _ => {}
        }
    }

    fn reference(&mut self, value: OsString) {
        // A backslash right before the code would escape the reference's own first quote. Read it
        // as the shell would have read it before a file name: dropped when bare, literal in quotes.
        if std::mem::take(&mut self.escaped) {
            if self.state == Quoting::Bare {
                self.text.pop();
            } else {
                self.text.push('\\');
            }
        }
        let name = format!("TROVE_ARG_{}", self.env.len() + 1);
        let quote = match self.state {
            Quoting::Bare => "",
            Quoting::Single => "'",
            Quoting::Double => "\"",
        };
        self.text.push_str(&format!("{quote}\"${name}\"{quote}"));
        self.env.push((name, value));
    }

    fn values(&mut self, values: Vec<OsString>) {
        for (n, v) in values.into_iter().filter(|v| !v.is_empty()).enumerate() {
            if n > 0 {
                self.literal(' ');
            }
            self.reference(v);
        }
    }
}

fn expand_inline(arg: &str, app: &AppInfo, batch: &[PathBuf], mut script: Option<Script<'_>>) -> OsString {
    let mut out = OsString::with_capacity(arg.len());
    let mut chars = arg.chars();
    // In a script %F and %U take every file; elsewhere an inline code takes the first.
    let files = |all: bool| if all { batch } else { &batch[..batch.len().min(1)] };
    while let Some(c) = chars.next() {
        let code = if c == '%' { chars.next() } else { None };
        let values: Vec<OsString> = match code {
            _ if c != '%' || code == Some('%') => {
                match &mut script {
                    Some(s) => s.literal(c),
                    None => out.push(c.encode_utf8(&mut [0; 4])),
                }
                continue;
            }
            Some(k @ ('f' | 'F')) => files(k == 'F' && script.is_some()).iter().map(|f| f.into()).collect(),
            Some(k @ ('u' | 'U')) => files(k == 'U' && script.is_some()).iter().map(|f| file_uri(f).into()).collect(),
            Some('i') => vec![app.icon.clone().unwrap_or_default().into()],
            Some('c') => vec![app.name.clone().into()],
            Some('k') => vec![app.desktop_file.clone().unwrap_or_default().into()],
            // %d %D %n %N %v %m are deprecated and expand to nothing.
            Some(_) | None => continue,
        };
        match &mut script {
            Some(s) => s.values(values),
            None => out.extend(values),
        }
    }
    script.map_or(out, |s| s.text.into())
}

/// Whether `token` holds one of the field codes in `codes`, past any `%%`.
fn has_code(token: &str, codes: &str) -> bool {
    let mut chars = token.chars();
    while let Some(c) = chars.next() {
        if c == '%' && chars.next().is_some_and(|k| codes.contains(k)) {
            return true;
        }
    }
    false
}

/// Expands field codes into the commands to run: `%F`/`%U` take every file in one command,
/// `%f`/`%u` run one command per file, and an Exec line without file codes runs once.
pub(crate) fn expand_exec(app: &AppInfo, files: &[PathBuf]) -> Result<Vec<Launch>, String> {
    let tokens = tokenize_exec(&app.exec)?;
    if tokens.is_empty() {
        return Err(tr!("{app} has an empty Exec line", app = app.name));
    }
    let script = script_arg(&tokens);
    let multi =
        tokens.iter().any(|t| t == "%F" || t == "%U") || script.is_some_and(|(at, _)| has_code(&tokens[at], "FU"));
    let single = tokens.iter().any(|t| has_code(t, "fu"));
    let build = |batch: &[PathBuf]| -> Launch {
        let mut launch = Launch::default();
        for (at, t) in tokens.iter().enumerate() {
            if let Some((_, fish)) = script.filter(|(i, _)| *i == at) {
                let s = expand_inline(t, app, batch, Some(Script::new(&mut launch.env, fish)));
                launch.argv.push(s);
                continue;
            }
            match t.as_str() {
                "%F" => launch.argv.extend(batch.iter().map(|f| f.into())),
                "%U" => launch.argv.extend(batch.iter().map(|f| file_uri(f).into())),
                "%i" => {
                    if let Some(icon) = &app.icon {
                        launch.argv.push("--icon".into());
                        launch.argv.push(icon.into());
                    }
                }
                _ => {
                    let s = expand_inline(t, app, batch, None);
                    if !s.is_empty() || t.is_empty() {
                        launch.argv.push(s);
                    }
                }
            }
        }
        launch
    };
    Ok(if multi {
        vec![build(files)]
    } else if single && !files.is_empty() {
        files.iter().map(|f| build(std::slice::from_ref(f))).collect()
    } else {
        vec![build(&[])]
    })
}

const TERMINALS: [&str; 8] = ["foot", "ghostty", "kitty", "alacritty", "wezterm", "gnome-terminal", "konsole", "xterm"];

/// The user's terminal: `$TERMINAL` (with any arguments it carries), else `xdg-terminal-exec`,
/// the default-terminal launcher where the session has one, else the first one installed.
fn terminal(env: &Env) -> Result<(String, Vec<String>), String> {
    if let Some(t) = env.terminal.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        let mut parts = t.split_whitespace().map(str::to_owned);
        let program = parts.next().unwrap_or_default();
        return Ok((program, parts.collect()));
    }
    std::iter::once(&"xdg-terminal-exec")
        .chain(TERMINALS.iter())
        .find(|t| env.has_tool(t))
        .map(|t| ((*t).to_owned(), Vec::new()))
        .ok_or_else(|| tr!("No terminal emulator found").to_owned())
}

fn base_name(program: &str) -> String {
    Path::new(program).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Wraps `argv` so it runs inside a terminal emulator.
pub(crate) fn in_terminal(env: &Env, argv: Vec<OsString>) -> Result<Vec<OsString>, String> {
    let (term, mut lead) =
        terminal(env).map_err(|_| tr!("No terminal emulator found to run this app in").to_owned())?;
    if lead.is_empty() {
        lead = match base_name(&term).as_str() {
            "foot" | "kitty" | "xdg-terminal-exec" => vec![],
            "wezterm" => vec!["start".into(), "--".into()],
            "gnome-terminal" => vec!["--".into()],
            _ => vec!["-e".into()],
        };
    }
    let mut out = vec![OsString::from(term)];
    out.extend(lead.into_iter().map(OsString::from));
    out.extend(argv);
    Ok(out)
}

/// A terminal opening on `dir`. The launch also starts in `dir`; the flag is for terminals that
/// go to the home folder when started from a desktop app rather than a shell.
pub(crate) fn terminal_in(env: &Env, dir: &Path) -> Result<Launch, String> {
    let (term, lead) = terminal(env)?;
    let d = dir.as_os_str().to_owned();
    let flag: Vec<OsString> = match base_name(&term).as_str() {
        "foot" | "ghostty" | "gnome-terminal" => {
            let mut flag = OsString::from("--working-directory=");
            flag.push(d);
            vec![flag]
        }
        "alacritty" => vec!["--working-directory".into(), d],
        "kitty" => vec!["--directory".into(), d],
        "wezterm" => vec!["start".into(), "--cwd".into(), d],
        "konsole" => vec!["--workdir".into(), d],
        _ => Vec::new(),
    };
    let mut argv = vec![OsString::from(term)];
    argv.extend(lead.into_iter().map(OsString::from));
    argv.extend(flag);
    Ok(Launch { argv, cwd: Some(dir.to_path_buf()), ..Launch::default() })
}

/// `[Default Applications]` with `mime=id;`, everything else in the file left as it was.
pub(crate) fn set_default_text(text: &str, mime: &str, id: &str) -> String {
    let new_line = format!("{mime}={id};");
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let header = lines.iter().position(|l| l.trim() == "[Default Applications]");
    match header {
        None => {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[Default Applications]".into());
            lines.push(new_line);
        }
        Some(h) => {
            let end = lines[h + 1..].iter().position(|l| l.trim().starts_with('[')).map_or(lines.len(), |i| h + 1 + i);
            let existing = (h + 1..end).find(|&i| lines[i].split_once('=').is_some_and(|(k, _)| k.trim() == mime));
            match existing {
                Some(i) => lines[i] = new_line,
                None => {
                    let last = (h + 1..end).rev().find(|&i| !lines[i].trim().is_empty()).unwrap_or(h);
                    lines.insert(last + 1, new_line);
                }
            }
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod shell_tests {
    use super::*;
    use std::process::Command;

    fn app(exec: &str) -> AppInfo {
        AppInfo {
            id: "x.desktop".into(),
            name: "X".into(),
            icon: None,
            exec: exec.into(),
            terminal: false,
            desktop_file: None,
        }
    }

    const NAMES: [&str; 3] = ["/tmp/a'$(touch X).txt", "/tmp/b\"; touch X; \".txt", "/tmp/c\\'x"];

    #[test]
    fn script_text_holds_only_the_reference() {
        let execs = [
            r#"sh -c "cat %f" --name=%f"#,
            r#"sh -ec "cat %f" --name=%f"#,
            r#"env FOO=1 bash -c "cat %f" --name=%f"#,
            r#"/usr/bin/fish -c "cat %f" --name=%f"#,
            r#"env -i -u HOME sh -xc "cat %f" --name=%f"#,
        ];
        for exec in execs {
            for name in NAMES {
                let launches = expand_exec(&app(exec), &[PathBuf::from(name)]).unwrap();
                let l = &launches[0];
                let at = l.argv.iter().position(|a| a.to_string_lossy().starts_with("cat ")).unwrap();
                assert_eq!(l.argv[at], r#"cat "$TROVE_ARG_1""#, "{exec}");
                assert_eq!(l.env, [("TROVE_ARG_1".to_owned(), name.into())], "{exec}");
                assert_eq!(l.argv.last().unwrap(), OsStr::new(&format!("--name={name}")), "plain args stay raw");
            }
        }
    }

    #[test]
    fn references_follow_the_quote_the_code_sat_in() {
        let name = [PathBuf::from("/q")];
        let script = |exec: &str| expand_exec(&app(exec), &name).unwrap().remove(0).argv.pop().unwrap();
        assert_eq!(script(r#"sh -c "cat '%f'""#), r#"cat ''"$TROVE_ARG_1"''"#);
        assert_eq!(script(r#"sh -c "cat \"%f\"x""#), r#"cat """$TROVE_ARG_1"""x"#);
        // A backslash escapes the quote inside fish's single quotes and not inside sh's.
        assert_eq!(script(r#"fish -c "echo '\\' %f""#), r#"echo '\' '"$TROVE_ARG_1"'"#);
        assert_eq!(script(r#"sh -c "echo '\\' %f""#), r#"echo '\' "$TROVE_ARG_1""#);
    }

    #[test]
    fn a_backslash_before_a_code_leaves_the_reference_whole() {
        let name = [PathBuf::from("/q")];
        let script = |exec: &str| expand_exec(&app(exec), &name).unwrap().remove(0).argv.pop().unwrap();
        assert_eq!(script(r#"sh -c "echo \\%f '%f'""#), r#"echo "$TROVE_ARG_1" ''"$TROVE_ARG_2"''"#);
        assert_eq!(script(r#"sh -c "echo \"\\%f\" %f""#), r#"echo "\\""$TROVE_ARG_1""" "$TROVE_ARG_2""#);
    }

    #[test]
    fn not_a_script_means_raw_argv() {
        for exec in ["sh script.sh %f", "env FOO=%f cat", "sh -- -c %f", "bash -o pipefail %f", "python3 -c %f"] {
            let l = expand_exec(&app(exec), &[PathBuf::from("/tmp/a'b")]).unwrap().remove(0);
            assert!(l.env.is_empty(), "{exec}");
            assert!(l.argv.iter().any(|a| a.to_string_lossy().contains("a'b")), "{exec}");
        }
        let l = expand_exec(&app(r#"bash -o pipefail -c "cat %f""#), &[PathBuf::from("/x")]).unwrap().remove(0);
        assert_eq!(l.argv.last().unwrap(), r#"cat "$TROVE_ARG_1""#);
    }

    #[test]
    fn a_bare_code_in_the_script_position_is_still_a_reference() {
        let l = expand_exec(&app("sh -c %F"), &[PathBuf::from("/a b"), PathBuf::from("/c")]).unwrap().remove(0);
        assert_eq!(l.argv, ["sh", "-c", r#""$TROVE_ARG_1" "$TROVE_ARG_2""#]);
        assert_eq!(l.env.len(), 2);
    }

    #[test]
    fn a_script_takes_every_file_of_a_plural_code_inside_it() {
        let files = [PathBuf::from("/a b"), PathBuf::from("/c")];
        for (code, first) in [("%F", "/a b"), ("%U", "file:///a%20b")] {
            let launches = expand_exec(&app(&format!(r#"sh -c "cat {code}""#)), &files).unwrap();
            assert_eq!(launches.len(), 1, "{code}");
            assert_eq!(launches[0].argv, ["sh", "-c", r#"cat "$TROVE_ARG_1" "$TROVE_ARG_2""#], "{code}");
            assert_eq!(launches[0].env[0].1, first);
            assert_eq!(launches[0].env.len(), 2, "{code}");
        }
        let l = expand_exec(&app(r#"sh -c "date +%%F""#), &files).unwrap().remove(0);
        assert_eq!(l.argv, ["sh", "-c", "date +%F"]);
        assert!(l.env.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_text_reaches_the_command_byte_for_byte() {
        use std::os::unix::ffi::OsStrExt;
        let name = OsStr::from_bytes(b"/tmp/a\xff");
        let launch = |exec: &str| expand_exec(&app(exec), &[PathBuf::from(name)]).unwrap().remove(0);
        for exec in ["cat %f", "cat %F"] {
            assert_eq!(launch(exec).argv, [OsStr::new("cat"), name], "{exec}");
        }
        assert_eq!(launch("cat --in=%f").argv[1], OsStr::from_bytes(b"--in=/tmp/a\xff"));
        assert_eq!(launch("cat %u").argv, ["cat", "file:///tmp/a%FF"]);
        assert_eq!(launch(r#"sh -c "cat %f""#).env[0].1, name);
    }

    #[test]
    fn real_shell_writes_the_literal_name_and_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        for shell in ["sh", "bash", "dash"] {
            if Command::new(shell).args(["-c", "exit 0"]).status().is_err() {
                continue;
            }
            for (n, name) in ["a'$(touch X).txt", "b\"; touch X; \".txt", "c\\'x", "d e*"].into_iter().enumerate() {
                let out = dir.path().join(format!("out-{shell}-{n}"));
                let exec = format!(
                    r#"env FOO=1 {shell} -ec "printf %%s \"%f\" > {o}; printf %%s '%f' >> {o}" _"#,
                    o = out.display()
                );
                let launch = expand_exec(&app(&exec), &[PathBuf::from(name)]).unwrap().remove(0);
                let status = Command::new(&launch.argv[0])
                    .args(&launch.argv[1..])
                    .envs(launch.env.iter().cloned())
                    .current_dir(dir.path())
                    .status()
                    .unwrap();
                assert!(status.success(), "{shell} {name}");
                assert_eq!(fs::read_to_string(&out).unwrap(), format!("{name}{name}"), "{shell} {name}");
                assert!(!dir.path().join("X").exists(), "{shell} {name}");
            }
        }
    }
}
