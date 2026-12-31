//! Quick Look renders HTML on request. The system WebKitGTK helper never owns a
//! visible window. Its paginated result uses the same reader and zoom as PDFs.
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use trove_i18n::tr;

use nd::preview::{Content, Data, Item, ItemAction};

pub const TOGGLE: &str = "html-toggle";

pub fn supports(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["htm", "html", "xhtml"].iter().any(|ext| e.eq_ignore_ascii_case(ext)))
}

#[derive(Default)]
pub enum Mode {
    #[default]
    Source,
    Loading(Arc<()>),
    Unavailable,
    Rendered(Data),
    Failed,
}

impl Mode {
    pub fn action(&self) -> ItemAction {
        ItemAction::new(
            TOGGLE,
            match self {
                Self::Source => tr!("Rendered"),
                Self::Unavailable => tr!("WebKitGTK Required"),
                Self::Loading(_) => tr!("Cancel Rendering"),
                Self::Rendered(_) => tr!("Source"),
                Self::Failed => tr!("Retry Rendering"),
            },
        )
        .any_state()
    }

    pub fn apply(&self, item: &mut Item) {
        if let Self::Rendered(data) = self {
            item.mime = "application/pdf".into();
            item.content = Content::Ready(data.clone());
        }
    }
}

pub fn render(path: &Path, active: std::sync::Weak<()>) -> Mode {
    run(path, active).unwrap_or(Mode::Failed)
}

fn run(path: &Path, active: std::sync::Weak<()>) -> Option<Mode> {
    use std::time::Duration;
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    if active.strong_count() == 0 {
        return None;
    }
    let dir = tempfile::tempdir().ok()?;
    let output = dir.path().join("preview.pdf");
    let mut child = match Command::new("/usr/bin/python3")
        .args(["-I", "-c", include_str!("html.py")])
        .arg(path)
        .arg(&output)
        .env("LC_ALL", "C.UTF-8")
        .env("LANGUAGE", "C")
        .env("GTK_PRINT_BACKENDS", "file")
        .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Mode::Unavailable),
        Err(_) => return None,
    };
    // nd-allow(clock-in-ui): only called on the rendering worker.
    let start = std::time::Instant::now();
    let status = loop {
        if let Ok(status) = child.try_wait() {
            if let Some(status) = status {
                break status;
            }
            if active.strong_count() != 0 && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    if status.code() == Some(78) {
        return Some(Mode::Unavailable);
    }
    if !status.success() || std::fs::metadata(&output).ok()?.len() > 32 << 20 {
        return None;
    }
    let bytes = std::fs::read(output).ok()?;
    bytes.starts_with(b"%PDF-").then(|| {
        Mode::Rendered(Data::Bytes {
            key: format!("trove-html-{}", SERIAL.fetch_add(1, Ordering::Relaxed)),
            bytes: Arc::from(bytes),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_preview_keeps_the_file_identity_and_cancels_when_replaced() {
        let path = Path::new("example.HTML");
        assert!(supports(path) && supports(Path::new("a.htm")));
        assert!(!supports(Path::new("example.html.txt")));
        let mut item = Item::file(path);
        let id = item.id.clone();
        let data = Data::Bytes { key: "sample".into(), bytes: Arc::from(&b"%PDF-"[..]) };
        let rendered = Mode::Rendered(data);
        rendered.apply(&mut item);
        assert_eq!(item.id, id);
        assert_eq!(item.mime, "application/pdf");
        assert_eq!(rendered.action().label, "Source");
        assert_eq!(Mode::Source.action().label, "Rendered");
        let token = Arc::new(());
        let active = Arc::downgrade(&token);
        let mode = Mode::Loading(token);
        drop(mode);
        assert!(run(path, active).is_none());
    }
}
