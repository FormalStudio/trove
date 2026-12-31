//! Taildrop through the `tailscale` command: its status names the machines that take files, and
//! `file cp` sends them. With no `tailscale`, or one that is not up, there is nothing here.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use trove_i18n::tr;

use serde_json::Value;

use super::{Device, Found, Job, Kind, Route, Source, State};

/// `TaildropTargetAvailable` of tailscale's `ipnstate`. Versions before it leave the field out.
const AVAILABLE: u64 = 1;

pub fn discover(program: Option<PathBuf>, found: flume::Sender<Found>) {
    let Some(program) = program else { return };
    let spawned = std::thread::Builder::new().name("trove-taildrop".into()).spawn(move || {
        let Ok(out) = Command::new(&program).args(["status", "--json"]).stdin(Stdio::null()).output() else { return };
        let Ok(status) = serde_json::from_slice::<Value>(&out.stdout) else { return };
        let devices = targets(&program, &status);
        if !devices.is_empty() {
            let _ = found.send(Found::Devices(Source::Taildrop, devices));
        }
    });
    drop(spawned);
}

fn targets(program: &Path, status: &Value) -> Vec<Device> {
    if status["BackendState"] != "Running" {
        return Vec::new();
    }
    let me = &status["Self"]["UserID"];
    let Some(peers) = status["Peer"].as_object() else { return Vec::new() };
    let mut devices: Vec<Device> = peers
        .values()
        .filter(|peer| match peer["TaildropTarget"].as_u64() {
            Some(target) => target == AVAILABLE,
            // Without the field: what Taildrop allows, an online machine of one's own.
            None => peer["Online"] == true && peer["UserID"] == *me && peer["Tags"].is_null(),
        })
        .filter_map(|peer| {
            // The machine's name in the tailnet: a phone's host name is often "localhost".
            let address = peer["DNSName"].as_str()?.trim_end_matches('.');
            let name = address.split('.').next().filter(|n| !n.is_empty())?;
            let kind = match peer["OS"].as_str() {
                Some("iOS" | "android") => Kind::Phone,
                Some("linux" | "windows" | "macOS") => Kind::Computer,
                _ => Kind::Unknown,
            };
            Some(Device {
                name: name.to_owned(),
                kind,
                via: "Taildrop".to_owned(),
                problem: None,
                route: Route::Taildrop(program.to_path_buf(), address.to_owned()),
            })
        })
        .collect();
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    devices
}

pub fn send(program: PathBuf, target: String, job: Job) {
    let spawned = std::thread::Builder::new().name("trove-taildrop-send".into()).spawn(move || {
        let child = Command::new(program)
            .args(["file", "cp", "--"])
            .args(&job.paths)
            .arg(format!("{target}:"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        match child {
            Ok(child) => {
                // It reports no progress.
                job.report(State::Sending { done: 0, total: 0 });
                job.report(wait(child, &job));
            }
            Err(why) => job.report(State::Failed(tr!("Could not run tailscale: {why}", why = why))),
        }
    });
    drop(spawned);
}

fn wait(mut child: Child, job: &Job) -> State {
    let cancel = job.cancel_signal();
    // Read while it runs: one that says much would otherwise block on a full pipe.
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut said = String::new();
            let _ = pipe.read_to_string(&mut said);
            said
        })
    });
    loop {
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) if status.success() => return State::Done,
            Ok(Some(status)) => {
                let said = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
                let why = said.lines().rev().find(|l| !l.trim().is_empty());
                return State::Failed(
                    why.map_or_else(|| tr!("tailscale failed: {status}", status = status), str::to_owned),
                );
            }
            Err(why) => return State::Failed(tr!("Could not follow tailscale: {why}", why = why)),
        }
        if !matches!(cancel.recv_timeout(Duration::from_millis(100)), Err(flume::RecvTimeoutError::Timeout)) {
            let _ = child.kill();
            let _ = child.wait();
            return State::Cancelled;
        }
    }
}
