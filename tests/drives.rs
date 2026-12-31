#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Tier 1: drives and servers, with a disk service that only records what it is asked and, for
//! Connect to Server, a shell script in place of `gio`. No real device or bus is touched.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nd::core::WindowId;
use nd::prelude::*;
use nd::test::{Size, TestApp};
use trove::drives::{self, EraseKind, EraseStage, FormatDrive, OpenDrive, Services};
use trove::{Location, Root};
use trove_drives::{Block, Disks, Drive, Filesystem, Opened, Snapshot, may_erase};

const WAIT: Duration = Duration::from_secs(10);

thread_local! {
    static FIXTURE: PathBuf = {
        let dir =
            tempfile::Builder::new().prefix("trove-drives").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap().keep();
        trove::demo_root_in(&dir)
    };
}

/// The fixture this test runs on, in its own folder: the remembered servers live in it too.
fn fixture() -> PathBuf {
    FIXTURE.with(Clone::clone)
}

struct Fake {
    snapshot: Mutex<Snapshot>,
    log: Mutex<Vec<String>>,
}

impl Fake {
    fn record(&self, call: String) {
        self.log.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl Disks for Fake {
    fn snapshot(&self) -> Result<Snapshot, String> {
        Ok(self.snapshot.lock().unwrap().clone())
    }

    fn changes(&self) -> flume::Receiver<()> {
        flume::unbounded().1
    }

    fn formats(&self) -> Vec<Filesystem> {
        Filesystem::ALL.to_vec()
    }

    fn mount(&self, block: &str) -> Result<PathBuf, String> {
        self.record(format!("mount {block}"));
        Ok(fixture().join("Documents"))
    }

    fn unmount(&self, block: &str) -> Result<(), String> {
        self.record(format!("unmount {block}"));
        Ok(())
    }

    fn unlock(&self, block: &str, passphrase: &str) -> Result<String, String> {
        self.record(format!("unlock {block}"));
        if passphrase == "right" { Ok("opened".to_owned()) } else { Err("Wrong passphrase".to_owned()) }
    }

    fn lock(&self, block: &str) -> Result<(), String> {
        self.record(format!("lock {block}"));
        Ok(())
    }

    fn format(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String> {
        self.record(format!("format {block} {} {label}", fs.id()));
        Ok(())
    }

    fn create_table(&self, block: &str) -> Result<(), String> {
        self.record(format!("table {block}"));
        Ok(())
    }

    fn create_partition(&self, block: &str, fs: Filesystem, label: &str) -> Result<(), String> {
        self.record(format!("partition {block} {} {label}", fs.id()));
        Ok(())
    }

    fn open_for_write(&self, _: &str) -> Result<Opened, String> {
        Err("no device".to_owned())
    }

    fn rescan(&self, _: &str) -> Result<(), String> {
        Ok(())
    }

    fn cancel_job(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

fn block(id: &str, drive: &str) -> Block {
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

/// A stick with a plain and an encrypted partition beside the system disk.
fn disks() -> Arc<Fake> {
    let stick = Drive {
        id: "stick".into(),
        vendor: "SanDisk".into(),
        model: "Ultra".into(),
        size: 32_000_000_000,
        removable: true,
        bus: "usb".into(),
        ..Drive::default()
    };
    let nvme = Drive { id: "nvme".into(), model: "Samsung".into(), size: 1_000_000_000_000, ..Drive::default() };
    let spare = Block { label: "Spare".into(), ..block("sda1", "stick") };
    let vault = Block {
        usage: "crypto".into(),
        fs_type: "crypto_LUKS".into(),
        label: "Vault".into(),
        ..block("sda2", "stick")
    };
    let root = Block { system: true, mounts: vec!["/".into()], ..block("nvme0n1p1", "nvme") };
    let data = Block { system: true, label: "Data".into(), ..block("nvme0n1p2", "nvme") };
    let snapshot = Snapshot { drives: vec![stick, nvme], blocks: vec![spare, vault, root, data], jobs: Vec::new() };
    Arc::new(Fake { snapshot: Mutex::new(snapshot), log: Mutex::default() })
}

struct Harness {
    cx: TestApp,
    window: WindowHandle<Root>,
}

impl Harness {
    fn new(services: Services) -> Self {
        let home = fixture();
        let mut cx = TestApp::new();
        let window = cx.open_window(Size { width: 1200., height: 800. }, |window, cx| {
            trove::init(cx);
            cx.new(|cx| Root::new(trove::Start::Path(home), window, cx))
        });
        let mut h = Self { cx, window };
        drives::provide(&mut h.cx, services);
        h.settle();
        h
    }

    fn with(disks: &Arc<Fake>) -> Self {
        Self::new(Services { disks: Some(disks.clone()), ..Services::default() })
    }

    fn settle(&mut self) {
        self.cx.run_until_idle();
        let root = self.window.root().clone();
        root.update(&mut self.cx, |r, cx| r.drain(Duration::from_secs(5), cx));
        self.cx.run_until_idle();
    }

    fn act(&mut self, action: impl Action) {
        let id = self.window.id();
        self.cx.dispatch_action(id, &action);
        self.settle();
    }

    fn location(&self) -> Location {
        self.window.root().read(&self.cx).active_tab().read(&self.cx).location().clone()
    }

    fn tree(&mut self) -> String {
        self.cx.semantic_tree().snapshot()
    }

    fn emit<E: 'static>(&mut self, window: WindowId, test_id: &str, event: E) {
        let node = nd::test::by_test_id(&mut self.cx, window, test_id).unwrap_or_else(|| panic!("no `{test_id}`"));
        self.cx.emit(node.id, event);
        self.settle();
    }

    fn windows(&self) -> usize {
        self.cx.window_ids().count()
    }
}

#[test]
fn unmounted_drives_are_listed_and_a_click_mounts_and_opens() {
    let fake = disks();
    let mut h = Harness::with(&fake);
    let tree = h.tree();
    for name in ["Spare", "Vault", "Data"] {
        assert!(tree.contains(name), "no {name} in\n{tree}");
    }
    h.act(OpenDrive("sda1".into()));
    assert_eq!(fake.calls(), ["mount sda1"]);
    assert_eq!(h.location(), Location::Dir(fixture().join("Documents")));
}

#[test]
fn nothing_shows_without_the_services() {
    let mut h = Harness::new(Services::default());
    let tree = h.tree();
    assert!(!tree.contains("Spare"), "{tree}");
    let windows = h.windows();
    h.act(drives::ConnectToServer);
    assert_eq!(h.windows(), windows, "no sheet without gio");
}

#[test]
fn an_encrypted_drive_asks_for_its_passphrase() {
    let fake = disks();
    let mut h = Harness::with(&fake);
    let windows = h.windows();
    h.act(OpenDrive("sda2".into()));
    assert_eq!(h.windows(), windows + 1);
    assert!(fake.calls().is_empty());

    let parent = h.window.id();
    let sheet = drives::open_unlock(&mut h.cx, parent, "sda2".into(), "Vault".into());
    let (entity, id) = (sheet.root().clone(), sheet.id());
    entity.update(&mut h.cx, |s, cx| {
        s.set_passphrase("wrong".into(), cx);
        s.unlock(id, cx);
    });
    h.settle();
    assert_eq!(entity.read(&h.cx).error(), Some("Wrong passphrase"));
    entity.update(&mut h.cx, |s, cx| {
        s.set_passphrase("right".into(), cx);
        s.unlock(id, cx);
    });
    h.settle();
    assert_eq!(fake.calls(), ["unlock sda2", "unlock sda2", "mount opened"]);
    assert_eq!(h.location(), Location::Dir(fixture().join("Documents")));
}

#[test]
fn formatting_names_the_drive_and_erases_only_after_the_confirmation() {
    let fake = disks();
    let mut h = Harness::with(&fake);
    let target = may_erase(&fake.snapshot().unwrap(), "sda1").unwrap();
    let parent = h.window.id();
    let sheet = drives::open_erase(&mut h.cx, parent, target, EraseKind::Format);
    let entity = sheet.root().clone();
    h.settle();
    entity.update(&mut h.cx, |s, cx| s.erase(cx));
    assert_eq!(*entity.read(&h.cx).stage(), EraseStage::Choose, "no erasing before the confirmation");
    entity.update(&mut h.cx, |s, cx| {
        s.set_label("Films".into(), cx);
        s.proceed(cx);
    });
    let named = entity.read(&h.cx).named();
    for part in ["/dev/sda1", "SanDisk Ultra", "GB"] {
        assert!(named.contains(part), "{named}");
    }
    entity.update(&mut h.cx, |s, cx| {
        s.erase(cx);
        s.drain(WAIT, cx);
    });
    h.settle();
    assert!(matches!(entity.read(&h.cx).stage(), EraseStage::Ended(_, false)), "{:?}", entity.read(&h.cx).stage());
    assert!(fake.calls().contains(&"format sda1 exfat Films".to_owned()), "{:?}", fake.calls());
}

#[test]
fn a_click_on_a_blank_drive_offers_to_format_it() {
    let fake = disks();
    fake.snapshot.lock().unwrap().blocks =
        vec![Block { usage: String::new(), partition: false, ..block("sda", "stick") }];
    let mut h = Harness::with(&fake);
    let (window, windows) = (h.window.id(), h.windows());
    h.emit(window, "places", nd::components::SourceSelected { id: "drive:sda".into() });
    assert_eq!(h.windows(), windows + 1);
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn another_card_in_the_reader_ends_the_confirmation() {
    let fake = disks();
    let mut h = Harness::with(&fake);
    let target = may_erase(&fake.snapshot().unwrap(), "sda1").unwrap();
    let parent = h.window.id();
    let sheet = drives::open_erase(&mut h.cx, parent, target, EraseKind::Format);
    let entity = sheet.root().clone();
    h.settle();
    entity.update(&mut h.cx, |s, cx| s.proceed(cx));
    assert_eq!(*entity.read(&h.cx).stage(), EraseStage::Confirm);
    fake.snapshot.lock().unwrap().drives[0].media_detected += 1;
    drives::shared(&mut h.cx).update(&mut h.cx, |d, cx| d.reload(cx));
    h.settle();
    entity.update(&mut h.cx, |s, cx| s.erase(cx));
    assert!(matches!(entity.read(&h.cx).stage(), EraseStage::Ended(_, true)), "{:?}", entity.read(&h.cx).stage());
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn a_system_drive_is_never_offered_for_erasing() {
    let fake = disks();
    let mut h = Harness::with(&fake);
    let drives = drives::shared(&mut h.cx);
    for block in ["nvme0n1p1", "nvme0n1p2"] {
        assert_eq!(drives.read(&h.cx).erasable(block), (None, None));
    }
    let windows = h.windows();
    h.act(FormatDrive("nvme0n1p2".into()));
    assert!(h.windows() <= windows + 1);
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

/// Writes the servers used before, as an earlier run of the app would have.
#[cfg(unix)]
fn used_before(uri: &str) {
    let state = fixture().join(".local/state/trove");
    std::fs::create_dir_all(&state).unwrap();
    let saved = format!(r#"{{"version":1,"data":{{"recent":["{uri}"]}}}}"#);
    std::fs::write(state.join("servers.json"), saved).unwrap();
}

/// A `gio` that asks for a password, writes what it is given to `answer` in `dir` and mounts
/// `folder`.
#[cfg(unix)]
fn gio(dir: &std::path::Path, folder: &std::path::Path) -> Services {
    use std::os::unix::fs::PermissionsExt;

    let gio = dir.join("gio");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = info ]; then echo 'local path: {}'; exit 0; fi\nprintf 'Password: '\nread -r pass\necho \"$pass\" > '{}'\n",
        folder.display(),
        dir.join("answer").display()
    );
    std::fs::write(&gio, script).unwrap();
    std::fs::set_permissions(&gio, std::fs::Permissions::from_mode(0o755)).unwrap();
    Services { gio: Some(gio), ..Services::default() }
}

#[cfg(unix)]
#[test]
fn a_server_is_connected_and_remembered_without_its_password() {
    let dir = tempfile::tempdir().unwrap();
    let folder = fixture().join("Pictures");
    used_before("smb://old.local/films");
    let mut h = Harness::new(gio(dir.path(), &folder));
    let parent = h.window.id();
    let sheet = drives::open_connect(&mut h.cx, parent, None);
    let entity = sheet.root().clone();
    assert!(entity.read(&h.cx).recent().is_empty(), "the history is not read while the sheet opens");
    h.settle();
    assert_eq!(entity.read(&h.cx).recent(), ["smb://old.local/films"]);

    // Typed a key at a time, as the field reports it, and never in the tree on the way.
    let mut shown = String::new();
    for key in "sftp://demo:7secret@nas.local".chars() {
        h.emit(sheet.id(), "connect-address", nd::components::TextChanged { text: format!("{shown}{key}").into() });
        let field = nd::test::by_test_id(&mut h.cx, sheet.id(), "connect-address").unwrap();
        shown = field.value.clone().unwrap_or_default();
        let tree = h.tree();
        assert!(!shown.contains('7') && !tree.contains("demo:7") && !tree.contains("secret"), "{tree}");
    }
    assert_eq!(shown, "sftp://demo:*******@nas.local");
    entity.update(&mut h.cx, |s, cx| {
        s.connect(cx);
        s.drain(WAIT, cx);
    });
    h.settle();
    assert_eq!(entity.read(&h.cx).error(), None);
    assert_eq!(std::fs::read_to_string(dir.path().join("answer")).unwrap(), "7secret\n");
    assert_eq!(h.location(), Location::Dir(folder));
    let again = drives::open_connect(&mut h.cx, parent, None);
    assert_eq!(again.root().read(&h.cx).recent(), ["sftp://demo@nas.local/", "smb://old.local/films"]);
}

#[cfg(unix)]
#[test]
fn a_password_typed_for_one_server_never_reaches_another() {
    let dir = tempfile::tempdir().unwrap();
    used_before("sftp://demo@one.local/");
    let mut h = Harness::new(gio(dir.path(), &fixture().join("Pictures")));
    let parent = h.window.id();
    let sheet = drives::open_connect(&mut h.cx, parent, None);
    let entity = sheet.root().clone();
    h.settle();
    entity.update(&mut h.cx, |s, cx| {
        s.set_address("sftp://demo@two.local".into(), cx);
        s.set_password("for two".into(), cx);
    });
    h.cx.run_until_idle();
    nd::test::click(&mut h.cx, sheet.id(), "connect-recent-0");
    entity.update(&mut h.cx, |s, cx| s.drain(WAIT, cx));
    assert!(entity.read(&h.cx).asking().is_some(), "the first server asks for its own password");
    assert!(!dir.path().join("answer").exists());
}
