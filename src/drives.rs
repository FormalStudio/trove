//! Drives and servers: the unmounted disks and the tailnet's machines the sidebar lists, mounting
//! on a click, and the sheets for passphrases, servers and erasing. Nothing runs until the first
//! frame has drawn, and a feature whose service or program is missing does not show.

mod connect;
mod erase;
mod unlock;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use trove_i18n::tr;

use nd::core::WindowId;
use nd::platform::Target as Os;
use nd::prelude::*;
use trove_drives::tailscale::{self, Machine};
use trove_drives::{Disks, Shown, Snapshot, may_erase};

use crate::actions::GoTo;
use crate::ops;
use crate::pump::{live, pump};

pub use connect::{ConnectSheet, open as open_connect, open_demo as open_connect_demo};
pub use erase::{EraseSheet, Kind as EraseKind, Stage as EraseStage, open as open_erase, open_demo as open_erase_demo};
pub use unlock::{UnlockSheet, open as open_unlock, open_demo as open_unlock_demo};

actions!(trove, [ConnectToServer]);

/// A drive's row: mounts it, asking for the passphrase of an encrypted one.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct OpenDrive(pub String);

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct FormatDrive(pub String);

/// Picks an image, then offers to write it over this disk.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = trove, no_json)]
pub struct WriteImage(pub String);

/// What this machine can do. The app looks for itself on Linux; tests bring stand-ins.
#[derive(Clone, Default)]
pub struct Services {
    pub disks: Option<Arc<dyn Disks>>,
    pub gio: Option<PathBuf>,
    pub tailscale: Option<PathBuf>,
}

#[derive(Default)]
pub struct Drives {
    services: Services,
    snapshot: Snapshot,
    machines: Vec<Machine>,
    /// Why the last mount of a block failed.
    errors: HashMap<String, String>,
    mounting: HashSet<String>,
}

struct Shared(Entity<Drives>);

/// The one [`Drives`] of the app; empty until [`provide`].
pub fn shared(cx: &mut App) -> Entity<Drives> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let drives = cx.new(|_| Drives::default());
    cx.set_global(Shared(drives.clone()));
    drives
}

pub fn provide(cx: &mut App, services: Services) {
    shared(cx).update(cx, |d, cx| d.start(services, cx));
}

pub fn services(cx: &App) -> Services {
    cx.try_global::<Shared>().map(|s| s.0.read(cx).services.clone()).unwrap_or_default()
}

/// How long after the first frame the machine is asked what it has.
const START_AFTER: Duration = Duration::from_millis(150);

/// Called on every frame of the window; looks for the services once, after the first.
fn after_first_frame() {
    static ARMED: AtomicBool = AtomicBool::new(false);
    if !live() || nd::platform::target() != Os::Linux || crate::env::get().demo || ARMED.swap(true, Ordering::Relaxed) {
        return;
    }
    let (tx, rx) = flume::bounded(1);
    let wait = ops::after(START_AFTER);
    let _ = std::thread::Builder::new().name("trove-drives".into()).spawn(move || {
        let _ = wait.recv();
        let _ = tx.send(detect());
    });
    nd::system::spawn(async move { rx.recv_async().await }, |services, cx| {
        if let Ok(services) = services {
            provide(cx, services);
        }
    });
}

#[cfg(unix)]
fn detect() -> Services {
    Services {
        disks: trove_drives::udisks::Udisks::system().ok().map(|u| Arc::new(u) as Arc<dyn Disks>),
        gio: trove_drives::find_program("gio"),
        tailscale: trove_drives::find_program("tailscale"),
    }
}

#[cfg(not(unix))]
fn detect() -> Services {
    Services::default()
}

/// The window's handlers for the commands on drives and servers.
pub fn on_root(root: Scaffold, cx: &mut Context<crate::root::Root>) -> Scaffold {
    after_first_frame();
    root.on_action(cx.listener(|_, _: &ConnectToServer, window, cx| {
        if services(cx).gio.is_some() {
            open_connect(cx, window.id(), None);
        }
    }))
    .on_action(cx.listener(|_, drive: &OpenDrive, window, cx| {
        let id = window.id();
        shared(cx).update(cx, |d, cx| d.open(&drive.0, id, cx));
    }))
    .on_action(cx.listener(|_, drive: &FormatDrive, window, cx| {
        erase::ask(cx, window.id(), &drive.0, None);
    }))
    .on_action(cx.listener(|_, drive: &WriteImage, window, cx| {
        let (window, block) = (window.id(), drive.0.clone());
        let dialog = OpenDialog::file().title(tr!("Write disk image")).prompt(tr!("Choose")).extensions(["iso", "img"]);
        nd::chrome::open_dialog(cx, window, dialog, move |chosen, cx| {
            if let Some([image]) = chosen.as_deref() {
                erase::ask(cx, window, &block, Some(image.clone()));
            }
        });
    }))
}

/// Shows `dir` in the window `window`, once the current update is over.
fn show(cx: &mut App, window: WindowId, dir: PathBuf) {
    cx.defer(move |cx| {
        cx.dispatch_action(window, &GoTo(dir));
    });
}

/// Gives a sheet's field the keys once it is mounted.
fn focus(window: WindowId, field: &'static str) {
    if live() {
        nd::system::spawn(async {}, move |_, cx| {
            cx.focus_id(window, field);
        });
    }
}

impl Drives {
    fn start(&mut self, services: Services, cx: &mut Context<Self>) {
        self.services = services;
        if let Some(disks) = self.services.disks.clone() {
            if live() {
                let (tx, rx) = flume::unbounded();
                let _ = std::thread::Builder::new().name("trove-disks".into()).spawn(move || {
                    let changes = disks.changes();
                    loop {
                        if let Ok(snapshot) = disks.snapshot()
                            && tx.send(snapshot).is_err()
                        {
                            break;
                        }
                        if changes.recv().is_err() {
                            break;
                        }
                        // A plugged drive arrives as a burst of signals: read once it settles.
                        let _ = ops::after(Duration::from_millis(100)).recv();
                        changes.try_iter().for_each(drop);
                    }
                });
                pump(rx, cx.weak_entity(), |this: &mut Self, snapshots, cx| {
                    if let Some(snapshot) = snapshots.into_iter().last() {
                        this.set_snapshot(snapshot, cx);
                    }
                    true
                });
            } else {
                self.reload(cx);
            }
        }
        self.refresh_machines(cx);
        cx.notify();
    }

    /// Reads the disks again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(disks) = self.services.disks.clone() else { return };
        ops::background(
            cx.weak_entity(),
            move || disks.snapshot(),
            |this: &mut Self, snapshot, cx| {
                if let Ok(snapshot) = snapshot {
                    this.set_snapshot(snapshot, cx);
                }
            },
        );
    }

    fn set_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        if self.snapshot != snapshot {
            self.errors.retain(|block, _| snapshot.block(block).is_some());
            self.snapshot = snapshot;
            cx.notify();
        }
    }

    pub fn refresh_machines(&mut self, cx: &mut Context<Self>) {
        // A machine is opened over SFTP, so there is nothing to list without `gio`.
        let (Some(program), true) = (self.services.tailscale.clone(), self.services.gio.is_some()) else { return };
        ops::background(
            cx.weak_entity(),
            move || tailscale::machines(&program),
            |this: &mut Self, machines, cx| {
                if this.machines != machines {
                    this.machines = machines;
                    cx.notify();
                }
            },
        );
    }

    pub fn machines(&self) -> &[Machine] {
        &self.machines
    }

    pub fn unmounted(&self) -> Vec<Shown> {
        self.snapshot.unmounted()
    }

    pub fn error(&self, block: &str) -> Option<&str> {
        self.errors.get(block).map(String::as_str)
    }

    pub fn is_mounting(&self, block: &str) -> bool {
        self.mounting.contains(block)
    }

    /// What Format and Write disk image act on for the row of `block`: the block itself and the
    /// whole disk, each only where it may be erased.
    pub fn erasable(&self, block: &str) -> (Option<String>, Option<String>) {
        let format = may_erase(&self.snapshot, block).ok().map(|t| t.block);
        let disk = self.snapshot.block(block).and_then(|b| b.drive.as_deref()).and_then(|drive| {
            let whole = self.snapshot.on_drive(drive).into_iter().find(|b| b.drive.is_some() && !b.partition)?;
            may_erase(&self.snapshot, &whole.id).ok().map(|t| t.block)
        });
        (format, disk)
    }

    /// The block mounted at `mount`.
    pub fn block_at(&self, mount: &std::path::Path) -> Option<&str> {
        self.snapshot.mounted_at(mount).map(|b| b.id.as_str())
    }

    /// A click on a drive's row.
    pub fn open(&mut self, block: &str, window: WindowId, cx: &mut Context<Self>) {
        let Some(shown) = self.snapshot.unmounted().into_iter().find(|s| s.block == block) else { return };
        if shown.blank {
            // It reads this entity, which is being updated here.
            let block = block.to_owned();
            cx.defer(move |cx| erase::ask(cx, window, &block, None));
            return;
        }
        if shown.encrypted {
            open_unlock(cx, window, block.to_owned(), shown.name);
            return;
        }
        let Some(disks) = self.services.disks.clone() else { return };
        if !self.mounting.insert(block.to_owned()) {
            return;
        }
        self.errors.remove(block);
        cx.notify();
        let block = block.to_owned();
        let mount = block.clone();
        ops::background(
            cx.weak_entity(),
            move || disks.mount(&mount),
            move |this: &mut Self, result, cx| {
                this.mounting.remove(&block);
                match result {
                    Ok(dir) => show(cx, window, dir),
                    Err(why) => {
                        this.errors.insert(block, why);
                    }
                }
                this.reload(cx);
                cx.notify();
            },
        );
    }
}
