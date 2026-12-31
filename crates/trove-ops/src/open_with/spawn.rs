//! Starting a desktop entry's Exec line, for the apps of Linux and for custom actions anywhere
//! with a Unix process model.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use trove_i18n::tr;

use super::{AppInfo, Env};
use crate::desktop::{Launch, expand_exec, in_terminal};
use crate::job::io_message;

pub(super) type Launcher<'a> = &'a dyn Fn(&Launch) -> Result<(), String>;

pub(super) fn launch_app(env: &Env, app: &AppInfo, paths: &[PathBuf], launch: Launcher<'_>) -> Result<(), String> {
    for mut cmd in expand_exec(app, paths)? {
        if app.terminal {
            cmd.argv = in_terminal(env, cmd.argv)?;
        }
        launch(&cmd)?;
    }
    Ok(())
}

/// Starts `argv` in a session of its own with no stdio, so closing Trove never takes the app
/// with it.
pub(super) fn spawn_detached(launch: &Launch) -> Result<(), String> {
    let Some((program, args)) = launch.argv.split_first() else {
        return Err(tr!("Empty command").into());
    };
    let mut cmd = Command::new(program);
    cmd.args(args).envs(launch.env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(dir) = &launch.cwd {
        cmd.current_dir(dir);
    }
    // SAFETY: setsid is async-signal-safe and the closure touches nothing else.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| tr!("Cannot start {program}: {error}", program = program.display(), error = io_message(&e)))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
