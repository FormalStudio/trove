//! The machines of the tailnet this one is on, as `tailscale status --json` lists them.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub name: String,
    /// What to connect to: the MagicDNS name, else the first address.
    pub host: String,
}

/// The other machines that are online and can serve files. None unless Tailscale is running.
pub fn parse(status: &str) -> Vec<Machine> {
    let Ok(status) = serde_json::from_str::<serde_json::Value>(status) else { return Vec::new() };
    if status["BackendState"] != "Running" {
        return Vec::new();
    }
    let Some(peers) = status["Peer"].as_object() else { return Vec::new() };
    let mut machines: Vec<Machine> = peers
        .values()
        .filter(|p| p["Online"] == true)
        .filter(|p| !matches!(p["OS"].as_str(), Some("iOS" | "android" | "tvOS")))
        .filter(|p| !p["Tags"].as_array().is_some_and(|t| t.iter().any(|t| t == "tag:mullvad-exit-node")))
        .filter_map(|p| {
            let dns = p["DNSName"].as_str().unwrap_or_default().trim_end_matches('.');
            let host = if dns.is_empty() { p["TailscaleIPs"][0].as_str()? } else { dns };
            let name = dns.split('.').next().filter(|n| !n.is_empty()).or(p["HostName"].as_str())?;
            Some(Machine { name: name.to_owned(), host: host.to_owned() })
        })
        .collect();
    machines.sort_by(|a, b| a.name.cmp(&b.name));
    machines
}

/// How long `tailscale status` gets before it is stopped.
const LIMIT: Duration = Duration::from_secs(5);

/// Asks the `tailscale` at `program`. Blocks.
pub fn machines(program: &Path) -> Vec<Machine> {
    let spawned = Command::new(program)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else { return Vec::new() };
    let Some(mut output) = child.stdout.take() else { return Vec::new() };
    let (tx, rx) = flume::bounded(1);
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = output.read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let text = rx.recv_timeout(LIMIT);
    if text.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    text.map(|t| parse(&t)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_computers_of_a_running_tailnet() {
        let status = r#"{"BackendState":"Running","Peer":{
            "a":{"Online":true,"OS":"linux","DNSName":"box.tail1.ts.net.","HostName":"Box"},
            "b":{"Online":false,"OS":"linux","DNSName":"off.tail1.ts.net."},
            "c":{"Online":true,"OS":"iOS","DNSName":"phone.tail1.ts.net."},
            "d":{"Online":true,"OS":"linux","DNSName":"exit.ts.net.","Tags":["tag:mullvad-exit-node"]},
            "e":{"Online":true,"OS":"macOS","DNSName":"","HostName":"Mac","TailscaleIPs":["100.1.2.3"]}}}"#;
        let found: Vec<(String, String)> = parse(status).into_iter().map(|m| (m.name, m.host)).collect();
        let want = [("Mac", "100.1.2.3"), ("box", "box.tail1.ts.net")];
        assert_eq!(found, want.map(|(n, h)| (n.to_owned(), h.to_owned())));
        assert!(parse(&status.replace("Running", "Stopped")).is_empty());
        assert!(parse("not json").is_empty());
    }
}
