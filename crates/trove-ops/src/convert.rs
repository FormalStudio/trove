//! Converting images with the `image` crate and video with the installed ffmpeg. The result goes
//! beside the original, written whole under a temporary name first.

use std::fs::{self, DirBuilder, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use trove_i18n::tr;

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

use crate::archive::find_in_path;
use crate::fsops::rename_noreplace;
use crate::job::{At, Ctx, R, Stop, fail, io_message, name_of};
use crate::names::{exists, free_name, keep_both, split_ext};
use crate::sys::{self, ModeExt};

const JPEG_QUALITY: u8 = 90;
const IMAGES: [&str; 8] = ["png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff"];
const VIDEOS: [&str; 10] = ["mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    /// Lossless.
    Webp,
    Mp4,
    Webm,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Webp => tr!("WebP (lossless)"),
            Self::Mp4 => "MP4",
            Self::Webm => "WebM",
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    fn is_video(self) -> bool {
        matches!(self, Self::Mp4 | Self::Webm)
    }

    /// Whether `path` is of this format already, going by its name.
    fn holds(self, path: &Path) -> bool {
        let ext = extension(path);
        ext == self.ext() || (self == Self::Jpeg && ext == "jpeg")
    }
}

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// What `paths` can all be converted to: empty unless they are all images, or all videos with
/// ffmpeg installed. A format every one of them has already is left out. Searches `PATH`.
pub fn formats(paths: &[PathBuf]) -> Vec<Format> {
    let all = |of: &[&str]| !paths.is_empty() && paths.iter().all(|p| of.contains(&extension(p).as_str()));
    let formats: &[Format] = if all(&IMAGES) {
        &[Format::Png, Format::Jpeg, Format::Webp]
    } else if all(&VIDEOS) && find_in_path("ffmpeg").is_some() {
        &[Format::Mp4, Format::Webm]
    } else {
        &[]
    };
    formats.iter().copied().filter(|f| !paths.iter().all(|p| f.holds(p))).collect()
}

pub(crate) fn convert(ctx: &mut Ctx, paths: &[PathBuf], to: Format) -> R<()> {
    let sources: Vec<(&PathBuf, u64)> =
        paths.iter().filter(|p| !to.holds(p)).map(|p| fs::metadata(p).at(p).map(|m| (p, m.len()))).collect::<R<_>>()?;
    ctx.total_files = sources.len() as u64;
    ctx.total_bytes = sources.iter().map(|(_, size)| size).sum();
    ctx.progress(true);
    for (source, size) in sources {
        ctx.check_cancel()?;
        ctx.set_current(source);
        let Some(dir) = source.parent() else { return fail(tr!("Invalid location")) };
        let name = name_of(source);
        let staging = Staging::in_dir(dir)?;
        // ffmpeg picks the container by the extension, so the temporary name keeps it.
        let tmp = staging.0.join(format!("part.{}", to.ext()));
        let before = ctx.done_bytes;
        if to.is_video() {
            video(ctx, source, &tmp, size)?;
        } else {
            still(source, &tmp, to)?;
        }
        ctx.check_cancel()?;
        // Who can open the original can open the copy. The staging folder is private until here.
        let mode = sys::mode(&fs::metadata(source).at(source)?) & 0o666;
        sys::set_mode(&tmp, mode).at(&tmp)?;
        let name = format!("{}.{}", split_ext(&name, false).0, to.ext());
        let made = place(&tmp, dir, &name, free_name(dir, &name, false))?;
        ctx.made(made);
        ctx.done_bytes = before + size;
        ctx.finish_item();
    }
    Ok(())
}

/// Moves `tmp` into `dir` as `candidate`, or as the next free `name` once something has taken it.
fn place(tmp: &Path, dir: &Path, name: &str, mut candidate: String) -> R<PathBuf> {
    loop {
        let target = dir.join(&candidate);
        match rename_noreplace(tmp, &target) {
            Ok(()) => return Ok(target),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => candidate = keep_both(dir, name, false),
            Err(e) => return Err(e).at(&target),
        }
    }
}

/// A folder of our own to write into, gone with what is left in it. A tool follows a link
/// planted at a temporary name, and making a folder never does.
struct Staging(PathBuf);

impl Staging {
    fn in_dir(dir: &Path) -> R<Self> {
        let path = (0u32..)
            .map(|n| dir.join(format!(".trove-convert-{}-{n}", std::process::id())))
            .find(|p| !exists(p))
            .unwrap_or_else(|| dir.join(".trove-convert"));
        DirBuilder::new().unix_mode(0o700).create(&path).at(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn still(source: &Path, tmp: &Path, to: Format) -> R<()> {
    let failed = |e: image::ImageError| Stop::Failed(format!("{}: {e}", name_of(source)));
    let mut decoder =
        ImageReader::open(source).and_then(|r| r.with_guessed_format()).at(source)?.into_decoder().map_err(failed)?;
    // What `ImageReader::decode` checks and a decoder taken on its own does not.
    let mut limits = Limits::default();
    limits.reserve(decoder.total_bytes()).map_err(failed)?;
    decoder.set_limits(limits).map_err(failed)?;
    // A camera's picture is often stored sideways, with its turn beside it.
    let turn = decoder.orientation().map_err(failed)?;
    let mut picture = DynamicImage::from_decoder(decoder).map_err(failed)?;
    picture.apply_orientation(turn);
    let mut out = BufWriter::new(File::create_new(tmp).at(tmp)?);
    match to {
        Format::Jpeg => on_white(&picture).write_with_encoder(JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)),
        Format::Png => picture.write_to(&mut out, ImageFormat::Png),
        _ => DynamicImage::ImageRgba8(picture.to_rgba8()).write_to(&mut out, ImageFormat::WebP),
    }
    .map_err(failed)?;
    out.flush().at(tmp)
}

/// JPEG has no transparency, and dropping the channel would show what a see-through pixel hides.
fn on_white(picture: &DynamicImage) -> DynamicImage {
    if !picture.color().has_alpha() {
        return DynamicImage::ImageRgb8(picture.to_rgb8());
    }
    let rgba = picture.to_rgba8();
    let flat = image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        image::Rgb([r, g, b].map(|c| ((u32::from(c) * u32::from(a) + 255 * u32::from(255 - a)) / 255) as u8))
    });
    DynamicImage::ImageRgb8(flat)
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The length of `source` in microseconds, when ffprobe can tell.
fn duration(source: &Path) -> Option<u64> {
    let out = Command::new(find_in_path("ffprobe")?)
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(source)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let seconds: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (seconds > 0.).then_some((seconds * 1e6) as u64)
}

fn video(ctx: &mut Ctx, source: &Path, tmp: &Path, size: u64) -> R<()> {
    let Some(ffmpeg) = find_in_path("ffmpeg") else { return fail(tr!("ffmpeg is not installed")) };
    let length = duration(source);
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-nostats", "-progress", "pipe:1", "-i"]).arg(source);
    if tmp.extension().is_some_and(|e| e == "mp4") {
        // Players expect 4:2:0, which needs even sides.
        cmd.args(["-pix_fmt", "yuv420p", "-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2", "-movflags", "+faststart"]);
    }
    cmd.arg(tmp).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = Running(cmd.spawn().map_err(|e| Stop::Failed(io_message(&e)))?);
    let (Some(stdout), Some(mut stderr)) = (child.0.stdout.take(), child.0.stderr.take()) else {
        return fail(tr!("Cannot follow ffmpeg"));
    };
    let (tx, rx) = flume::unbounded();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(at) = line.strip_prefix("out_time_us=").and_then(|v| v.parse::<u64>().ok())
                && tx.send(at).is_err()
            {
                break;
            }
        }
    });
    let errors = std::thread::spawn(move || {
        let mut first = Vec::new();
        let _ = stderr.by_ref().take(4096).read_to_end(&mut first);
        let _ = io::copy(&mut stderr, &mut io::sink());
        String::from_utf8_lossy(&first).into_owned()
    });
    let before = ctx.done_bytes;
    let status = loop {
        ctx.check_cancel()?;
        if let Some(status) = child.0.try_wait().map_err(|e| Stop::Failed(io_message(&e)))? {
            break status;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(at) => {
                if let Some(length) = length {
                    ctx.done_bytes = before + (size as f64 * (at as f64 / length as f64).min(1.)) as u64;
                    ctx.progress(false);
                }
            }
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    if status.success() {
        return Ok(());
    }
    let said = errors.join().unwrap_or_default();
    let why = said.lines().last().unwrap_or(tr!("ffmpeg failed"));
    fail(format!("{}: {why}", name_of(source)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_formats_every_file_can_go_to_are_offered() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(formats(&paths(&["a.JPG", "b.jpeg"])), [Format::Png, Format::Webp]);
        assert_eq!(formats(&paths(&["a.png", "b.jpg"])), [Format::Png, Format::Jpeg, Format::Webp]);
        assert!(formats(&paths(&["a.png", "b.txt"])).is_empty());
        assert!(formats(&paths(&["a.png", "b.mp4"])).is_empty());
    }

    #[test]
    fn a_name_taken_while_encoding_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, taken) = (dir.path().join("part.png"), dir.path().join("a.png"));
        fs::write(&tmp, "converted").unwrap();
        fs::write(&taken, "theirs").unwrap();
        // The name was free when it was picked.
        let made = place(&tmp, dir.path(), "a.png", "a.png".into()).unwrap();
        assert_eq!(made, dir.path().join("a 2.png"));
        assert_eq!(fs::read_to_string(&taken).unwrap(), "theirs");
        assert_eq!(fs::read_to_string(&made).unwrap(), "converted");
    }

    fn run(source: &Path, to: Format) -> Vec<PathBuf> {
        let (events, _rx) = flume::unbounded();
        let mut ctx = Ctx::new(
            crate::JobId(1),
            events,
            flume::unbounded().1,
            std::sync::Arc::default(),
            std::sync::Arc::new(crate::TrashConfig::from_env()),
        );
        convert(&mut ctx, &[source.to_owned()], to).unwrap();
        ctx.created
    }

    #[cfg(unix)]
    #[test]
    fn a_private_picture_stays_private() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        DynamicImage::new_rgb8(4, 4).save(&source).unwrap();
        for mode in [0o600, 0o640] {
            sys::set_mode(&source, mode).unwrap();
            let made = run(&source, Format::Jpeg);
            assert_eq!(sys::mode(&fs::metadata(&made[0]).unwrap()) & 0o777, mode);
        }
    }

    #[test]
    fn a_video_converts_where_ffmpeg_is_installed() {
        let Some(ffmpeg) = find_in_path("ffmpeg") else {
            return eprintln!("ffmpeg is not installed, so video conversion went untested");
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mkv");
        let made = Command::new(ffmpeg)
            .args(["-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=1:size=65x49:rate=10"])
            .arg(&source)
            .status()
            .unwrap();
        assert!(made.success());
        let created = run(&source, Format::Mp4);
        assert_eq!(created, [dir.path().join("clip.mp4")]);
        assert!(fs::metadata(&created[0]).unwrap().len() > 0);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2, "no temporary file is left");
    }
}
