use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Pixel size from the header alone.
pub(crate) fn image_size(path: &Path) -> Option<(u32, u32)> {
    let is_svg = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg"));
    if is_svg {
        return Some(svg_size(path).unwrap_or((0, 0)));
    }
    let is_heif = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("heic") || e.eq_ignore_ascii_case("heif"));
    if is_heif {
        return heif_size(path);
    }
    let s = imagesize::size(path).ok()?;
    Some((u32::try_from(s.width).ok()?, u32::try_from(s.height).ok()?))
}

/// The most of a HEIF file that is read for its size.
const HEIF_HEAD: u64 = 4 << 20;

// imagesize reads the stored size, which irot has not been applied to.
fn heif_size(path: &Path) -> Option<(u32, u32)> {
    let mut file = fs::File::open(path).ok()?;
    let meta = meta_end(&mut file).filter(|end| *end <= HEIF_HEAD)?;
    // A grid keeps its size in an item, which some writers store after `meta`.
    [meta, HEIF_HEAD].into_iter().find_map(|len| {
        let mut head = Vec::new();
        file.rewind().ok()?;
        file.by_ref().take(len).read_to_end(&mut head).ok()?;
        let info = heic_rs::probe(&head).ok()?;
        Some((info.width, info.height))
    })
}

/// Where the top-level `meta` box ends, found by stepping over box headers.
fn meta_end(file: &mut fs::File) -> Option<u64> {
    let len = file.metadata().ok()?.len();
    let mut at = 0u64;
    while at < HEIF_HEAD {
        let mut head = [0; 8];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut head).ok()?;
        let [a, b, c, d, kind @ ..] = head;
        let size = match u32::from_be_bytes([a, b, c, d]) {
            0 => len - at,
            1 => {
                let mut wide = [0; 8];
                file.read_exact(&mut wide).ok()?;
                u64::from_be_bytes(wide)
            }
            n => u64::from(n),
        };
        let end = at.checked_add(size.max(8))?;
        if &kind == b"meta" {
            return Some(end);
        }
        at = end;
    }
    None
}

fn svg_size(path: &Path) -> Option<(u32, u32)> {
    let mut head = Vec::new();
    fs::File::open(path).ok()?.take(4096).read_to_end(&mut head).ok()?;
    let head = String::from_utf8_lossy(&head);
    let start = head.find("<svg")?;
    let tag = &head[start..head[start..].find('>').map_or(head.len(), |i| start + i)];
    let attr = |name: &str| -> Option<&str> {
        let mut from = 0;
        while let Some(i) = tag[from..].find(name) {
            let at = from + i;
            let rest = &tag[at + name.len()..];
            let boundary = at == 0 || tag.as_bytes()[at - 1].is_ascii_whitespace();
            if boundary && let Some(rest) = rest.trim_start().strip_prefix('=') {
                let rest = rest.trim_start();
                let q = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
                return rest[1..].split(q).next();
            }
            from = at + name.len();
        }
        None
    };
    let px = |v: &str| -> Option<u32> {
        let v = v.trim();
        let num = v.strip_suffix("px").unwrap_or(v);
        num.parse::<f64>().ok().filter(|n| *n > 0.0).map(|n| n.round() as u32)
    };
    if let (Some(w), Some(h)) = (attr("width").and_then(px), attr("height").and_then(px)) {
        return Some((w, h));
    }
    let mut vb = attr("viewBox")?.split([' ', ',']).filter(|s| !s.is_empty()).skip(2);
    Some((px(vb.next()?)?, px(vb.next()?)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn heic_reports_the_probed_size() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "IMG_0001.HEIC", include_bytes!("../tests/fixtures/tiny.heic"));
        assert_eq!(image_size(&p), Some((64, 48)));
    }

    #[test]
    fn heic_size_needs_only_the_boxes_up_to_meta() {
        let dir = tempfile::tempdir().unwrap();
        let whole = include_bytes!("../tests/fixtures/tiny.heic");
        let cut = write(dir.path(), "cut.heic", &whole[..426]);
        assert_eq!(image_size(&cut), Some((64, 48)));

        // A meta box that claims gigabytes is refused before anything is read.
        let mut huge = whole.to_vec();
        huge[36..40].copy_from_slice(&0xF000_0000u32.to_be_bytes());
        let huge = write(dir.path(), "huge.heic", &huge);
        fs::File::options().write(true).open(&huge).unwrap().set_len(8 << 30).unwrap();
        assert_eq!(image_size(&huge), None);

        let endless = write(dir.path(), "endless.heic", &[0; 64]);
        assert_eq!(image_size(&endless), None);
    }

    #[test]
    fn svg_dimensions_from_attributes_or_view_box() {
        let dir = tempfile::tempdir().unwrap();
        let a = write(dir.path(), "a.svg", br#"<?xml version="1.0"?><svg xmlns="x" width="48px" height='32'></svg>"#);
        let b = write(dir.path(), "b.svg", br#"<svg viewBox="0 0 24 12"></svg>"#);
        let c = write(dir.path(), "c.svg", br#"<svg width="100%"></svg>"#);
        assert_eq!(image_size(&a), Some((48, 32)));
        assert_eq!(image_size(&b), Some((24, 12)));
        assert_eq!(image_size(&c), Some((0, 0)));
    }
}
