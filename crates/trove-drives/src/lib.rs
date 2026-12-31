//! Drives and servers: what UDisks2 knows about the disks, mounting, unlocking and erasing them,
//! servers mounted through GVfs and the machines of a tailnet. No UI types, and nothing runs
//! until it is called.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod erase;
pub mod gvfs;
pub mod model;
pub mod tailscale;
#[cfg(unix)]
pub mod udisks;

use std::fs::File;
use std::path::PathBuf;

pub use erase::{Cancel, EraseError, Step, format, write_image};
pub use model::{Block, Drive, Filesystem, Job, Refusal, Shown, Snapshot, Target, may_erase};

/// A device open for writing, and what the descriptor itself says it is.
pub struct Opened {
    pub file: File,
    pub size: u64,
    /// As in [`Block::number`].
    pub number: u64,
    /// As in [`Block::sequence`].
    pub sequence: Option<u64>,
}

/// The disk service. Every call blocks, so none belongs on a UI thread.
pub trait Disks: Send + Sync {
    fn snapshot(&self) -> Result<Snapshot, String>;
    /// A message after anything the service shows has changed, until the receiver is dropped.
    fn changes(&self) -> flume::Receiver<()>;
    /// Which of [`Filesystem::ALL`] the machine can create.
    fn formats(&self) -> Vec<Filesystem>;
    /// Mounts `block` and returns the folder.
    fn mount(&self, block: &str) -> Result<PathBuf, String>;
    fn unmount(&self, block: &str) -> Result<(), String>;
    /// Unlocks an encrypted `block` and returns the block that appears.
    fn unlock(&self, block: &str, passphrase: &str) -> Result<String, String>;
    fn lock(&self, block: &str) -> Result<(), String>;
    /// Replaces what is on `block` with an empty file system.
    fn format(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String>;
    /// Replaces what is on a whole disk with an empty partition table.
    fn create_table(&self, block: &str) -> Result<(), String>;
    /// Fills the empty partition table of a disk with one partition holding an empty file system.
    fn create_partition(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String>;
    /// The device itself, opened for writing and refused while anything else uses it.
    fn open_for_write(&self, block: &str) -> Result<Opened, String>;
    fn rescan(&self, block: &str) -> Result<(), String>;
    fn cancel_job(&self, job: &str) -> Result<(), String>;
}

/// The program `name` on `PATH`.
pub fn find_program(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join(name)).find(|p| p.is_file())
}
