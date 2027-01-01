//! Shared fixture plumbing for the integration tests.
//!
//! Two corpora feed the tests:
//!
//! * the **vendored** corpus under `tests/fixtures/` (always present, so
//!   every pixel / structure assertion runs on CI): `corpus/` holds 13
//!   of the 14 staged bundles (all but the 98 KB `single-image-512x512-q60`
//!   photo and its 400 KB oracle), `interop/` the black-box producer
//!   matrix (Apple ImageIO `sips`, `heif-enc`, `magick`) with the
//!   black-box decoder fingerprints in `manifest.tsv`;
//! * the optional **docs superset** (`docs/image/heif/fixtures/` in the
//!   umbrella workspace, or wherever `OXIDEAV_HEIF_FIXTURES` points),
//!   which adds the big bundle when checked out.
//!
//! [`all_bundles`] yields every `(root, bundle)` pair across both.
#![allow(dead_code)]

#[cfg(feature = "registry")]
pub mod cipher;
pub mod png;
pub mod pngw;
#[cfg(feature = "registry")]
pub mod stub;

use std::path::{Path, PathBuf};

/// The bundles of the vendored corpus, in the order the corpus README
/// lists them.
pub const BUNDLES: &[&str] = &[
    "single-image-1x1",
    "single-image-with-thumbnail",
    "still-image-with-alpha",
    "still-image-grid-2x2",
    "still-image-overlay",
    "still-image-with-icc",
    "still-image-with-exif",
    "still-image-with-xmp",
    "multi-image-burst-3",
    "still-monochrome",
    "still-10bit-main10",
    "still-yuv444",
    "image-sequence-3frame",
];

/// Bundles only the docs superset carries.
pub const DOCS_ONLY_BUNDLES: &[&str] = &["single-image-512x512-q60"];

/// The vendored corpus root (always present).
pub fn vendored_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus")
}

/// The vendored interop matrix root (always present).
pub fn interop_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/interop")
}

/// The docs superset root, when checked out.
pub fn docs_root() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("OXIDEAV_HEIF_FIXTURES") {
        let p = PathBuf::from(p);
        if p.is_dir() {
            return Some(p);
        }
    }
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidate = here.join("../../docs/image/heif/fixtures");
    if candidate.is_dir() {
        return Some(candidate);
    }
    None
}

/// The corpus root tests that name a bundle explicitly read from: the
/// vendored corpus. Kept as an `Option` for the historical call shape;
/// it is always `Some`.
pub fn fixture_root() -> Option<PathBuf> {
    Some(vendored_root())
}

/// Every `(root, bundle)` pair: the vendored bundles, then every
/// bundle of the docs superset (when present) so the local run also
/// covers the big photo.
pub fn all_bundles() -> Vec<(PathBuf, &'static str)> {
    let mut v: Vec<(PathBuf, &'static str)> =
        BUNDLES.iter().map(|b| (vendored_root(), *b)).collect();
    if let Some(docs) = docs_root() {
        for b in BUNDLES.iter().chain(DOCS_ONLY_BUNDLES) {
            if docs.join(b).is_dir() {
                v.push((docs.clone(), b));
            }
        }
    }
    v
}

/// `input.heic` bytes of a bundle.
pub fn fixture_bytes(root: &Path, bundle: &str) -> Vec<u8> {
    let dir = root.join(bundle);
    let heic = dir.join("input.heic");
    let heif = dir.join("input.heif");
    let path = if heic.is_file() { heic } else { heif };
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// One event of a `trace.txt`: tag + ordered `key=value` fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceEvent {
    pub tag: String,
    pub fields: Vec<(String, String)>,
}

impl TraceEvent {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn render(&self) -> String {
        let mut s = self.tag.clone();
        for (k, v) in &self.fields {
            s.push('\t');
            s.push_str(k);
            s.push('=');
            s.push_str(v);
        }
        s
    }
}

/// Parse a bundle's `trace.txt`.
pub fn read_trace(root: &Path, bundle: &str) -> Vec<TraceEvent> {
    let path = root.join(bundle).join("trace.txt");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut parts = l.split('\t');
            let tag = parts.next().unwrap_or("").to_string();
            let fields = parts
                .map(|kv| {
                    let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                    (k.to_string(), v.to_string())
                })
                .collect();
            TraceEvent { tag, fields }
        })
        .collect()
}

/// Compare the events of `tags` in both lists, in order, rendering a
/// readable diff on mismatch.
pub fn assert_trace_subset_eq(
    bundle: &str,
    tags: &[&str],
    expected: &[TraceEvent],
    got: &[TraceEvent],
) {
    let exp: Vec<String> = expected
        .iter()
        .filter(|e| tags.contains(&e.tag.as_str()))
        .map(TraceEvent::render)
        .collect();
    let got: Vec<String> = got
        .iter()
        .filter(|e| tags.contains(&e.tag.as_str()))
        .map(TraceEvent::render)
        .collect();
    if exp != got {
        let mut msg = format!("trace mismatch for {bundle} (tags {tags:?})\n--- expected\n");
        for l in &exp {
            msg.push_str(l);
            msg.push('\n');
        }
        msg.push_str("--- got\n");
        for l in &got {
            msg.push_str(l);
            msg.push('\n');
        }
        panic!("{msg}");
    }
}

/// `true` when `bin` runs (`--version` / `-version` / `--help`).
pub fn have_binary(bin: &str) -> bool {
    for flag in ["--version", "-version", "--help"] {
        if let Ok(out) = std::process::Command::new(bin).arg(flag).output()
            && out.status.success()
        {
            return true;
        }
    }
    false
}

/// ImageMagick can be installed without its optional HEIF delegate.
/// Inspect the mode column only, independently for each direction.
pub fn magick_format(listing: &str, ext: &str, writing: bool) -> bool {
    listing.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let Some(format) = fields.next() else {
            return false;
        };
        let format = format.trim_end_matches('*');
        let matches = match ext {
            "heif" | "heic" => matches!(format, "HEIF" | "HEIC"),
            _ => format.eq_ignore_ascii_case(ext),
        };
        matches
            && fields.nth(1).is_some_and(|mode| {
                if writing {
                    mode.as_bytes().get(1) == Some(&b'w')
                } else {
                    mode.starts_with('r')
                }
            })
    })
}

pub fn magick_supports(ext: &str, writing: bool) -> bool {
    static FORMATS: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let listing = FORMATS.get_or_init(|| {
        let out = std::process::Command::new("magick")
            .args(["-list", "format"])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    });
    // If discovery itself failed, keep the original binary probe and
    // let the actual invocation report the problem.
    match listing {
        Some(formats) => magick_format(formats, ext, writing),
        None => have_binary("magick"),
    }
}

pub fn have_reader(bin: &str, ext: &str) -> bool {
    if bin == "magick" {
        magick_supports(ext, false)
    } else {
        have_binary(bin)
    }
}

/// A scratch directory unique to this test process.
pub fn scratch_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("oxideav-heif-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// FNV-1a 64 over `bytes` (the fingerprint used by `interop/manifest.tsv`).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// What Apple ImageIO reports for a file (`tests/common/imageio.swift`,
/// compiled on demand with `swiftc` into the scratch directory): the
/// image count, the first image's pixel size, its Exif-style
/// orientation (1 = none; ImageIO maps `irot` / `imir` onto this and
/// leaves the pixels un-rotated), and whether it decodes. `None` when
/// the Swift toolchain or ImageIO is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageIoReport {
    pub count: usize,
    pub width: u32,
    pub height: u32,
    pub orientation: u8,
    pub decodes: bool,
}

pub fn imageio_report(file: &Path) -> Option<ImageIoReport> {
    use std::sync::OnceLock;
    static PROBE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let probe = PROBE.get_or_init(|| {
        if !have_binary("swiftc") || !have_binary("sips") {
            return None;
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/imageio.swift");
        let out = scratch_dir("imageio-probe").join("imageio");
        let ok = std::process::Command::new("swiftc")
            .args(["-O", "-o"])
            .arg(&out)
            .arg(&src)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        ok.then_some(out)
    });
    let probe = probe.as_ref()?;
    let out = std::process::Command::new(probe).arg(file).output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout);
    let line = line.lines().next()?;
    let field = |k: &str| -> Option<String> {
        line.split_whitespace()
            .find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            .map(str::to_owned)
    };
    Some(ImageIoReport {
        count: field("count")?.parse().ok()?,
        width: field("width").and_then(|v| v.parse().ok()).unwrap_or(0),
        height: field("height").and_then(|v| v.parse().ok()).unwrap_or(0),
        orientation: field("orientation")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        decodes: field("image").map(|v| v != "none").unwrap_or(false),
    })
}

/// The Exif orientation (1..=8) a `clap`-free `irot` / `imir` chain
/// amounts to: the rotation first (`irot` angle × 90° anti-clockwise),
/// then the mirror (`imir` axis 0 = top / bottom, 1 = left / right) —
/// the §6.5.1 order the writer uses.
pub fn exif_orientation_of(irot: u8, imir: Option<u8>) -> u8 {
    // (rotation, mirror) → Exif: rotations alone are 1 / 8 / 3 / 6 for
    // 0° / 90° CCW / 180° / 270° CCW; a vertical mirror (axis 0) after
    // them gives 4 / 5 / 2 / 7, a horizontal one (axis 1) 2 / 7 / 4 / 5.
    let r = irot & 3;
    match imir {
        None => [1, 8, 3, 6][r as usize],
        Some(0) => [4, 5, 2, 7][r as usize],
        Some(_) => [2, 7, 4, 5][r as usize],
    }
}

/// Apply an Exif orientation to an 8/16-bit sample buffer (row-major,
/// `channels` per pixel): the displayed picture. Returns the new size
/// and samples.
pub fn apply_exif_orientation(
    width: u32,
    height: u32,
    channels: usize,
    samples: &[u16],
    orientation: u8,
) -> (u32, u32, Vec<u16>) {
    let (w, h) = (width as i64, height as i64);
    let swaps = matches!(orientation, 5..=8);
    let (ow, oh) = if swaps { (h, w) } else { (w, h) };
    let mut out = vec![0u16; (ow * oh) as usize * channels];
    for y in 0..oh {
        for x in 0..ow {
            // Source coordinates of displayed (x, y).
            let (sx, sy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                8 => (w - 1 - y, x),
                _ => (x, y),
            };
            let si = (sy * w + sx) as usize * channels;
            let di = (y * ow + x) as usize * channels;
            out[di..di + channels].copy_from_slice(&samples[si..si + channels]);
        }
    }
    (ow as u32, oh as u32, out)
}
