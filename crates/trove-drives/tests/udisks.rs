//! The client against a stand-in UDisks2 on a private socket pair: no bus and no real disk.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use trove_drives::udisks::Udisks;
use trove_drives::{Disks, Filesystem, Refusal, may_erase};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::{connection, interface};

const ROOT: &str = "/org/freedesktop/UDisks2";
const DRIVE: &str = "/org/freedesktop/UDisks2/drives/Stick";
const DISK: &str = "/org/freedesktop/UDisks2/block_devices/sda";
const PART: &str = "/org/freedesktop/UDisks2/block_devices/sda1";

type Log = Arc<Mutex<Vec<String>>>;
type Options = HashMap<String, OwnedValue>;
type Props = HashMap<String, OwnedValue>;

fn keys(options: &Options) -> String {
    let mut keys: Vec<&str> = options.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys.join(",")
}

fn prop<'a>(value: impl Into<Value<'a>>) -> OwnedValue {
    value.into().try_to_owned().unwrap()
}

fn path(p: &'static str) -> OwnedValue {
    prop(ObjectPath::try_from(p).unwrap())
}

fn bytes(s: &str) -> Vec<u8> {
    s.bytes().chain([0]).collect()
}

fn block(device: &str, label: &str) -> Props {
    Props::from([
        ("PreferredDevice".into(), prop(bytes(device))),
        ("Drive".into(), path(DRIVE)),
        ("CryptoBackingDevice".into(), path("/")),
        ("IdUsage".into(), prop("filesystem")),
        ("IdLabel".into(), prop(label)),
        ("Size".into(), prop(8_000_000_u64)),
    ])
}

/// With whether fstab has an entry for the partition.
struct Manager(bool);

#[interface(name = "org.freedesktop.DBus.ObjectManager")]
impl Manager {
    fn get_managed_objects(&self) -> HashMap<OwnedObjectPath, HashMap<String, Props>> {
        let drive = Props::from([
            ("Vendor".into(), prop("SanDisk")),
            ("Model".into(), prop("Ultra")),
            ("ConnectionBus".into(), prop("usb")),
            ("Removable".into(), prop(true)),
            ("TimeMediaDetected".into(), prop(7_u64)),
        ]);
        let mounted = Props::from([("MountPoints".into(), prop(vec![bytes("/run/media/a/Stick")]))]);
        let mut part = block("/dev/sda1", "Stick");
        if self.0 {
            part.insert("Configuration".into(), prop(vec![("fstab", HashMap::<&str, Value>::new())]));
        }
        let object = |p: &str, list: Vec<(&str, Props)>| {
            let list = list.into_iter().map(|(n, p)| (format!("org.freedesktop.UDisks2.{n}"), p)).collect();
            (OwnedObjectPath::try_from(p).unwrap(), list)
        };
        HashMap::from([
            object(DRIVE, vec![("Drive", drive)]),
            object(DISK, vec![("Block", block("/dev/sda", "")), ("PartitionTable", Props::new())]),
            object(PART, vec![("Block", part), ("Filesystem", mounted), ("Partition", Props::new())]),
        ])
    }

    #[zbus(signal)]
    async fn interfaces_added(emitter: &SignalEmitter<'_>, path: ObjectPath<'_>) -> zbus::Result<()>;
}

struct Filesystems(Log);

#[interface(name = "org.freedesktop.UDisks2.Filesystem")]
impl Filesystems {
    fn mount(&self, _options: Options) -> String {
        self.0.lock().unwrap().push("mount".into());
        "/run/media/a/Stick".into()
    }
    fn unmount(&self, _options: Options) {
        self.0.lock().unwrap().push("unmount".into());
    }
}

struct Encrypted;

#[interface(name = "org.freedesktop.UDisks2.Encrypted")]
impl Encrypted {
    fn unlock(&self, passphrase: String, _options: Options) -> zbus::fdo::Result<OwnedObjectPath> {
        if passphrase != "right" {
            return Err(zbus::fdo::Error::Failed("Failed to activate device: Incorrect passphrase".into()));
        }
        Ok(OwnedObjectPath::try_from(PART).unwrap())
    }
}

struct Blocks(Log, PathBuf);

#[interface(name = "org.freedesktop.UDisks2.Block")]
impl Blocks {
    fn format(&self, kind: String, options: Options) {
        self.0.lock().unwrap().push(format!("format {kind} {}", keys(&options)));
    }
    fn open_device(&self, mode: String, options: Options) -> OwnedFd {
        self.0.lock().unwrap().push(format!("open {mode} {}", keys(&options)));
        let file = std::fs::File::create(&self.1).unwrap();
        std::os::fd::OwnedFd::from(file).into()
    }
}

struct Table(Log);

#[interface(name = "org.freedesktop.UDisks2.PartitionTable")]
impl Table {
    #[allow(clippy::too_many_arguments)]
    fn create_partition_and_format(
        &self,
        _offset: u64,
        _size: u64,
        _kind: String,
        _name: String,
        _options: Options,
        format: String,
        format_options: Options,
    ) -> OwnedObjectPath {
        self.0.lock().unwrap().push(format!("partition {format} {}", keys(&format_options)));
        OwnedObjectPath::try_from(PART).unwrap()
    }
}

struct Fake {
    server: zbus::Connection,
    client: Udisks,
    log: Log,
    device: PathBuf,
    _dir: tempfile::TempDir,
}

fn fake() -> Fake {
    fake_with(Manager(false))
}

fn fake_with(manager: Manager) -> Fake {
    let dir = tempfile::tempdir().unwrap();
    let device = dir.path().join("device");
    let log: Log = Log::default();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let guid = zbus::Guid::generate();
    let server = connection::Builder::async_io_unix_stream(theirs)
        .server(guid)
        .unwrap()
        .p2p()
        .serve_at(ROOT, manager)
        .unwrap()
        .serve_at(PART, Filesystems(log.clone()))
        .unwrap()
        .serve_at(PART, Encrypted)
        .unwrap()
        .serve_at(DISK, Blocks(log.clone(), device.clone()))
        .unwrap()
        .serve_at(DISK, Table(log.clone()))
        .unwrap()
        .build();
    let client = connection::Builder::async_io_unix_stream(ours).p2p().build();
    let (server, client) = async_io::block_on(futures_lite::future::try_zip(server, client)).unwrap();
    Fake { server, client: Udisks::new(client), log, device, _dir: dir }
}

#[test]
fn managed_objects_become_the_snapshot() {
    let fake = fake();
    let snapshot = fake.client.snapshot().unwrap();
    let part = snapshot.block(PART).unwrap();
    assert_eq!((part.device.as_str(), part.label.as_str(), part.partition), ("/dev/sda1", "Stick", true));
    assert_eq!(part.mounts, [PathBuf::from("/run/media/a/Stick")]);
    assert_eq!(part.backing, None);
    let target = may_erase(&snapshot, DISK).unwrap();
    assert_eq!((target.model.as_str(), target.media_detected), ("SanDisk Ultra", 7));
}

#[test]
fn an_fstab_entry_keeps_the_drive_from_being_erased() {
    let snapshot = fake_with(Manager(true)).client.snapshot().unwrap();
    assert_eq!(may_erase(&snapshot, DISK), Err(Refusal::Configured));
}

#[test]
fn mount_unlock_and_the_services_own_error() {
    let fake = fake();
    assert_eq!(fake.client.mount(PART).unwrap(), PathBuf::from("/run/media/a/Stick"));
    assert_eq!(fake.client.unlock(PART, "right").unwrap(), PART);
    let wrong = fake.client.unlock(PART, "hunter2").unwrap_err();
    assert_eq!(wrong, "Failed to activate device: Incorrect passphrase");
}

#[test]
fn formatting_and_the_device_handle() {
    let fake = fake();
    fake.client.create_table(DISK).unwrap();
    fake.client.create_partition(DISK, Filesystem::Ext4, "Stick").unwrap();
    let mut device = fake.client.open_for_write(DISK).unwrap();
    device.file.write_all(b"image").unwrap();
    assert_eq!(std::fs::read(&fake.device).unwrap(), b"image");
    assert_eq!(
        *fake.log.lock().unwrap(),
        [
            "format dos auth.no_user_interaction",
            "partition ext4 auth.no_user_interaction,label,take-ownership,update-partition-type",
            "open w flags",
        ]
    );
}

#[test]
fn a_signal_reports_a_change() {
    let fake = fake();
    let changes = fake.client.changes();
    let emitter = SignalEmitter::new(&fake.server, ROOT).unwrap();
    async_io::block_on(Manager::interfaces_added(&emitter, ObjectPath::try_from(DISK).unwrap())).unwrap();
    changes.recv_timeout(Duration::from_secs(5)).expect("a change");
}
