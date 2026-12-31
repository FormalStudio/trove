//! UDisks2 over D-Bus. polkit asks for whatever a call needs; nothing here runs as root.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use trove_i18n::tr;

use zbus::Connection;
use zbus::export::serde::Serialize;
use zbus::zvariant::{self, DynamicType, ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::model::{Block, Drive, Filesystem, Job, Snapshot};
use crate::{Disks, Opened};

const NAME: &str = "org.freedesktop.UDisks2";
const ROOT: &str = "/org/freedesktop/UDisks2";
const MANAGER: &str = "/org/freedesktop/UDisks2/Manager";

type Props = HashMap<String, OwnedValue>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Props>>;
type Options<'a> = HashMap<&'a str, Value<'a>>;

pub struct Udisks {
    conn: Connection,
}

impl Udisks {
    /// The system bus, when UDisks2 is on it or can be started there.
    pub fn system() -> Result<Self, String> {
        let conn = async_io::block_on(Connection::system()).map_err(|e| e.to_string())?;
        let udisks = Self { conn };
        udisks.snapshot()?;
        Ok(udisks)
    }

    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    fn call<B, R>(&self, path: &str, interface: &str, method: &str, body: &B) -> Result<R, String>
    where
        B: Serialize + DynamicType,
        R: for<'d> zvariant::DynamicDeserialize<'d>,
    {
        async_io::block_on(async {
            let reply = self.conn.call_method(Some(NAME), path, Some(interface), method, body).await.map_err(reason)?;
            reply.body().deserialize::<R>().map_err(|e| e.to_string())
        })
    }

    fn block_call<B: Serialize + DynamicType>(
        &self,
        block: &str,
        part: &str,
        method: &str,
        body: &B,
    ) -> Result<(), String> {
        self.call::<B, ()>(block, &format!("{NAME}.{part}"), method, body)
    }
}

/// The service's own words, without the D-Bus error name in front.
fn reason(error: zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, detail, _) => {
            if name.as_str().ends_with("NotAuthorizedDismissed") {
                return tr!("Authentication was cancelled").to_owned();
            }
            detail.unwrap_or_else(|| name.to_string())
        }
        other => other.to_string(),
    }
}

fn get<'a, T>(props: &'a Props, name: &str) -> Option<T>
where
    T: TryFrom<&'a Value<'a>>,
{
    props.get(name).and_then(|v| T::try_from(&**v).ok())
}

fn text(props: &Props, name: &str) -> String {
    get::<&str>(props, name).unwrap_or_default().to_owned()
}

fn flag(props: &Props, name: &str) -> bool {
    get::<bool>(props, name).unwrap_or_default()
}

fn number(props: &Props, name: &str) -> u64 {
    get::<u64>(props, name).unwrap_or_default()
}

/// An object path, where `/` means none.
fn link(props: &Props, name: &str) -> Option<String> {
    let path = get::<&ObjectPath<'_>>(props, name)?.as_str();
    (path != "/").then(|| path.to_owned())
}

/// A NUL-terminated byte path.
fn path_of(value: &Value<'_>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let Value::Array(array) = value else { return None };
    let mut bytes: Vec<u8> = array.iter().filter_map(|b| u8::try_from(b).ok()).collect();
    if bytes.last() == Some(&0) {
        bytes.pop();
    }
    (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

/// Whether the array `name` has anything in it.
fn listed(props: &Props, name: &str) -> bool {
    props.get(name).is_some_and(|v| matches!(&**v, Value::Array(a) if !a.is_empty()))
}

/// The kernel's number for the medium in the block device `number`, from Linux 5.15 on. A
/// partition has its disk's.
#[cfg(target_os = "linux")]
fn sequence_of(number: u64) -> Option<u64> {
    if number == 0 {
        return None;
    }
    let at = format!("/sys/dev/block/{}:{}", libc::major(number), libc::minor(number));
    let read = |path: String| std::fs::read_to_string(path).ok()?.trim().parse().ok();
    read(format!("{at}/diskseq")).or_else(|| read(format!("{at}/../diskseq")))
}

#[cfg(not(target_os = "linux"))]
fn sequence_of(_: u64) -> Option<u64> {
    None
}

/// [`sequence_of`] the device `file` has open, whatever its path leads to by now.
#[cfg(target_os = "linux")]
fn open_sequence(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    /// `_IOR(0x12, 128, __u64)` in linux/fs.h.
    const BLKGETDISKSEQ: u32 = 0x8008_1280;
    let mut sequence = 0_u64;
    // SAFETY: the request writes one u64 to the pointer it is given, which outlives the call.
    let done = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETDISKSEQ as _, &raw mut sequence) };
    (done == 0).then_some(sequence)
}

#[cfg(not(target_os = "linux"))]
fn open_sequence(_: &File) -> Option<u64> {
    None
}

fn snapshot_of(objects: Objects) -> Snapshot {
    let mut snapshot = Snapshot::default();
    for (path, mut interfaces) in objects {
        let id = path.as_str().to_owned();
        if let Some(d) = interfaces.remove("org.freedesktop.UDisks2.Drive") {
            snapshot.drives.push(Drive {
                id: id.clone(),
                vendor: text(&d, "Vendor"),
                model: text(&d, "Model"),
                serial: text(&d, "Serial"),
                size: number(&d, "Size"),
                removable: flag(&d, "Removable"),
                bus: text(&d, "ConnectionBus"),
                optical: flag(&d, "Optical"),
                media_detected: number(&d, "TimeMediaDetected"),
            });
        }
        if let Some(j) = interfaces.remove("org.freedesktop.UDisks2.Job") {
            let objects = j.get("Objects").and_then(|v| match &**v {
                Value::Array(a) => Some(
                    a.iter()
                        .filter_map(|o| match o {
                            Value::ObjectPath(p) => Some(p.as_str().to_owned()),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            });
            snapshot.jobs.push(Job {
                id: id.clone(),
                operation: text(&j, "Operation"),
                progress: get::<f64>(&j, "Progress").filter(|_| flag(&j, "ProgressValid")),
                cancelable: flag(&j, "Cancelable"),
                objects: objects.unwrap_or_default(),
            });
        }
        let Some(b) = interfaces.remove("org.freedesktop.UDisks2.Block") else { continue };
        let mounts = interfaces
            .get("org.freedesktop.UDisks2.Filesystem")
            .and_then(|f| f.get("MountPoints"))
            .and_then(|v| match &**v {
                Value::Array(a) => Some(a.iter().filter_map(path_of).collect()),
                _ => None,
            })
            .unwrap_or_default();
        let partition = interfaces.get("org.freedesktop.UDisks2.Partition");
        let encrypted = interfaces.get("org.freedesktop.UDisks2.Encrypted");
        let device_number = number(&b, "DeviceNumber");
        snapshot.blocks.push(Block {
            id,
            device: b
                .get("PreferredDevice")
                .and_then(|v| path_of(v))
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            number: device_number,
            sequence: sequence_of(device_number),
            drive: link(&b, "Drive"),
            backing: link(&b, "CryptoBackingDevice"),
            usage: text(&b, "IdUsage"),
            fs_type: text(&b, "IdType"),
            label: text(&b, "IdLabel"),
            uuid: text(&b, "IdUUID"),
            size: number(&b, "Size"),
            read_only: flag(&b, "ReadOnly"),
            hidden: flag(&b, "HintIgnore"),
            system: flag(&b, "HintSystem"),
            mounts,
            swapping: interfaces.get("org.freedesktop.UDisks2.Swapspace").is_some_and(|s| flag(s, "Active")),
            partition: partition.is_some(),
            partition_type: partition.map(|p| text(p, "Type")).unwrap_or_default(),
            table: interfaces.contains_key("org.freedesktop.UDisks2.PartitionTable"),
            configured: listed(&b, "Configuration") || encrypted.is_some_and(|e| listed(e, "ChildConfiguration")),
        });
    }
    snapshot.drives.sort_by(|a, b| a.id.cmp(&b.id));
    snapshot.blocks.sort_by(|a, b| a.id.cmp(&b.id));
    snapshot
}

/// The options of a call that erases. A password prompt would hold the call up long enough to
/// change the card after the last look at it. Removable drives need none in an active session.
fn erasing() -> Options<'static> {
    Options::from([("auth.no_user_interaction", Value::from(true))])
}

fn format_options(fs: Filesystem, label: &str) -> Options<'_> {
    let mut options = erasing();
    options.insert("update-partition-type", Value::from(true));
    if !label.is_empty() {
        options.insert("label", Value::from(label));
    }
    // ext4 makes its root owned by root, which leaves the person who formatted it unable to write.
    if fs == Filesystem::Ext4 {
        options.insert("take-ownership", Value::from(true));
    }
    options
}

impl Disks for Udisks {
    fn snapshot(&self) -> Result<Snapshot, String> {
        let objects: Objects = self.call(ROOT, "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", &())?;
        Ok(snapshot_of(objects))
    }

    fn changes(&self) -> flume::Receiver<()> {
        let (tx, rx) = flume::unbounded();
        let conn = self.conn.clone();
        let (ready, listening) = flume::bounded::<()>(1);
        let _ = std::thread::Builder::new().name("trove-udisks".into()).spawn(move || {
            async_io::block_on(async {
                let stream = async {
                    let rule =
                        zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).path_namespace(ROOT)?.build();
                    zbus::MessageStream::for_match_rule(rule, &conn, None).await
                };
                let Ok(mut stream) = stream.await else { return };
                drop(ready);
                while futures_lite::StreamExt::next(&mut stream).await.is_some() {
                    if tx.send(()).is_err() {
                        break;
                    }
                }
            });
        });
        // So a change right after this returns is not missed.
        let _ = listening.recv();
        rx
    }

    fn formats(&self) -> Vec<Filesystem> {
        let can = |fs: &Filesystem| {
            self.call::<_, ((bool, String),)>(MANAGER, &format!("{NAME}.Manager"), "CanFormat", &(fs.id(),))
                .is_ok_and(|((yes, _),)| yes)
        };
        Filesystem::ALL.into_iter().filter(can).collect()
    }

    fn mount(&self, block: &str) -> Result<PathBuf, String> {
        let at: String = self.call(block, &format!("{NAME}.Filesystem"), "Mount", &(Options::new(),))?;
        Ok(PathBuf::from(at))
    }

    fn unmount(&self, block: &str) -> Result<(), String> {
        self.block_call(block, "Filesystem", "Unmount", &(Options::new(),))
    }

    fn unlock(&self, block: &str, passphrase: &str) -> Result<String, String> {
        let body = (passphrase, Options::new());
        let opened: OwnedObjectPath = self.call(block, &format!("{NAME}.Encrypted"), "Unlock", &body)?;
        Ok(opened.as_str().to_owned())
    }

    fn lock(&self, block: &str) -> Result<(), String> {
        self.block_call(block, "Encrypted", "Lock", &(Options::new(),))
    }

    fn format(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String> {
        self.block_call(block, "Block", "Format", &(fs.id(), format_options(fs, label)))
    }

    fn create_table(&self, block: &str) -> Result<(), String> {
        // Without `tear-down`, which would also remove fstab and crypttab entries.
        self.block_call(block, "Block", "Format", &("dos", erasing()))
    }

    fn create_partition(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String> {
        let body = (0_u64, 0_u64, "", "", erasing(), fs.id(), format_options(fs, label));
        let interface = format!("{NAME}.PartitionTable");
        self.call::<_, OwnedObjectPath>(block, &interface, "CreatePartitionAndFormat", &body).map(drop)
    }

    fn open_for_write(&self, block: &str) -> Result<Opened, String> {
        let flags = Options::from([("flags", Value::from(libc::O_EXCL | libc::O_CLOEXEC))]);
        let fd: zvariant::OwnedFd = self.call(block, &format!("{NAME}.Block"), "OpenDevice", &("w", flags))?;
        let mut file = File::from(OwnedFd::from(fd));
        let number = file.metadata().map_err(|e| e.to_string())?.rdev();
        let size = file.seek(SeekFrom::End(0)).and_then(|size| file.rewind().map(|()| size));
        let sequence = open_sequence(&file);
        Ok(Opened { size: size.map_err(|e| e.to_string())?, number, sequence, file })
    }

    fn rescan(&self, block: &str) -> Result<(), String> {
        self.block_call(block, "Block", "Rescan", &(Options::new(),))
    }

    fn cancel_job(&self, job: &str) -> Result<(), String> {
        self.block_call(job, "Job", "Cancel", &(Options::new(),))
    }
}
