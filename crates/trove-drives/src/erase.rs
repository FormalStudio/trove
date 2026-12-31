//! Formatting a drive and writing an image to it. Both look at the drive again right before the
//! first destructive call, so what was confirmed is what gets erased.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use trove_i18n::tr;

use crate::Disks;
use crate::model::{Filesystem, Refusal, Target, may_erase};

#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Unmounting,
    /// How far along, when it is known.
    Working(Option<f32>),
    /// Waiting for the last bytes to reach the drive.
    Finishing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EraseError {
    Refused(Refusal),
    /// Another drive is where the confirmed one was.
    Changed,
    /// Stopped by the user; `partly` when the drive was already written to.
    Cancelled {
        partly: bool,
    },
    Failed(String),
}

impl std::fmt::Display for EraseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => why.fmt(f),
            Self::Changed => f.write_str(tr!("The drive changed since it was confirmed. Nothing was erased.")),
            Self::Cancelled { partly: false } => f.write_str(tr!("Cancelled. Nothing was erased.")),
            Self::Cancelled { partly: true } => {
                f.write_str(tr!("Cancelled. The drive is unfinished and has to be formatted."))
            }
            Self::Failed(why) => f.write_str(why),
        }
    }
}

fn checked(disks: &dyn Disks, confirmed: &Target) -> Result<crate::Snapshot, EraseError> {
    let snapshot = disks.snapshot().map_err(EraseError::Failed)?;
    let now = may_erase(&snapshot, &confirmed.block).map_err(EraseError::Refused)?;
    if now != *confirmed {
        return Err(EraseError::Changed);
    }
    Ok(snapshot)
}

/// Unmounts and locks everything the target holds: the whole drive for a disk, else the one
/// partition.
fn release(disks: &dyn Disks, confirmed: &Target, cancel: &Cancel) -> Result<(), EraseError> {
    let snapshot = checked(disks, confirmed)?;
    let blocks = snapshot.block(&confirmed.block).map(|b| snapshot.held(b)).unwrap_or_default();
    for b in blocks.iter().filter(|b| !b.mounts.is_empty()) {
        if cancel.is_cancelled() {
            return Err(EraseError::Cancelled { partly: false });
        }
        disks.unmount(&b.id).map_err(EraseError::Failed)?;
    }
    for b in blocks.iter().filter_map(|b| b.backing.as_deref()) {
        disks.lock(b).map_err(EraseError::Failed)?;
    }
    let after = checked(disks, confirmed)?;
    if after
        .on_drive(&confirmed.drive)
        .iter()
        .any(|b| (confirmed.whole || b.id == confirmed.block) && !b.mounts.is_empty())
    {
        return Err(EraseError::Failed(tr!("Something mounted the drive again").to_owned()));
    }
    if cancel.is_cancelled() {
        return Err(EraseError::Cancelled { partly: false });
    }
    Ok(())
}

pub fn format(
    disks: &Arc<dyn Disks>,
    confirmed: &Target,
    fs: Filesystem,
    label: &str,
    cancel: &Cancel,
    progress: &(dyn Fn(Step) + Sync),
) -> Result<(), EraseError> {
    progress(Step::Unmounting);
    release(disks.as_ref(), confirmed, cancel)?;
    progress(Step::Working(None));
    let call = |partly: bool, on_partitions, work: &dyn Fn() -> Result<(), String>| {
        let started = Cell::new(partly);
        // Unmounting and listing the jobs take time in which the card can change or Cancel be
        // pressed, so both are asked about last.
        let work = || {
            checked(disks.as_ref(), confirmed).map_err(|why| match why {
                EraseError::Changed if partly => {
                    EraseError::Failed(tr!("The drive changed while it was formatted").to_owned())
                }
                other => other,
            })?;
            if cancel.is_cancelled() {
                return Err(EraseError::Cancelled { partly });
            }
            started.set(true);
            work().map_err(EraseError::Failed)
        };
        following(disks.as_ref(), confirmed, on_partitions, cancel, progress, &work)
            .map_err(|why| if cancel.is_cancelled() { EraseError::Cancelled { partly: started.get() } } else { why })
    };
    if !confirmed.whole {
        return call(false, false, &|| disks.format(&confirmed.block, fs, label));
    }
    call(false, false, &|| disks.create_table(&confirmed.block))?;
    // The table is new and empty, so any partition from here on is the one being made.
    call(true, true, &|| disks.create_partition(&confirmed.block, fs, label))
}

/// What UDisks2 calls the jobs that formatting starts.
const FORMAT_JOBS: [&str; 3] = ["partition-create", "format-mkfs", "partition-modify"];

/// Runs `work`, reporting the progress of the jobs it starts on the confirmed block, and on the
/// partitions of its drive with `on_partitions`, and cancelling them once asked to.
fn following(
    disks: &dyn Disks,
    confirmed: &Target,
    on_partitions: bool,
    cancel: &Cancel,
    progress: &(dyn Fn(Step) + Sync),
    work: &dyn Fn() -> Result<(), EraseError>,
) -> Result<(), EraseError> {
    let changes = disks.changes();
    let before: HashSet<String> =
        disks.snapshot().map_err(EraseError::Failed)?.jobs.into_iter().map(|j| j.id).collect();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut asked = HashSet::new();
            while !done.load(Ordering::SeqCst) {
                let _ = changes.recv_timeout(Duration::from_millis(200));
                let Ok(snapshot) = disks.snapshot() else { continue };
                let on_target = |id: &String| {
                    *id == confirmed.block
                        || on_partitions
                            && snapshot
                                .block(id)
                                .is_some_and(|b| b.partition && b.drive.as_ref() == Some(&confirmed.drive))
                };
                let ours = snapshot.jobs.iter().filter(|j| {
                    !before.contains(&j.id)
                        && FORMAT_JOBS.contains(&j.operation.as_str())
                        && j.objects.iter().any(on_target)
                });
                for job in ours {
                    if cancel.is_cancelled()
                        && job.cancelable
                        && !asked.contains(&job.id)
                        && disks.cancel_job(&job.id).is_ok()
                    {
                        asked.insert(job.id.clone());
                    }
                    if !done.load(Ordering::SeqCst) {
                        progress(Step::Working(job.progress.map(|p| p as f32)));
                    }
                }
            }
        });
        let result = work();
        done.store(true, Ordering::SeqCst);
        result
    })
}

/// How much goes to the drive at once, and how often it is flushed so the progress shown is
/// what the drive has.
const CHUNK: usize = 4 << 20;
const FLUSH_EVERY: u64 = 32 << 20;

/// Why `image` cannot be written to `target`, from its size and place alone.
pub fn image_problem(image: &Path, size: u64, target: &Target, mounts: &[std::path::PathBuf]) -> Option<String> {
    if !target.whole {
        return Some(tr!("An image replaces a whole drive, not one partition").to_owned());
    }
    if size == 0 {
        return Some(tr!("The image is empty").to_owned());
    }
    if size > target.size {
        return Some(tr!("The image is larger than the drive").to_owned());
    }
    mounts.iter().any(|m| image.starts_with(m)).then(|| tr!("The image is on the drive it would erase").to_owned())
}

pub fn write_image(
    disks: &Arc<dyn Disks>,
    confirmed: &Target,
    image: &Path,
    cancel: &Cancel,
    progress: &(dyn Fn(Step) + Sync),
) -> Result<(), EraseError> {
    let failed = |e: std::io::Error| EraseError::Failed(e.to_string());
    let image = image.canonicalize().map_err(failed)?;
    let meta = image.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err(EraseError::Failed(tr!("The image is not a file").to_owned()));
    }
    let snapshot = checked(disks.as_ref(), confirmed)?;
    let mounts: Vec<_> = snapshot.on_drive(&confirmed.drive).iter().flat_map(|b| b.mounts.clone()).collect();
    if let Some(why) = image_problem(&image, meta.len(), confirmed, &mounts) {
        return Err(EraseError::Failed(why));
    }
    let mut source = File::open(&image).map_err(failed)?;
    progress(Step::Unmounting);
    release(disks.as_ref(), confirmed, cancel)?;
    let opened = disks.open_for_write(&confirmed.block).map_err(EraseError::Failed)?;
    // Opening waits for the password prompt, long enough to change the card. The service may not
    // have noticed yet, so the descriptor is asked too.
    checked(disks.as_ref(), confirmed)?;
    if (opened.size, opened.number, opened.sequence) != (confirmed.size, confirmed.number, confirmed.sequence) {
        return Err(EraseError::Changed);
    }
    let mut device = opened.file;
    copy(&mut source, &mut device, meta.len(), cancel, progress)?;
    progress(Step::Finishing);
    device.sync_all().map_err(failed)?;
    drop(device);
    // The kernel rereads the partitions when the device closes; this only hurries it.
    let _ = disks.rescan(&confirmed.block);
    Ok(())
}

fn copy(
    source: &mut File,
    device: &mut File,
    total: u64,
    cancel: &Cancel,
    progress: &(dyn Fn(Step) + Sync),
) -> Result<(), EraseError> {
    let failed = |e: std::io::Error| EraseError::Failed(e.to_string());
    let mut chunk = vec![0; CHUNK];
    let (mut written, mut flushed) = (0_u64, 0_u64);
    progress(Step::Working(Some(0.)));
    loop {
        if cancel.is_cancelled() {
            return Err(EraseError::Cancelled { partly: written > 0 });
        }
        let read = match source.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(failed(e)),
        };
        device.write_all(&chunk[..read]).map_err(failed)?;
        written += read as u64;
        if written - flushed >= FLUSH_EVERY {
            device.sync_data().map_err(failed)?;
            flushed = written;
        }
        progress(Step::Working(Some((written as f64 / total as f64).min(1.) as f32)));
    }
    if written != total {
        return Err(EraseError::Failed(tr!("The image changed while it was written").to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;
    use crate::model::fixtures::{block, snapshot};
    use crate::{Job, Opened, Snapshot};

    /// A disk service in memory whose device is a plain file.
    struct Fake {
        snapshot: Mutex<Snapshot>,
        calls: Mutex<Vec<String>>,
        device: PathBuf,
        /// What the drive looks like once the first unmount has run.
        swap_after_unmount: Option<Snapshot>,
        /// Runs on the snapshot while the device is being opened, and says which medium the
        /// descriptor is for.
        while_opening: fn(&mut Snapshot) -> Option<u64>,
        /// Runs between the drive's release and the first destructive call.
        while_subscribing: Box<dyn Fn(&mut Snapshot) + Send + Sync>,
        /// Runs while the partition table is being made.
        while_partitioning: Box<dyn Fn() + Send + Sync>,
        /// The jobs that appear while the partition is made; it then takes until one is cancelled.
        jobs: Vec<Job>,
        cancelled: (flume::Sender<()>, flume::Receiver<()>),
    }

    impl Fake {
        fn call(&self, what: String) {
            self.calls.lock().unwrap().push(what);
        }
    }

    impl Disks for Fake {
        fn snapshot(&self) -> Result<Snapshot, String> {
            Ok(self.snapshot.lock().unwrap().clone())
        }
        fn changes(&self) -> flume::Receiver<()> {
            (self.while_subscribing)(&mut self.snapshot.lock().unwrap());
            flume::unbounded().1
        }
        fn formats(&self) -> Vec<Filesystem> {
            Filesystem::ALL.to_vec()
        }
        fn mount(&self, _: &str) -> Result<PathBuf, String> {
            Err("no".into())
        }
        fn unmount(&self, block: &str) -> Result<(), String> {
            self.call(format!("unmount {block}"));
            let mut s = self.snapshot.lock().unwrap();
            if let Some(swapped) = &self.swap_after_unmount {
                *s = swapped.clone();
            }
            for b in s.blocks.iter_mut().filter(|b| b.id == block) {
                b.mounts.clear();
            }
            Ok(())
        }
        fn unlock(&self, _: &str, _: &str) -> Result<String, String> {
            Err("no".into())
        }
        fn lock(&self, block: &str) -> Result<(), String> {
            self.call(format!("lock {block}"));
            Ok(())
        }
        fn format(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String> {
            self.call(format!("format {block} {} {label}", fs.id()));
            Ok(())
        }
        fn create_table(&self, block: &str) -> Result<(), String> {
            self.call(format!("table {block}"));
            (self.while_partitioning)();
            Ok(())
        }
        fn create_partition(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String> {
            self.call(format!("partition {block} {} {label}", fs.id()));
            if self.jobs.is_empty() {
                return Ok(());
            }
            self.snapshot.lock().unwrap().jobs.extend(self.jobs.clone());
            let _ = self.cancelled.1.recv_timeout(Duration::from_secs(5));
            // Long enough for a second, wrong cancel to be recorded.
            let _ = self.cancelled.1.recv_timeout(Duration::from_millis(500));
            Err("Cancelled".into())
        }
        fn open_for_write(&self, block: &str) -> Result<Opened, String> {
            self.call(format!("open {block}"));
            let mut s = self.snapshot.lock().unwrap();
            let sequence = (self.while_opening)(&mut s);
            let b = s.block(block).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&self.device).map_err(|e| e.to_string())?;
            Ok(Opened { file, size: b.size, number: b.number, sequence })
        }
        fn rescan(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn cancel_job(&self, job: &str) -> Result<(), String> {
            self.call(format!("cancel {job}"));
            let _ = self.cancelled.0.send(());
            Ok(())
        }
    }

    fn fake(dir: &Path, swap_after_unmount: Option<Snapshot>) -> (Arc<Fake>, Arc<dyn Disks>) {
        fake_with(dir, |fake| fake.swap_after_unmount = swap_after_unmount)
    }

    fn fake_with(dir: &Path, change: impl FnOnce(&mut Fake)) -> (Arc<Fake>, Arc<dyn Disks>) {
        let device = dir.join("device");
        std::fs::write(&device, b"").unwrap();
        let mut fake = Fake {
            snapshot: Mutex::new(snapshot()),
            calls: Mutex::new(Vec::new()),
            device,
            swap_after_unmount: None,
            while_opening: |_| None,
            while_subscribing: Box::new(|_| {}),
            while_partitioning: Box::new(|| {}),
            jobs: Vec::new(),
            cancelled: flume::unbounded(),
        };
        change(&mut fake);
        let fake = Arc::new(fake);
        (fake.clone(), fake)
    }

    fn calls(fake: &Fake) -> Vec<String> {
        fake.calls.lock().unwrap().clone()
    }

    #[test]
    fn formatting_a_disk_unmounts_it_then_partitions_it() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, disks) = fake(dir.path(), None);
        let target = may_erase(&snapshot(), "sda").unwrap();
        format(&disks, &target, Filesystem::Exfat, "Stick", &Cancel::default(), &|_| {}).unwrap();
        assert_eq!(calls(&fake), ["unmount sda1", "table sda", "partition sda exfat Stick"]);
    }

    #[test]
    fn formatting_a_partition_leaves_its_neighbours_mounted() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, disks) = fake(dir.path(), None);
        let target = may_erase(&snapshot(), "sda2").unwrap();
        format(&disks, &target, Filesystem::Ext4, "", &Cancel::default(), &|_| {}).unwrap();
        assert_eq!(calls(&fake), ["format sda2 ext4 "]);
    }

    #[test]
    fn a_drive_that_changed_under_the_confirmation_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut other = snapshot();
        other.drives[0].serial = "999".into();
        let (fake, disks) = fake(dir.path(), Some(other));
        let target = may_erase(&snapshot(), "sda").unwrap();
        let result = format(&disks, &target, Filesystem::Exfat, "", &Cancel::default(), &|_| {});
        assert_eq!(result, Err(EraseError::Changed));
        assert_eq!(calls(&fake), ["unmount sda1"]);
    }

    #[test]
    fn a_swap_or_cancel_right_before_formatting_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["sda", "sda2"] {
            let target = may_erase(&snapshot(), id).unwrap();
            let formats = |fake: &Fake| calls(fake).iter().filter(|c| !c.starts_with("unmount")).count();

            let (fake, disks) = fake_with(dir.path(), |fake| {
                fake.while_subscribing = Box::new(|s| s.drives[0].serial = "999".into());
            });
            let result = format(&disks, &target, Filesystem::Exfat, "", &Cancel::default(), &|_| {});
            assert_eq!((result, formats(&fake)), (Err(EraseError::Changed), 0));

            let cancel = Cancel::default();
            let press = cancel.clone();
            let (fake, disks) = fake_with(dir.path(), |fake| {
                fake.while_subscribing = Box::new(move |_| press.cancel());
            });
            let result = format(&disks, &target, Filesystem::Exfat, "", &cancel, &|_| {});
            assert_eq!((result, formats(&fake)), (Err(EraseError::Cancelled { partly: false }), 0));
        }
    }

    #[test]
    fn the_system_disk_reaches_no_call_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, disks) = fake(dir.path(), None);
        let mut target = may_erase(&snapshot(), "sda").unwrap();
        target.block = "nvme0n1p2".into();
        let result = format(&disks, &target, Filesystem::Exfat, "", &Cancel::default(), &|_| {});
        assert!(matches!(result, Err(EraseError::Refused(_))));
        assert!(calls(&fake).is_empty());
    }

    #[test]
    fn an_image_is_written_whole_with_progress() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, disks) = fake(dir.path(), None);
        let image = dir.path().join("os.iso");
        let bytes: Vec<u8> = (0..CHUNK * 2 + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(&image, &bytes).unwrap();
        let target = may_erase(&snapshot(), "sda").unwrap();
        let steps = Mutex::new(Vec::new());
        write_image(&disks, &target, &image, &Cancel::default(), &|s| steps.lock().unwrap().push(s)).unwrap();
        assert_eq!(std::fs::read(&fake.device).unwrap(), bytes);
        assert_eq!(calls(&fake), ["unmount sda1", "open sda"]);
        assert!(steps.lock().unwrap().contains(&Step::Working(Some(1.))));
    }

    #[test]
    fn a_card_changed_while_the_device_opens_gets_no_byte() {
        // Once noticed by the service, once only by the descriptor.
        let noticed: fn(&mut Snapshot) -> Option<u64> = |s| {
            s.drives[0].media_detected = 2;
            None
        };
        for while_opening in [noticed, |_| Some(2)] {
            let dir = tempfile::tempdir().unwrap();
            let (fake, disks) = fake_with(dir.path(), |fake| fake.while_opening = while_opening);
            let image = dir.path().join("os.iso");
            std::fs::write(&image, b"image").unwrap();
            let target = may_erase(&snapshot(), "sda").unwrap();
            let result = write_image(&disks, &target, &image, &Cancel::default(), &|_| {});
            assert_eq!(result, Err(EraseError::Changed));
            assert_eq!(calls(&fake), ["unmount sda1", "open sda"]);
            assert_eq!(std::fs::read(&fake.device).unwrap(), b"");
        }
    }

    #[test]
    fn cancelling_reaches_the_new_partitions_job_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let job = |id: &str, operation: &str, on: &str| Job {
            id: id.into(),
            operation: operation.into(),
            cancelable: true,
            objects: vec![on.into()],
            ..Job::default()
        };
        let (fake, disks) = fake_with(dir.path(), |fake| {
            let s = fake.snapshot.get_mut().unwrap();
            s.jobs = vec![job("old", "format-mkfs", "sda1")];
            s.drives.push(crate::Drive { id: "d/other".into(), ..crate::Drive::default() });
            s.blocks.push(block("sdb1", "d/other"));
            fake.jobs = vec![
                job("elsewhere", "format-mkfs", "sdb1"),
                job("check", "filesystem-check", "sda"),
                job("ours", "format-mkfs", "sda1"),
            ];
        });
        let target = may_erase(&snapshot(), "sda").unwrap();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        // The first progress a job reports is the new partition's.
        let steps = Mutex::new(0);
        let result = format(&disks, &target, Filesystem::Exfat, "", &cancel, &|step| {
            if matches!(step, Step::Working(_)) {
                *steps.lock().unwrap() += 1;
                if *steps.lock().unwrap() == 2 {
                    stop.cancel();
                }
            }
        });
        assert_eq!(result, Err(EraseError::Cancelled { partly: true }));
        assert_eq!(calls(&fake), ["unmount sda1", "table sda", "partition sda exfat ", "cancel ours"]);
    }

    #[test]
    fn cancelling_while_the_table_is_made_leaves_out_the_partition() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let (fake, disks) = fake_with(dir.path(), |fake| fake.while_partitioning = Box::new(move || stop.cancel()));
        let target = may_erase(&snapshot(), "sda").unwrap();
        let result = format(&disks, &target, Filesystem::Exfat, "", &cancel, &|_| {});
        assert_eq!(result, Err(EraseError::Cancelled { partly: true }));
        assert_eq!(calls(&fake), ["unmount sda1", "table sda"]);
    }

    #[test]
    fn cancelling_stops_the_copy_and_says_the_drive_is_unfinished() {
        let dir = tempfile::tempdir().unwrap();
        let (fake, disks) = fake(dir.path(), None);
        let image = dir.path().join("os.iso");
        std::fs::write(&image, vec![1; CHUNK * 3]).unwrap();
        let target = may_erase(&snapshot(), "sda").unwrap();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let result = write_image(&disks, &target, &image, &cancel, &|s| {
            if matches!(s, Step::Working(Some(p)) if p > 0.) {
                stop.cancel();
            }
        });
        assert_eq!(result, Err(EraseError::Cancelled { partly: true }));
        assert_eq!(std::fs::metadata(&fake.device).unwrap().len(), CHUNK as u64);
    }

    #[test]
    fn an_image_too_large_or_on_the_drive_is_refused_before_anything() {
        let target = may_erase(&snapshot(), "sda").unwrap();
        let mounts = [PathBuf::from("/run/media/a/Photos")];
        let problem = |path: &str, size| image_problem(Path::new(path), size, &target, &mounts);
        assert!(problem("/home/a/os.iso", 1 << 30).is_none());
        assert!(problem("/home/a/os.iso", target.size + 1).is_some());
        assert!(problem("/run/media/a/Photos/os.iso", 1 << 30).is_some());
        assert!(problem("/home/a/os.iso", 0).is_some());
    }
}
