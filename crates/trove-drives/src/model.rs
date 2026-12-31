//! The disks as one snapshot, what the sidebar lists of them, and whether a disk may be erased.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use trove_i18n::{tr, tr_mark};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Drive {
    pub id: String,
    pub vendor: String,
    pub model: String,
    pub serial: String,
    pub size: u64,
    pub removable: bool,
    /// `usb`, `sdio`, or empty for a disk inside the machine.
    pub bus: String,
    pub optical: bool,
    /// When the medium now in the drive was detected, 0 without one. Another card in the same
    /// reader differs in nothing else.
    pub media_detected: u64,
}

/// What a drive of this model is called on screen.
fn named(model: &str) -> String {
    if model.is_empty() { tr!("Unnamed drive").to_owned() } else { model.to_owned() }
}

impl Drive {
    /// "SanDisk Ultra", empty when the drive says neither.
    fn full_model(&self) -> String {
        format!("{} {}", self.vendor.trim(), self.model.trim()).trim().to_owned()
    }

    pub fn name(&self) -> String {
        named(&self.full_model())
    }

    pub fn is_removable(&self) -> bool {
        self.removable || matches!(self.bus.as_str(), "usb" | "sdio")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub id: String,
    /// `/dev/sda1`.
    pub device: String,
    /// The `dev_t`.
    pub number: u64,
    /// The kernel's number for the medium, new with every medium; `None` where it keeps none.
    pub sequence: Option<u64>,
    /// The drive the block is on; `None` for a loop or mapper device.
    pub drive: Option<String>,
    /// The encrypted block this one is the opened view of.
    pub backing: Option<String>,
    /// `filesystem`, `crypto`, `raid`, `other` or empty.
    pub usage: String,
    pub fs_type: String,
    pub label: String,
    pub uuid: String,
    pub size: u64,
    pub read_only: bool,
    /// The service asks that no one list it.
    pub hidden: bool,
    /// Part of the machine's own disks.
    pub system: bool,
    pub mounts: Vec<PathBuf>,
    /// Swap space in use.
    pub swapping: bool,
    pub partition: bool,
    /// A GPT type GUID or an MBR type such as `0x82`.
    pub partition_type: String,
    /// A disk with a partition table, so its file systems are on the partitions.
    pub table: bool,
    /// `fstab` or `crypttab` names it, or what is inside it.
    pub configured: bool,
}

/// Something the service is doing to a block.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Job {
    pub id: String,
    /// `format-mkfs`, `filesystem-mount` and so on.
    pub operation: String,
    pub progress: Option<f64>,
    pub cancelable: bool,
    pub objects: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub drives: Vec<Drive>,
    pub blocks: Vec<Block>,
    pub jobs: Vec<Job>,
}

/// A file system a drive can be formatted with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filesystem {
    Exfat,
    Fat32,
    Ext4,
    Ntfs,
}

impl Filesystem {
    pub const ALL: [Self; 4] = [Self::Exfat, Self::Fat32, Self::Ext4, Self::Ntfs];

    /// The name UDisks2 takes.
    pub fn id(self) -> &'static str {
        match self {
            Self::Exfat => "exfat",
            Self::Fat32 => "vfat",
            Self::Ext4 => "ext4",
            Self::Ntfs => "ntfs",
        }
    }

    /// The longest name the file system keeps, in bytes.
    pub fn label_limit(self) -> usize {
        match self {
            Self::Fat32 => 11,
            Self::Exfat => 15,
            Self::Ext4 => 16,
            Self::Ntfs => 32,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Exfat => "exFAT",
            Self::Fat32 => "FAT32",
            Self::Ext4 => "ext4",
            Self::Ntfs => "NTFS",
        }
    }
}

/// A block the sidebar lists besides the mounted ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub block: String,
    pub name: String,
    pub size: u64,
    pub encrypted: bool,
    pub removable: bool,
    /// Has no file system to open, so it can only be formatted or written.
    pub blank: bool,
}

/// Partitions that hold the machine or its recovery, never a person's files.
const NOT_DATA: [&str; 9] = [
    "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
    "e3c9e316-0b5c-4db8-817d-f92df00215ae",
    "de94bba4-06d1-4d40-a16a-bfd50179d6ac",
    "21686148-6449-6e6f-744e-656564454649",
    "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f",
    "bc13c2ff-59e6-4262-a352-b275fd6f7172",
    "0x27",
    "0x82",
    "0xef",
];

impl Snapshot {
    pub fn block(&self, id: &str) -> Option<&Block> {
        self.blocks.iter().find(|b| b.id == id)
    }

    pub fn drive(&self, id: &str) -> Option<&Drive> {
        self.drives.iter().find(|d| d.id == id)
    }

    /// The opened view of an encrypted block, when it is unlocked.
    pub fn cleartext(&self, id: &str) -> Option<&Block> {
        self.blocks.iter().find(|b| b.backing.as_deref() == Some(id))
    }

    /// The drive a block is on, through the encrypted block it came from.
    pub fn drive_of(&self, block: &Block) -> Option<&Drive> {
        let mut at = block;
        for _ in 0..4 {
            if let Some(drive) = &at.drive {
                return self.drive(drive);
            }
            at = self.block(at.backing.as_deref()?)?;
        }
        None
    }

    /// Every block on `drive`, with what was opened from them.
    pub fn on_drive(&self, drive: &str) -> Vec<&Block> {
        self.blocks.iter().filter(|b| self.drive_of(b).is_some_and(|d| d.id == drive)).collect()
    }

    /// The blocks that erasing `block` takes with it: the whole drive for a disk, else the
    /// partition and what was opened from it.
    pub fn held(&self, block: &Block) -> Vec<&Block> {
        let on_drive = block.drive.as_deref().map(|d| self.on_drive(d)).unwrap_or_default();
        let held = |b: &&Block| !block.partition || b.id == block.id || b.backing.as_deref() == Some(&block.id);
        on_drive.into_iter().filter(held).collect()
    }

    /// The drives and partitions a click can mount or unlock, and the removable disks with
    /// nothing on them to open. Mounted ones are listed from the mount table already.
    pub fn unmounted(&self) -> Vec<Shown> {
        let mut shown: Vec<Shown> = self.blocks.iter().filter_map(|b| self.listed(b)).collect();
        for drive in self.drives.iter().filter(|d| d.is_removable() && !d.optical) {
            let blocks = self.on_drive(&drive.id);
            let used = blocks.iter().any(|b| !b.mounts.is_empty() || shown.iter().any(|s| s.block == b.id));
            if used {
                continue;
            }
            if let Some(disk) = blocks.iter().find(|b| b.drive.is_some() && !b.partition && !b.hidden && b.size > 0) {
                shown.push(Shown {
                    block: disk.id.clone(),
                    name: drive.name(),
                    size: disk.size,
                    encrypted: false,
                    removable: true,
                    blank: true,
                });
            }
        }
        shown.sort_by(|a, b| self.block(&a.block).map(|x| &x.device).cmp(&self.block(&b.block).map(|x| &x.device)));
        shown
    }

    fn listed(&self, block: &Block) -> Option<Shown> {
        let encrypted = block.usage == "crypto";
        let readable = block.usage == "filesystem" || (encrypted && self.cleartext(&block.id).is_none());
        if !readable || block.hidden || !block.mounts.is_empty() || block.swapping {
            return None;
        }
        if NOT_DATA.contains(&block.partition_type.to_ascii_lowercase().as_str()) {
            return None;
        }
        let drive = self.drive_of(block)?;
        let name = if block.label.is_empty() {
            let size = size_text(block.size);
            if encrypted { tr!("{size} encrypted", size = size) } else { tr!("{size} volume", size = size) }
        } else {
            block.label.clone()
        };
        Some(Shown {
            block: block.id.clone(),
            name,
            size: block.size,
            encrypted,
            removable: drive.is_removable(),
            blank: false,
        })
    }

    /// The block mounted at `mount`.
    pub fn mounted_at(&self, mount: &Path) -> Option<&Block> {
        self.blocks.iter().find(|b| b.mounts.iter().any(|m| m == mount))
    }
}

/// "32.0 GB", in the powers of ten that drives are sold in.
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = [tr_mark!("bytes"), tr_mark!("KB"), tr_mark!("MB"), tr_mark!("GB"), tr_mark!("TB")];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000. && unit + 1 < UNITS.len() {
        value /= 1000.;
        unit += 1;
    }
    let number = if unit == 0 { bytes.to_string() } else { trove_i18n::decimal(format!("{value:.1}")) };
    format!("{number} {}", trove_i18n::text(UNITS[unit]))
}

/// Why a block may not be erased.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Gone,
    NotADisk,
    Internal,
    ReadOnly,
    Empty,
    /// Something on the drive is mounted where the system lives.
    SystemPath(PathBuf),
    Swap,
    /// Part of a RAID or volume group, so what it holds cannot be told.
    Pooled,
    /// `fstab` or `crypttab` has an entry for it, which erasing would leave pointing at nothing.
    Configured,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone => f.write_str(tr!("The drive is no longer there")),
            Self::NotADisk => f.write_str(tr!("This is not a drive")),
            Self::Internal => f.write_str(tr!("Only removable drives can be erased")),
            Self::ReadOnly => f.write_str(tr!("The drive is read-only")),
            Self::Empty => f.write_str(tr!("There is no disk in the drive")),
            Self::SystemPath(at) => {
                f.write_str(&tr!("The drive holds {path}, which the system uses", path = at.display()))
            }
            Self::Swap => f.write_str(tr!("The drive is in use as swap space")),
            Self::Pooled => f.write_str(tr!("The drive is part of a RAID or volume group")),
            Self::Configured => f.write_str(tr!("The drive is set up in /etc/fstab or /etc/crypttab")),
        }
    }
}

/// What the confirmation names, and what must still be true when the erasing starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub block: String,
    pub device: String,
    /// As the drive reports it, empty when it does not: the target is compared, never shown.
    pub model: String,
    pub size: u64,
    /// A whole disk, not one of its partitions.
    pub whole: bool,
    pub drive: String,
    pub serial: String,
    pub media_detected: u64,
    pub number: u64,
    pub sequence: Option<u64>,
}

impl Target {
    pub fn name(&self) -> String {
        named(&self.model)
    }
}

/// The folders a desktop mounts removable media under. A mount anywhere else belongs to the
/// system.
const MEDIA: [&str; 3] = ["/media", "/run/media", "/mnt"];

fn system_mount(at: &Path) -> bool {
    !MEDIA.iter().any(|base| at != Path::new(base) && at.starts_with(base))
}

/// Whether the disk or partition `id` may be erased. A yes needs a removable drive with nothing
/// on any of its partitions that the running system uses.
pub fn may_erase(snapshot: &Snapshot, id: &str) -> Result<Target, Refusal> {
    let block = snapshot.block(id).ok_or(Refusal::Gone)?;
    let drive = block.drive.as_deref().and_then(|d| snapshot.drive(d)).ok_or(Refusal::NotADisk)?;
    let blocks = snapshot.on_drive(&drive.id);
    if !drive.is_removable() || drive.optical || blocks.iter().any(|b| b.system) {
        return Err(Refusal::Internal);
    }
    if block.read_only {
        return Err(Refusal::ReadOnly);
    }
    if block.size == 0 {
        return Err(Refusal::Empty);
    }
    // A file system spread over several devices reports its mount on one of them only.
    let uuids: HashSet<&str> = blocks.iter().map(|b| b.uuid.as_str()).filter(|u| !u.is_empty()).collect();
    let shared = snapshot.blocks.iter().filter(|b| uuids.contains(b.uuid.as_str()));
    for b in blocks.iter().copied().chain(shared) {
        if let Some(at) = b.mounts.iter().find(|m| system_mount(m)) {
            return Err(Refusal::SystemPath(at.clone()));
        }
    }
    if blocks.iter().any(|b| b.swapping) {
        return Err(Refusal::Swap);
    }
    if blocks.iter().any(|b| b.usage == "raid") {
        return Err(Refusal::Pooled);
    }
    if snapshot.held(block).iter().any(|b| b.configured) {
        return Err(Refusal::Configured);
    }
    Ok(Target {
        block: block.id.clone(),
        device: block.device.clone(),
        model: drive.full_model(),
        size: block.size,
        whole: !block.partition,
        drive: drive.id.clone(),
        serial: drive.serial.clone(),
        media_detected: drive.media_detected,
        number: block.number,
        sequence: block.sequence,
    })
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub fn stick() -> Drive {
        Drive {
            id: "d/usb".into(),
            vendor: "SanDisk".into(),
            model: "Ultra".into(),
            serial: "123".into(),
            size: 32_000_000_000,
            removable: true,
            bus: "usb".into(),
            optical: false,
            media_detected: 1,
        }
    }

    pub fn nvme() -> Drive {
        Drive { id: "d/nvme".into(), model: "Samsung 990".into(), size: 1_000_000_000_000, ..Drive::default() }
    }

    pub fn block(id: &str, drive: &str) -> Block {
        Block {
            id: id.into(),
            device: format!("/dev/{id}"),
            drive: Some(drive.into()),
            usage: "filesystem".into(),
            fs_type: "ext4".into(),
            size: 16_000_000_000,
            partition: true,
            ..Block::default()
        }
    }

    /// A stick with a mounted and an unmounted partition beside the system disk.
    pub fn snapshot() -> Snapshot {
        let disk = Block {
            partition: false,
            usage: String::new(),
            table: true,
            size: 32_000_000_000,
            ..block("sda", "d/usb")
        };
        let photos =
            Block { label: "Photos".into(), mounts: vec!["/run/media/a/Photos".into()], ..block("sda1", "d/usb") };
        let spare = Block { label: "Spare".into(), ..block("sda2", "d/usb") };
        let esp = Block {
            system: true,
            mounts: vec!["/boot".into()],
            partition_type: "c12a7328-f81f-11d2-ba4b-00a0c93ec93b".into(),
            ..block("nvme0n1p1", "d/nvme")
        };
        let root = Block { system: true, mounts: vec!["/".into()], ..block("nvme0n1p2", "d/nvme") };
        let data = Block { system: true, label: "Data".into(), ..block("nvme0n1p3", "d/nvme") };
        Snapshot { drives: vec![stick(), nvme()], blocks: vec![disk, photos, spare, esp, root, data], jobs: Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn with(change: impl FnOnce(&mut Snapshot)) -> Snapshot {
        let mut s = snapshot();
        change(&mut s);
        s
    }

    fn at<'a>(s: &'a mut Snapshot, id: &str) -> &'a mut Block {
        s.blocks.iter_mut().find(|b| b.id == id).unwrap()
    }

    #[test]
    fn a_removable_stick_and_its_partitions_may_be_erased() {
        let target = may_erase(&snapshot(), "sda").unwrap();
        assert_eq!((target.device.as_str(), target.model.as_str(), target.whole), ("/dev/sda", "SanDisk Ultra", true));
        assert!(!may_erase(&snapshot(), "sda2").unwrap().whole);
    }

    #[test]
    fn a_target_keeps_an_unnamed_drive_unnamed() {
        let s = with(|s| s.drives.iter_mut().for_each(|d| (d.vendor, d.model) = (String::new(), String::new())));
        let target = may_erase(&s, "sda").unwrap();
        assert_eq!((target.model.as_str(), target.name().as_str()), ("", "Unnamed drive"));
    }

    #[test]
    fn the_machines_own_disks_never() {
        for id in ["nvme0n1p1", "nvme0n1p2", "nvme0n1p3"] {
            assert_eq!(may_erase(&snapshot(), id), Err(Refusal::Internal), "{id}");
        }
        let flagged = with(|s| at(s, "sda2").system = true);
        assert_eq!(may_erase(&flagged, "sda"), Err(Refusal::Internal));
    }

    #[test]
    fn a_usb_disk_the_system_runs_from_never() {
        for path in ["/", "/home", "/boot/efi", "/run/archiso/bootmnt", "/media", "/srv/data"] {
            let s = with(|s| at(s, "sda2").mounts = vec![path.into()]);
            assert_eq!(may_erase(&s, "sda1"), Err(Refusal::SystemPath(path.into())), "{path}");
        }
        for path in ["/media/a/x", "/run/media/a/x", "/mnt/x"] {
            let s = with(|s| at(s, "sda2").mounts = vec![path.into()]);
            assert!(may_erase(&s, "sda").is_ok(), "{path}");
        }
    }

    #[test]
    fn an_opened_encrypted_partition_counts_as_its_drive() {
        let s = with(|s| {
            at(s, "sda2").usage = "crypto".into();
            s.blocks.push(Block {
                drive: None,
                backing: Some("sda2".into()),
                mounts: vec!["/home".into()],
                ..block("dm-0", "")
            });
        });
        assert_eq!(may_erase(&s, "sda"), Err(Refusal::SystemPath("/home".into())));
        assert_eq!(may_erase(&s, "dm-0"), Err(Refusal::NotADisk));
    }

    #[test]
    fn swap_pools_shared_file_systems_and_read_only_media_are_refused() {
        assert_eq!(may_erase(&with(|s| at(s, "sda2").swapping = true), "sda"), Err(Refusal::Swap));
        assert_eq!(may_erase(&with(|s| at(s, "sda2").usage = "raid".into()), "sda"), Err(Refusal::Pooled));
        let spread = with(|s| {
            at(s, "sda2").uuid = "u".into();
            at(s, "nvme0n1p2").uuid = "u".into();
        });
        assert_eq!(may_erase(&spread, "sda2"), Err(Refusal::SystemPath("/".into())));
        assert_eq!(may_erase(&with(|s| at(s, "sda").read_only = true), "sda"), Err(Refusal::ReadOnly));
        assert_eq!(may_erase(&with(|s| at(s, "sda").size = 0), "sda"), Err(Refusal::Empty));
        assert_eq!(may_erase(&with(|s| s.drives[0].optical = true), "sda"), Err(Refusal::Internal));
        assert_eq!(may_erase(&snapshot(), "sdz"), Err(Refusal::Gone));
    }

    #[test]
    fn another_card_in_the_same_reader_is_another_target() {
        let swapped = with(|s| s.drives[0].media_detected = 2);
        assert_ne!(may_erase(&swapped, "sda"), may_erase(&snapshot(), "sda"));
    }

    #[test]
    fn a_target_fstab_or_crypttab_names_is_refused() {
        let s = with(|s| at(s, "sda2").configured = true);
        assert_eq!(may_erase(&s, "sda"), Err(Refusal::Configured));
        assert_eq!(may_erase(&s, "sda2"), Err(Refusal::Configured));
        assert!(may_erase(&s, "sda1").is_ok(), "its neighbour keeps its entry");
    }

    #[test]
    fn unmounted_data_is_listed_and_system_partitions_are_not() {
        let s = with(|s| {
            s.blocks.push(Block { partition_type: "0x82".into(), ..block("sda3", "d/usb") });
            s.blocks.push(Block { hidden: true, ..block("sda4", "d/usb") });
            s.blocks.push(Block { usage: "crypto".into(), ..block("sda5", "d/usb") });
        });
        let names: Vec<(String, bool)> = s.unmounted().into_iter().map(|x| (x.name, x.encrypted)).collect();
        let want = [("Data", false), ("Spare", false), ("16.0 GB encrypted", true)];
        assert_eq!(names, want.map(|(n, e)| (n.to_owned(), e)));
    }

    #[test]
    fn a_blank_stick_is_listed_so_it_can_be_formatted() {
        let s = with(|s| {
            s.blocks.retain(|b| !b.id.starts_with("sda") || b.id == "sda");
            at(s, "sda").table = false;
        });
        let blank: Vec<Shown> = s.unmounted().into_iter().filter(|x| x.blank).collect();
        assert_eq!(blank.len(), 1);
        assert_eq!(blank[0].name, "SanDisk Ultra");
    }
}
