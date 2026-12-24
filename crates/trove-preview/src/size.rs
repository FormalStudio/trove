use std::fs;
use std::io::Read;
use std::path::Path;

/// Pixel size from the header alone.
pub(crate) fn image_size(path: &Path) -> Option<(u32, u32)> {
    let is_svg = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg"));
    if is_svg {
        return Some(svg_size(path).unwrap_or((0, 0)));
    }
    let is_heif = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("heic") || e.eq_ignore_ascii_case("heif"));
    if is_heif {
        // imagesize reads the stored size, which irot has not been applied to.
        let info = heic_rs::probe(&fs::read(path).ok()?).ok()?;
        return Some((info.width, info.height));
    }
    let s = imagesize::size(path).ok()?;
    Some((u32::try_from(s.width).ok()?, u32::try_from(s.height).ok()?))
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
