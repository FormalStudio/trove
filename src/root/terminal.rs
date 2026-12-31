use std::ffi::OsString;
use std::io::{self, Write};
use std::sync::Arc;
use trove_i18n::tr;

use nd::terminal::{Command, Exited, SessionOptions, TerminalSession, terminal};
use tempfile::{NamedTempFile, TempDir};

use super::*;

const SHELL: &str = "panel-shell";

pub(super) struct Panel {
    id: u64,
    folder: PathBuf,
    ratio: f32,
    session: Option<TerminalSession>,
    control: Option<Arc<Control>>,
}

/// The folder a shell and Trove pass requests through, removed when it goes.
struct Control {
    dir: TempDir,
    /// Bash cannot redraw its prompt from a signal, so a key it binds asks instead.
    by_key: bool,
}

const FOLLOW_KEY: &[u8] = b"\x1b[7770~";

impl Root {
    pub(super) fn terminal_focused(&self) -> bool {
        self.terminal.as_ref().and_then(|p| p.session.as_ref()).is_some_and(TerminalSession::is_focused)
    }

    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal.is_some() {
            self.close_terminal(window, cx);
            return;
        }
        let dir = self
            .active_tab()
            .read(cx)
            .location()
            .dir()
            .map_or_else(|| crate::env::get().home.clone(), crate::archives::on_disk);
        let id = self.take_id();
        self.terminal = Some(Box::new(Panel { id, folder: dir, ratio: 0.65, session: None, control: None }));
        self.sync_pane_menu(cx);
        cx.notify();
        if !crate::pump::live() {
            let session = TerminalSession::detached(SessionOptions::default());
            session.feed(b"$ ");
            if let Some(panel) = &mut self.terminal {
                panel.session = Some(session);
            }
            window.focus(SHELL);
            return;
        }
        let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        crate::ops::background(
            cx.weak_entity(),
            move || prepare(shell),
            move |this, result, cx| {
                let Some(panel) = this.terminal.as_mut().filter(|p| p.id == id) else { return };
                let started = result.and_then(|(command, control)| {
                    let command = if cfg!(unix) {
                        command.env("TROVE_FOLDER", &panel.folder)
                    } else {
                        command.cwd(&panel.folder)
                    };
                    panel.control = control.map(Arc::new);
                    if let Some(control) = panel.control.as_ref().map(Arc::downgrade) {
                        // Quitting drops no entity, so the folder would stay behind.
                        cx.on_quit(move |_| {
                            if let Some(control) = control.upgrade() {
                                let _ = std::fs::remove_dir_all(control.dir.path());
                            }
                        });
                    }
                    TerminalSession::spawn(&command, SessionOptions::default())
                });
                match started {
                    Ok(session) => {
                        panel.session = Some(session);
                        let window = this.window;
                        nd::system::spawn(async {}, move |_, cx| {
                            cx.focus_id(window, SHELL);
                        });
                    }
                    Err(error) => {
                        this.terminal = None;
                        this.sync_pane_menu(cx);
                        crate::ops::notify(cx, this.window, tr!("Could not open the terminal: {error}", error = error));
                    }
                }
                cx.notify();
            },
        );
    }

    fn close_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(control) = self.terminal.take().and_then(|mut panel| panel.control.take()) {
            crate::ops::background(cx.weak_entity(), move || drop(control), |_, _, _| {});
        }
        self.sync_pane_menu(cx);
        self.focus_files(window, cx);
        cx.notify();
    }

    pub(super) fn follow_terminal(&mut self, location: &Location, cx: &mut Context<Self>) {
        let (Some(panel), Some(dir)) = (&mut self.terminal, location.dir()) else { return };
        if dir == panel.folder || trove_ops::browse::archive_of(dir).is_some() {
            return;
        }
        panel.folder = dir.to_owned();
        let Some(control) = panel.control.as_ref().map(Arc::downgrade) else { return };
        let Some(pid) = panel.session.as_ref().and_then(TerminalSession::pid) else { return };
        let folder = panel.folder.clone();
        crate::ops::in_order(
            cx.weak_entity(),
            move || {
                let Some(control) = control.upgrade() else { return Ok(false) };
                Ok::<_, io::Error>(request_directory(&control, pid, &folder)? && control.by_key)
            },
            |this, result, cx| match result {
                Ok(true) => {
                    if let Some(session) = this.terminal.as_ref().and_then(|p| p.session.as_ref()) {
                        session.write(FOLLOW_KEY);
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    crate::ops::notify(cx, this.window, tr!("Could not follow the folder: {error}", error = error))
                }
            },
        );
    }

    pub(super) fn with_terminal(&self, files: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let Some(panel) = &self.terminal else { return files };
        let id = panel.id;
        let theme = crate::theme::on_view(cx);
        let header = h_flex()
            .items_center()
            .h(theme.control.regular)
            .px(theme.spacing.sm)
            .child(text(tr!("Terminal")).text_size(theme.type_scale.footnote).text_color(theme.text.secondary))
            .child(div().flex_1())
            .child(icon_button("close-terminal", Icon::X).tooltip(tr!("Close terminal")).dispatch(ToggleTerminal));
        let content = panel.session.as_ref().map(|session| {
            terminal(SHELL, session).size_full().on_focus_changed(cx.listener(|_, _, _, cx| cx.notify())).on_exit(
                cx.listener(move |this, _: &Exited, window, cx| {
                    if this.terminal.as_ref().is_some_and(|p| p.id == id) {
                        this.close_terminal(window, cx);
                    }
                }),
            )
        });
        split("terminal-panel", nd::chrome::panes::Axis::Vertical)
            .size_full()
            .label(tr!("Terminal panel"))
            .ratio(panel.ratio)
            .first_pane(split_pane().min_size(px(140.)).child(files))
            .second_pane(split_pane().min_size(px(96.)).child(header).child(div().flex_1().min_h_0().children(content)))
            .on_resize(cx.listener(|this, e: &SplitResized, _, cx| {
                if let Some(panel) = &mut this.terminal {
                    panel.ratio = e.ratio;
                    cx.notify();
                }
            }))
            .into_any_element()
    }
}

// nd's session owns the pseudo-terminal. Let a local child enter the folder so that a
// stalled mount cannot hold up spawn's exec handshake on the window thread.
fn prepare(shell: OsString) -> io::Result<(Command, Option<Control>)> {
    if !cfg!(unix) {
        return Ok((Command::shell(), None));
    }
    let mut command = Command::new("/bin/sh")
        .cwd("/")
        .args(["-c", r#"cd -- "$TROVE_FOLDER" || exit 1; unset TROVE_FOLDER; exec "$@""#, "trove"])
        .arg(&shell);
    let name = Path::new(&shell).file_name().and_then(|n| n.to_str());
    if !matches!(name, Some("bash" | "fish" | "zsh")) {
        return Ok((command, None));
    }
    let control = tempfile::Builder::new().prefix("trove-shell-").tempdir()?;
    command = command.env("TROVE_CONTROL", control.path());
    // Terminals on macOS start login shells, which is where Homebrew sets PATH. Bash reads the
    // profile in its script, since a login bash ignores --rcfile.
    // nd-allow(cfg-target-os): the convention is the macOS terminal's.
    if cfg!(target_os = "macos") && name != Some("bash") {
        command = command.arg("-l");
    }
    match name {
        Some("fish") => command = command.args(["-i", "-C", include_str!("follow.fish")]),
        Some("bash") => {
            let rc = control.path().join("bashrc");
            std::fs::write(&rc, include_str!("follow.bash"))?;
            command = command.arg("--rcfile").arg(rc).arg("-i");
        }
        Some("zsh") => {
            std::fs::write(control.path().join(".zshrc"), include_str!("follow.zsh"))?;
            let original = std::env::var_os("ZDOTDIR").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
            command = command.env("TROVE_ZDOTDIR", original).env("ZDOTDIR", control.path()).arg("-i");
        }
        _ => {}
    }
    Ok((command, Some(Control { dir: control, by_key: name == Some("bash") })))
}

// The path itself never goes to the terminal input: only the shell's prompt hook reads this
// NUL-terminated file, even if a program starts between the check and the request. Returns
// whether the shell was at its prompt.
fn request_directory(control: &Control, pid: u32, dir: &Path) -> io::Result<bool> {
    let at = control.dir.path();
    if !std::fs::metadata(at.join("idle")).is_ok_and(|m| m.len() > 0) {
        return Ok(false);
    }
    let mut request = NamedTempFile::new_in(at)?;
    request.write_all(dir.as_os_str().as_encoded_bytes())?;
    request.write_all(&[0])?;
    request.persist(at.join("folder"))?;
    #[cfg(unix)]
    if !control.by_key {
        use rustix::process::{Pid, Signal, kill_process};
        let pid = i32::try_from(pid).ok().and_then(Pid::from_raw).ok_or(io::ErrorKind::InvalidInput)?;
        kill_process(pid, Signal::WINCH)?;
    }
    Ok(true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn only_a_prompt_reads_a_folder_request() -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let initial = home.path().join("initial");
        let target = home.path().join("it's $HOME; $(touch injected)\n\\");
        fs::create_dir(&initial)?;
        fs::create_dir(&target)?;
        // The bash macOS ships is too old to follow.
        // nd-allow(cfg-target-os): which shell the OS ships.
        let shell = if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/bash" };
        let (command, control) = prepare(shell.into())?;
        let control = control.ok_or("shell control folder")?;
        let command = command.env("HOME", home.path()).env("TROVE_ZDOTDIR", home.path()).env("TROVE_FOLDER", &initial);
        let session = TerminalSession::spawn(&command, SessionOptions::default())?;
        let pid = session.pid().ok_or("no shell")?;
        let idle = control.dir.path().join("idle");
        let folder = control.dir.path().join("folder");
        let ready = || fs::metadata(&idle).is_ok_and(|m| m.len() > 0);
        let (tx, rx) = flume::unbounded();
        let _wake = session.on_output(move || {
            let _ = tx.send(());
        });
        let until = |check: &dyn Fn() -> bool| {
            for _ in 0..200 {
                session.pump();
                if check() {
                    return;
                }
                let _ = rx.recv_timeout(Duration::from_millis(50));
            }
            panic!("terminal did not settle: {}", session.screen_text());
        };
        let ask = |dir: &Path| -> io::Result<()> {
            assert!(request_directory(&control, pid, dir)?);
            if control.by_key {
                session.write(FOLLOW_KEY);
            }
            Ok(())
        };
        until(&ready);
        session.write(b"pwd > \"$TROVE_CONTROL/start\"; cat > \"$TROVE_CONTROL/program\"\r");
        until(&|| !ready());
        session.write(b"active\r");
        let start = control.dir.path().join("start");
        let program = control.dir.path().join("program");
        until(&|| !ready() && fs::read(&program).is_ok_and(|s| s == b"active\n"));
        assert_eq!(fs::canonicalize(fs::read_to_string(start)?.trim_end())?, initial.canonicalize()?);
        assert!(!request_directory(&control, pid, &target)?);
        assert!(!folder.exists() || fs::metadata(&folder)?.len() == 0);
        session.write(b"\x04");
        until(&ready);
        assert_eq!(fs::read(program)?, b"active\n");
        session.write(b"true ");
        until(&|| session.screen_text().contains("true"));
        ask(&target)?;
        until(&|| fs::metadata(&folder).is_ok_and(|m| m.len() == 0));
        session.write(b"&& pwd > \"$TROVE_CONTROL/typed\"\r");
        let typed = control.dir.path().join("typed");
        until(&|| ready() && fs::read(&typed).is_ok_and(|s| s.ends_with(b"\n")));
        assert_eq!(fs::canonicalize(fs::read_to_string(typed)?.trim_end())?, initial.canonicalize()?);
        ask(&target)?;
        until(&|| fs::metadata(&folder).is_ok_and(|m| m.len() == 0));
        session.write(b"pwd > \"$TROVE_CONTROL/end\"; exit\r");
        until(&|| session.exit_status().is_some());
        let end = fs::read_to_string(control.dir.path().join("end"))?;
        assert_eq!(fs::canonicalize(end.trim_end())?, target.canonicalize()?);
        assert!(!initial.join("injected").exists());
        Ok(())
    }
}
