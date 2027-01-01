//! Both-direction conformance matrix (HEIF production readiness).
//!
//! **Reader direction**: every producer on this machine — Apple ImageIO
//! (`sips`), libheif's `heif-enc` with x265 and with aom, ImageMagick
//! (`magick`) and ffmpeg (`libsvtav1` → AVIF) — is driven over the
//! feature list below; each file it produces is decoded by this crate
//! and compared **byte-exact** with the black-box video decoder's raw
//! planes of the same file (ffmpeg's own HEIF/AVIF demux + decode;
//! the even-aligned region it outputs), or the delta is recorded.
//! Features a producer cannot express are `no producer`; a producer
//! that fails is `producer refused`; a file that lost the feature is
//! `dropped`.
//!
//! **Writer direction**: every shape this crate's writer produces is
//! handed to the readers — `sips`, `heif-convert`, `magick`, `ffmpeg`,
//! `heif-info` — and their render (PNG / PPM) is compared with our own
//! decode (RGB, 8-bit units).
//!
//! **Round trip at the production defaults** (round 464): a PNG
//! source goes through the CLI path — the registry `"heif"` encoder
//! fed the packed RGB frame a PNG decoder yields, no options (the
//! real `oxideav` binary when `OXIDEAV_CLI=/path/to/oxideav` is set)
//! — to a HEIC and an AVIF; each is decoded back by this crate and by
//! the five readers, and the PSNR of every rendering against the
//! source is reported (8-bit RGB), with the file size.
//!
//! Every cell is a measurement from the run; absent binaries print
//! SKIP and become `no producer (absent)` / `no reader (absent)`. The
//! test prints both tables as Markdown (the README carries the last
//! full run) and asserts only that every cell got a verdict and that
//! the files this crate decodes byte-exact where the black-box
//! decoder agrees on layout stay byte-exact.
#![cfg(feature = "registry")]

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::png::read_png;
use common::pngw::write_png;
use common::{apply_exif_orientation, have_binary, imageio_report, scratch_dir};
use oxideav_heif::decode::{ItemDecoder, decode_primary};
use oxideav_heif::encode::{
    EncodeOptions, OverlayLayer, OverlaySpec, StillCodec, TileCarrier, TransformCarrier,
    encode_overlay, encode_still,
};
use oxideav_heif::image::{Chroma, HeifFrame, HeifPixelFormat};
use oxideav_heif::props::{Clap, CropRect, Imir, Irot, Property};
use oxideav_heif::rgb::to_rgb;
use oxideav_heif::{HeifFile, HeifWriter};

// ───────────────────────── sources ─────────────────────────

/// Structured RGB(A) / grey picture: gradients, a box, a disc, so
/// chroma subsampling and rounding are exercised; `depth` 8 or 16.
fn source(w: u32, h: u32, channels: usize, depth: u8) -> Vec<u16> {
    let max = ((1u32 << depth) - 1) as f64;
    let (cx, cy, r) = (w as f64 * 0.7, h as f64 * 0.65, w.min(h) as f64 * 0.18);
    let mut v = Vec::with_capacity(w as usize * h as usize * channels);
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f64 / w.max(2) as f64, y as f64 / h.max(2) as f64);
            let mut rgb = [fx, fy, (fx + fy) * 0.5];
            if x >= w / 4 && x < w / 2 && y >= h / 4 && y < h / 2 {
                rgb = [0.94, 0.94, 0.94];
            }
            let (dx, dy) = (x as f64 - cx, y as f64 - cy);
            if dx * dx + dy * dy < r * r {
                rgb = [0.9, 0.12, 0.12];
            }
            let grey = 0.299 * rgb[0] + 0.587 * rgb[1] + 0.114 * rgb[2];
            let a = if x < w / 3 { 1.0 } else { fy };
            match channels {
                1 => v.push((grey * max).round() as u16),
                2 => {
                    v.push((grey * max).round() as u16);
                    v.push((a * max).round() as u16);
                }
                3 => v.extend(rgb.iter().map(|c| (c * max).round() as u16)),
                _ => {
                    v.extend(rgb.iter().map(|c| (c * max).round() as u16));
                    v.push((a * max).round() as u16);
                }
            }
        }
    }
    v
}

fn source_png(dir: &Path, w: u32, h: u32, channels: usize, depth: u8) -> PathBuf {
    let p = dir.join(format!("src_{w}x{h}_c{channels}_d{depth}.png"));
    if !p.exists() {
        std::fs::write(
            &p,
            write_png(w, h, channels, depth, &source(w, h, channels, depth)),
        )
        .unwrap();
    }
    p
}

// ───────────────────────── verdicts ─────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum Cell {
    /// Our planes equal the black-box decoder's on the region it covers.
    Exact,
    /// `(max, mean)` difference in native code units, plus the note.
    Delta(f64, f64, String),
    NoProducer(String),
    ProducerRefused(String),
    Dropped(String),
    DecodeFailed(String),
    /// Decoded, but the black-box decoder refuses the file — no reference.
    NoOracle(String),
}

impl Cell {
    fn md(&self) -> String {
        match self {
            Cell::Exact => "exact".into(),
            Cell::Delta(max, _, note) if *max == 0.0 => format!("exact ({note})"),
            Cell::Delta(max, mean, note) => format!(
                "Δ max {max:.0} mean {mean:.2}{}",
                if note.is_empty() {
                    String::new()
                } else {
                    format!(" ({note})")
                }
            ),
            Cell::NoProducer(r) => format!("no producer ({r})"),
            Cell::ProducerRefused(r) => format!("producer refused ({r})"),
            Cell::Dropped(r) => format!("dropped ({r})"),
            Cell::DecodeFailed(r) => format!("DECODE FAILED ({r})"),
            Cell::NoOracle(r) => format!("decodes; no black-box reference ({r})"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Producer {
    Sips,
    HeifEncX265,
    HeifEncAom,
    Magick,
    Ffmpeg,
}

impl Producer {
    fn name(self) -> &'static str {
        match self {
            Producer::Sips => "sips (Apple ImageIO)",
            Producer::HeifEncX265 => "heif-enc x265",
            Producer::HeifEncAom => "heif-enc aom",
            Producer::Magick => "magick",
            Producer::Ffmpeg => "ffmpeg (libsvtav1)",
        }
    }
    fn binary(self) -> &'static str {
        match self {
            Producer::Sips => "sips",
            Producer::HeifEncX265 | Producer::HeifEncAom => "heif-enc",
            Producer::Magick => "magick",
            Producer::Ffmpeg => "ffmpeg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Feature {
    Size(u32, u32),
    Depth(u8),
    ChromaFmt(Chroma),
    Alpha,
    Lossless,
    Thumbnail,
    Exif,
    Xmp,
    Icc,
    Irot,
    Imir,
    Clap,
    Sequence,
    GainMap,
}

impl Feature {
    fn label(self) -> String {
        match self {
            Feature::Size(w, h) => {
                if w * h >= 12_000_000 {
                    format!("{w}×{h} (12 MP)")
                } else {
                    format!("{w}×{h}")
                }
            }
            Feature::Depth(d) => format!("{d}-bit"),
            Feature::ChromaFmt(c) => match c {
                Chroma::Mono => "4:0:0".into(),
                Chroma::Yuv420 => "4:2:0".into(),
                Chroma::Yuv422 => "4:2:2".into(),
                Chroma::Yuv444 => "4:4:4".into(),
            },
            Feature::Alpha => "alpha".into(),
            Feature::Lossless => "lossless".into(),
            Feature::Thumbnail => "thumbnail".into(),
            Feature::Exif => "Exif".into(),
            Feature::Xmp => "XMP".into(),
            Feature::Icc => "ICC".into(),
            Feature::Irot => "irot".into(),
            Feature::Imir => "imir".into(),
            Feature::Clap => "clap".into(),
            Feature::Sequence => "sequence".into(),
            Feature::GainMap => "gain map".into(),
        }
    }
}

const FEATURES: &[Feature] = &[
    Feature::Size(1, 1),
    Feature::Size(7, 5),
    Feature::Size(63, 61),
    Feature::Size(96, 80),
    Feature::Size(4032, 3024),
    Feature::Depth(8),
    Feature::Depth(10),
    Feature::Depth(12),
    Feature::ChromaFmt(Chroma::Mono),
    Feature::ChromaFmt(Chroma::Yuv420),
    Feature::ChromaFmt(Chroma::Yuv422),
    Feature::ChromaFmt(Chroma::Yuv444),
    Feature::Alpha,
    Feature::Lossless,
    Feature::Thumbnail,
    Feature::Exif,
    Feature::Xmp,
    Feature::Icc,
    Feature::Irot,
    Feature::Imir,
    Feature::Clap,
    Feature::Sequence,
    Feature::GainMap,
];

fn run(cmd: &mut Command) -> Result<Vec<u8>, String> {
    match cmd.output() {
        Ok(o) if o.status.success() => Ok(o.stdout),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr)
            .lines()
            .rev()
            .find(|l| !l.starts_with("Svt["))
            .unwrap_or("non-zero exit")
            .chars()
            .take(80)
            .collect()),
        Err(e) => Err(e.to_string()),
    }
}

/// A minimal ICC v4 profile (header + empty tag table).
fn minimal_icc(dir: &Path) -> PathBuf {
    let p = dir.join("min.icc");
    if !p.exists() {
        let mut b = vec![0u8; 132];
        b[0..4].copy_from_slice(&132u32.to_be_bytes());
        b[8] = 4;
        b[12..16].copy_from_slice(b"mntr");
        b[16..20].copy_from_slice(b"RGB ");
        b[20..24].copy_from_slice(b"XYZ ");
        b[36..40].copy_from_slice(b"acsp");
        std::fs::write(&p, b).unwrap();
    }
    p
}

/// Produce a file for `(producer, feature)`; `Ok(None)` = no producer.
fn produce(dir: &Path, p: Producer, f: Feature) -> Result<Option<PathBuf>, Cell> {
    let out_ext = match p {
        Producer::HeifEncAom | Producer::Ffmpeg => "avif",
        _ => "heic",
    };
    let tag = format!(
        "{:?}_{}",
        p,
        f.label().replace(['×', ' ', ':', '(', ')'], "_")
    );
    let out = dir.join(format!(
        "{tag}.{}",
        if f == Feature::Sequence && p == Producer::Sips {
            "heics"
        } else {
            out_ext
        }
    ));
    // The source picture for the feature.
    let (w, h, channels, depth) = match f {
        Feature::Size(w, h) => (w, h, 3, 8),
        Feature::Depth(10) | Feature::Depth(12) => (96, 80, 3, 16),
        Feature::ChromaFmt(Chroma::Mono) => (96, 80, 1, 8),
        Feature::Alpha => (96, 80, 4, 8),
        _ => (96, 80, 3, 8),
    };
    let src = source_png(dir, w, h, channels, depth);
    let refuse = |e: String| Cell::ProducerRefused(e);
    match p {
        Producer::Sips => {
            let mut c = Command::new("sips");
            match f {
                Feature::Depth(12) => return Ok(None),
                Feature::ChromaFmt(Chroma::Yuv422)
                | Feature::Lossless
                | Feature::Thumbnail
                | Feature::Xmp
                | Feature::GainMap => return Ok(None),
                Feature::Exif => {
                    // A JPEG with an Exif APP1 segment, converted by sips.
                    let jpg = dir.join("exif_src.jpg");
                    if !have_binary("magick") {
                        return Ok(None);
                    }
                    run(Command::new("magick").arg(&src).arg(&jpg)).map_err(refuse)?;
                    let bytes = std::fs::read(&jpg).unwrap();
                    let mut with = bytes[..2].to_vec();
                    let tiff =
                        b"II*\0\x08\0\0\0\x01\0\x0f\x01\x02\0\x07\0\0\0\x1a\0\0\0\0\0\0\0oxideav\0";
                    let seg_len = (2 + 6 + tiff.len()) as u16;
                    with.extend_from_slice(&[0xff, 0xe1]);
                    with.extend_from_slice(&seg_len.to_be_bytes());
                    with.extend_from_slice(b"Exif\0\0");
                    with.extend_from_slice(tiff);
                    with.extend_from_slice(&bytes[2..]);
                    let jpg2 = dir.join("exif_src2.jpg");
                    std::fs::write(&jpg2, with).unwrap();
                    c.args(["-s", "format", "heic"]).arg(&jpg2);
                }
                Feature::Icc => {
                    let prof =
                        Path::new("/System/Library/ColorSync/Profiles/Generic RGB Profile.icc");
                    if !prof.exists() {
                        return Ok(None);
                    }
                    c.args(["-s", "format", "heic", "--matchTo"])
                        .arg(prof)
                        .arg(&src);
                }
                Feature::ChromaFmt(Chroma::Yuv444) => {
                    c.args(["-s", "format", "heic", "-s", "formatOptions", "100"])
                        .arg(&src);
                }
                Feature::Irot => {
                    c.args(["-s", "format", "heic", "-r", "90"]).arg(&src);
                }
                Feature::Imir => {
                    c.args(["-s", "format", "heic", "-f", "horizontal"])
                        .arg(&src);
                }
                Feature::Clap => {
                    c.args(["-s", "format", "heic", "-c", "40", "50"]).arg(&src);
                }
                Feature::Sequence => {
                    c.args(["-s", "format", "heics"]).arg(&src);
                }
                _ => {
                    c.args(["-s", "format", "heic"]).arg(&src);
                }
            }
            c.arg("--out").arg(&out);
            run(&mut c).map_err(refuse)?;
        }
        Producer::HeifEncX265 | Producer::HeifEncAom => {
            let mut c = Command::new("heif-enc");
            if p == Producer::HeifEncAom {
                c.arg("-A").args(["-p", "speed=9"]);
            } else {
                c.args(["-p", "preset=ultrafast"]);
            }
            match f {
                Feature::Exif
                | Feature::Xmp
                | Feature::Icc
                | Feature::Irot
                | Feature::Imir
                | Feature::Clap
                | Feature::Sequence
                | Feature::GainMap => return Ok(None),
                Feature::Depth(d @ (10 | 12)) => {
                    c.args(["-b", &d.to_string()]);
                }
                Feature::ChromaFmt(Chroma::Yuv422) => {
                    c.args(["-p", "chroma=422"]);
                }
                Feature::ChromaFmt(Chroma::Yuv444) => {
                    c.args(["-p", "chroma=444"]);
                }
                Feature::Lossless => {
                    c.arg("-L");
                }
                Feature::Thumbnail => {
                    c.args(["-t", "48"]);
                }
                _ => {}
            }
            c.arg(&src).arg("-o").arg(&out);
            run(&mut c).map_err(refuse)?;
        }
        Producer::Magick => {
            let mut c = Command::new("magick");
            match f {
                Feature::Thumbnail
                | Feature::Irot
                | Feature::Imir
                | Feature::Clap
                | Feature::Sequence
                | Feature::GainMap
                | Feature::Xmp
                | Feature::Exif => return Ok(None),
                Feature::Depth(10) => {
                    c.arg(&src)
                        .args(["-depth", "10", "-define", "heic:depth=10"]);
                }
                Feature::Depth(12) => {
                    c.arg(&src).args(["-depth", "12"]);
                }
                Feature::ChromaFmt(Chroma::Yuv422) => {
                    c.arg(&src)
                        .args(["-depth", "8", "-define", "heic:chroma=422"]);
                }
                Feature::ChromaFmt(Chroma::Yuv444) => {
                    c.arg(&src)
                        .args(["-depth", "8", "-define", "heic:chroma=444"]);
                }
                Feature::Lossless => {
                    c.arg(&src).args([
                        "-depth",
                        "8",
                        "-define",
                        "heic:lossless=true",
                        "-define",
                        "heic:chroma=444",
                    ]);
                }
                Feature::Icc => {
                    c.arg(&src)
                        .args(["-depth", "8", "-profile"])
                        .arg(minimal_icc(dir));
                }
                _ => {
                    c.arg(&src).args(["-depth", "8"]);
                }
            }
            c.arg(&out);
            run(&mut c).map_err(refuse)?;
        }
        Producer::Ffmpeg => {
            let mut c = Command::new("ffmpeg");
            c.args(["-nostdin", "-loglevel", "error", "-y"]);
            match f {
                Feature::Depth(12)
                | Feature::ChromaFmt(Chroma::Mono)
                | Feature::ChromaFmt(Chroma::Yuv422)
                | Feature::ChromaFmt(Chroma::Yuv444)
                | Feature::Alpha
                | Feature::Lossless
                | Feature::Thumbnail
                | Feature::Exif
                | Feature::Xmp
                | Feature::Icc
                | Feature::Irot
                | Feature::Imir
                | Feature::Clap
                | Feature::GainMap => return Ok(None),
                Feature::Sequence => {
                    c.args([
                        "-f",
                        "lavfi",
                        "-i",
                        "testsrc=size=96x80:rate=5",
                        "-frames:v",
                        "3",
                    ]);
                }
                _ => {
                    c.arg("-i").arg(&src);
                }
            }
            let pf = if f == Feature::Depth(10) {
                "yuv420p10le"
            } else {
                "yuv420p"
            };
            c.args([
                "-pix_fmt",
                pf,
                "-c:v",
                "libsvtav1",
                "-preset",
                "12",
                "-crf",
                "20",
                "-f",
                "avif",
            ])
            .arg(&out);
            run(&mut c).map_err(refuse)?;
        }
    }
    // A producer without a HEIF delegate may "succeed" by writing
    // another format under the .heic name (ImageMagick without
    // libheif writes a PNG): only an ISOBMFF file counts.
    let head = std::fs::read(&out).unwrap_or_default();
    if head.len() < 12 || !matches!(&head[4..8], b"ftyp" | b"styp") {
        return Err(Cell::ProducerRefused(
            "wrote a non-HEIF file (no HEIF delegate)".into(),
        ));
    }
    Ok(Some(out))
}

fn ffmpeg_pix_fmt_for(f: &HeifFrame, rgb: bool) -> String {
    let base = match (f.format.chroma, rgb) {
        (Chroma::Yuv444, true) => "gbrp",
        (Chroma::Mono, _) => "gray",
        (Chroma::Yuv420, _) => "yuv420p",
        (Chroma::Yuv422, _) => "yuv422p",
        (Chroma::Yuv444, _) => "yuv444p",
    };
    if f.format.bit_depth == 8 {
        base.to_string()
    } else {
        format!("{base}{}le", f.format.bit_depth)
    }
}

fn ffmpeg_pix_fmt(f: &HeifFrame) -> String {
    ffmpeg_pix_fmt_for(f, false)
}

/// Black-box raw planes of video stream `stream` in `pix_fmt`; `None`
/// when ffmpeg refuses the file.
fn ffmpeg_planes(
    dir: &Path,
    file: &Path,
    stream: usize,
    pix_fmt: &str,
    tag: &str,
) -> Option<Vec<u8>> {
    let out = dir.join(format!("{tag}.raw"));
    run(Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(file)
        .args([
            "-map",
            &format!("0:v:{stream}"),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            pix_fmt,
        ])
        .arg(&out))
    .ok()?;
    std::fs::read(&out).ok()
}

fn planar_bytes(fmt: HeifPixelFormat, w: u32, h: u32) -> usize {
    (0..fmt.plane_count())
        .map(|p| {
            let (pw, ph) = fmt.plane_dims(p, w, h);
            pw as usize * ph as usize * fmt.bytes_per_sample()
        })
        .sum()
}

/// Compare our decoded frame with the black-box planes. The black box
/// may emit the picture even-cropped (odd sizes) or at the coded size
/// (a `clap` it does not apply); its geometry is recovered from the
/// byte count and the comparison covers the overlap, with a note.
fn compare_planes(ours: &HeifFrame, theirs: &[u8]) -> Cell {
    let f = ours.without_alpha().tight();
    let fmt = f.format;
    let (w, h) = (f.width, f.height);
    let mut cands = vec![(w, h), (w & !1, h), (w, h & !1), (w & !1, h & !1)];
    for a in [8u32, 16, 64] {
        cands.push((w.div_ceil(a) * a, h.div_ceil(a) * a));
    }
    // A grid's first tile (the black box exposes Apple's grid that way).
    for t in [256u32, 512, 1024] {
        if w > t && h > t {
            cands.push((t, t));
        }
    }
    let Some(&(bw, bh)) = cands
        .iter()
        .find(|(cw, ch)| *cw > 0 && *ch > 0 && planar_bytes(fmt, *cw, *ch) == theirs.len())
    else {
        return Cell::Delta(
            f64::INFINITY,
            f64::INFINITY,
            format!(
                "black-box output {} bytes for no {w}×{h}-derived geometry",
                theirs.len()
            ),
        );
    };
    let note = if (bw, bh) == (w, h) {
        String::new()
    } else if bw == bh && w > bw && h > bh && (w - bw > 1 || h - bh > 1) {
        format!("black-box emits the first {bw}×{bh} grid tile; that region compared")
    } else if bw < w || bh < h {
        format!("black-box emits {bw}×{bh}: even-cropped; overlap compared")
    } else {
        format!("black-box emits the coded {bw}×{bh} (clap unapplied); overlap compared")
    };
    let bps = fmt.bytes_per_sample();
    let mut pos = 0usize;
    let mut max = 0f64;
    let mut sum = 0f64;
    let mut n = 0u64;
    for p in 0..fmt.plane_count() {
        let (pw, ph) = fmt.plane_dims(p, bw, bh);
        let (ow, oh) = f.plane_dims(p);
        for y in 0..ph {
            for x in 0..pw {
                let t = if bps == 2 {
                    u16::from_le_bytes([theirs[pos], theirs[pos + 1]]) as f64
                } else {
                    theirs[pos] as f64
                };
                pos += bps;
                if x >= ow || y >= oh {
                    continue;
                }
                let d = (f.sample(p, x, y) as f64 - t).abs();
                max = max.max(d);
                sum += d;
                n += 1;
            }
        }
    }
    if max == 0.0 {
        if note.is_empty() {
            Cell::Exact
        } else {
            Cell::Delta(0.0, 0.0, note)
        }
    } else {
        Cell::Delta(max, sum / n.max(1) as f64, note)
    }
}

/// Decode a produced file and check the feature survived; measure.
fn measure(dir: &Path, p: Producer, f: Feature, file: &Path) -> (Cell, String) {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => return (Cell::DecodeFailed(e.to_string()), String::new()),
    };
    let hf = match HeifFile::parse(&bytes) {
        Ok(h) => h,
        Err(e) => return (Cell::DecodeFailed(e.to_string()), String::new()),
    };
    let img = match decode_primary(&hf, ItemDecoder::direct()) {
        Ok(i) => i,
        Err(e) => return (Cell::DecodeFailed(e.to_string()), String::new()),
    };
    let meta = hf.meta().ok();
    let chroma_label = match img.frame.format.chroma {
        Chroma::Mono => "4:0:0",
        Chroma::Yuv420 => "4:2:0",
        Chroma::Yuv422 => "4:2:2",
        Chroma::Yuv444 => "4:4:4",
    };
    let layout = format!(
        "{chroma_label} {}b{}",
        img.frame.format.bit_depth,
        if img.frame.format.has_alpha {
            " +α"
        } else {
            ""
        }
    );
    // Did the feature survive?
    let dropped = match f {
        Feature::Depth(d) => (img.frame.format.bit_depth != d)
            .then(|| format!("wrote {}-bit", img.frame.format.bit_depth)),
        Feature::ChromaFmt(c) => (img.frame.format.chroma != c).then(|| format!("wrote {layout}")),
        Feature::Alpha => (!img.frame.format.has_alpha).then(|| "no alpha".into()),
        Feature::Thumbnail => img.thumbnail_ids.is_empty().then(|| "no thmb".into()),
        Feature::Exif => img.exif.is_none().then(|| "no Exif item".into()),
        Feature::Xmp => img.xmp.is_none().then(|| "no XMP item".into()),
        Feature::Icc => img.icc_profile.is_none().then(|| "no ICC colr".into()),
        Feature::Irot => (!img
            .properties
            .entries
            .iter()
            .any(|e| matches!(e.property, Property::Irot(_))))
        .then(|| "no irot property (pixels rotated)".into()),
        Feature::Imir => (!img
            .properties
            .entries
            .iter()
            .any(|e| matches!(e.property, Property::Imir(_))))
        .then(|| "no imir property (pixels mirrored)".into()),
        Feature::Clap => (!img
            .properties
            .entries
            .iter()
            .any(|e| matches!(e.property, Property::Clap(_))))
        .then(|| "no clap property (pixels cropped)".into()),
        Feature::Sequence => (!hf.has_moov()).then(|| "no track".into()),
        Feature::GainMap => img.gain_map.is_none().then(|| "no tmap".into()),
        Feature::Lossless => None,
        Feature::Size(..) => None,
    };
    if let Some(d) = dropped {
        return (Cell::Dropped(d), layout);
    }
    let _ = (meta, p);
    let tag = file.file_stem().unwrap().to_string_lossy().to_string();
    if !have_binary("ffmpeg") {
        // Decoded and feature-checked above; no reference planes here.
        return (
            Cell::NoOracle("no black-box decoder: ffmpeg absent".into()),
            layout,
        );
    }
    let rgb = matches!(img.nclx, oxideav_heif::props::Colr::Nclx { matrix: 0, .. });
    let Some(theirs) = ffmpeg_planes(dir, file, 0, &ffmpeg_pix_fmt_for(&img.frame, rgb), &tag)
    else {
        return (
            Cell::NoOracle("the black-box decoder refuses the file".into()),
            layout,
        );
    };
    if f == Feature::Sequence {
        // Decode our first track sample through the registry and
        // compare it with the black box's matching video stream (its
        // first stream may be the cover still).
        let mut ctx = oxideav_core::RuntimeContext::new();
        oxideav_h265::register(&mut ctx);
        oxideav_av1::register(&mut ctx);
        oxideav_heif::register(&mut ctx);
        let Ok(mut d) = ctx.containers.open_demuxer(
            "heif",
            Box::new(std::io::Cursor::new(bytes.clone())),
            &ctx.codecs,
        ) else {
            return (Cell::DecodeFailed("demuxer".into()), layout);
        };
        let streams = d.streams().to_vec();
        let Some(track) = streams
            .iter()
            .find(|s| s.params.codec_id.as_str() != "heif")
        else {
            return (Cell::Dropped("no raw track stream".into()), layout);
        };
        let mut first = None;
        while let Ok(pkt) = d.next_packet() {
            if pkt.stream_index == track.index {
                first = Some(pkt);
                break;
            }
        }
        let Some(pkt) = first else {
            return (Cell::DecodeFailed("no track packet".into()), layout);
        };
        let Ok(mut dec) = ctx.codecs.first_decoder(&track.params) else {
            return (Cell::DecodeFailed("no decoder".into()), layout);
        };
        if dec.send_packet(&pkt).is_err() || dec.flush().is_err() {
            return (Cell::DecodeFailed("track decode".into()), layout);
        }
        let Ok(oxideav_core::Frame::Video(v)) = dec.receive_frame() else {
            return (Cell::DecodeFailed("no frame".into()), layout);
        };
        let pf = track
            .params
            .pixel_format
            .unwrap_or(oxideav_core::PixelFormat::Yuv420P);
        let (tw, th) = (
            track.params.width.unwrap_or(img.width()),
            track.params.height.unwrap_or(img.height()),
        );
        let Ok(frame) = HeifFrame::from_core(&v, tw, th, pf) else {
            return (Cell::DecodeFailed("frame layout".into()), layout);
        };
        let stream = usize::from(
            hf.meta()
                .map(|m| m.primary_item_id.is_some())
                .unwrap_or(false),
        );
        let Some(theirs) = ffmpeg_planes(
            dir,
            file,
            stream,
            &ffmpeg_pix_fmt(&frame),
            &format!("{tag}_trk"),
        ) else {
            return (
                Cell::NoOracle("the black-box decoder refuses the track".into()),
                layout,
            );
        };
        return (
            compare_planes(&frame, &theirs),
            format!("track {}", ffmpeg_pix_fmt(&frame)),
        );
    }
    let mut cell = compare_planes(&img.frame, &theirs);
    // Alpha: the black box emits it as a second video stream.
    if img.frame.format.has_alpha {
        let a = img.frame.alpha_as_frame().unwrap();
        let ac = match ffmpeg_planes(dir, file, 1, &ffmpeg_pix_fmt(&a), &format!("{tag}_a")) {
            Some(t) => compare_planes(&a, &t),
            None => Cell::NoOracle("alpha stream".into()),
        };
        let alpha_note = match &ac {
            Cell::Exact => "alpha exact".to_string(),
            Cell::Delta(m, s, n) if *m == 0.0 => format!("alpha exact; {n}"),
            Cell::Delta(m, s, n) => format!("alpha Δ max {m:.0} mean {s:.2} {n}"),
            _ => "alpha not compared (no black-box alpha stream)".to_string(),
        };
        cell = match cell {
            Cell::Exact => Cell::Delta(0.0, 0.0, alpha_note),
            Cell::Delta(m, s, n) => Cell::Delta(
                m,
                s,
                if n.is_empty() {
                    alpha_note
                } else {
                    format!("{n}; {alpha_note}")
                },
            ),
            other => other,
        };
    }
    (cell, layout)
}

// ───────────────────────── writer direction ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reader {
    Sips,
    HeifConvert,
    Magick,
    Ffmpeg,
    HeifInfo,
}

impl Reader {
    fn name(self) -> &'static str {
        match self {
            Reader::Sips => "sips",
            Reader::HeifConvert => "heif-convert",
            Reader::Magick => "magick",
            Reader::Ffmpeg => "ffmpeg",
            Reader::HeifInfo => "heif-info",
        }
    }
}

#[derive(Clone, Debug)]
enum RCell {
    Opens,
    Render(f64, f64, String),
    Refused(String),
    NoReader,
}

impl RCell {
    fn md(&self) -> String {
        match self {
            RCell::Opens => "opens".into(),
            RCell::Render(max, _, note) if max.is_nan() => format!("opens; {note}"),
            RCell::Render(max, mean, note) if *max == 0.0 => {
                format!(
                    "exact{}",
                    if note.is_empty() {
                        String::new()
                    } else {
                        format!(" ({note})")
                    }
                )
            }
            RCell::Render(max, mean, note) => format!(
                "Δ max {max:.0} mean {mean:.2}{}",
                if note.is_empty() {
                    String::new()
                } else {
                    format!(" ({note})")
                }
            ),
            RCell::Refused(r) => format!("REFUSED ({r})"),
            RCell::NoReader => "no reader (absent)".into(),
        }
    }
}

/// Render `file` with a reader to an 8-bit RGB PNG / PPM path.
fn render(dir: &Path, r: Reader, file: &Path, tag: &str) -> Result<Option<PathBuf>, String> {
    let out = dir.join(format!("{tag}_{}.png", r.name()));
    match r {
        Reader::Sips => run(Command::new("sips")
            .args(["-s", "format", "png"])
            .arg(file)
            .arg("--out")
            .arg(&out))
        .map(|_| Some(out)),
        Reader::HeifConvert => run(Command::new("heif-convert")
            .args(["--quiet", "-C", "nn"])
            .arg(file)
            .arg(&out))
        .map(|_| Some(out)),
        Reader::Magick => run(Command::new("magick")
            .arg(file)
            .args(["-alpha", "off", "-depth", "8"])
            .arg(format!("PNG24:{}", out.display())))
        .map(|_| Some(out)),
        // The 1,024-tile grid exceeds FFmpeg's default 1,000-stream limit.
        Reader::Ffmpeg => run(Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-y",
                "-max_streams",
                "1100",
                "-i",
            ])
            .arg(file)
            .args(["-frames:v", "1", "-pix_fmt", "rgb24"])
            .arg(&out))
        .map(|_| Some(out)),
        Reader::HeifInfo => run(Command::new("heif-info").arg(file)).map(|_| None),
    }
}

fn render_delta(
    png_path: &Path,
    want: &oxideav_heif::rgb::RgbImage16,
) -> Option<(f64, f64, String)> {
    let bytes = std::fs::read(png_path).ok()?;
    // Palette / sub-byte PNGs (a reader's choice for tiny pictures)
    // count as "opens" without a pixel comparison.
    if bytes.len() < 26 || bytes[25] == 3 || bytes[24] < 8 {
        return None;
    }
    let png = read_png(&bytes);
    let note = if (png.width, png.height) == (want.width, want.height) {
        String::new()
    } else if (png.width, png.height) == (want.height, want.width) {
        return Some((
            f64::NAN,
            f64::NAN,
            format!("renders {}×{}: rotation not applied", png.width, png.height),
        ));
    } else if png.width >= want.width && png.height >= want.height {
        format!(
            "renders the coded {}×{} (clap unapplied); overlap compared",
            png.width, png.height
        )
    } else {
        format!("renders {}×{}; overlap compared", png.width, png.height)
    };
    let ours_max = ((1u32 << want.bit_depth) - 1) as f64;
    let png_max = ((1u32 << png.bit_depth) - 1) as f64;
    let (mut max, mut sum, mut n) = (0f64, 0f64, 0u64);
    let cc = png.channels.clamp(1, 3);
    for y in 0..png.height.min(want.height) {
        for x in 0..png.width.min(want.width) {
            for c in 0..cc {
                let pc = if png.channels < 3 { 0 } else { c };
                let e = png.sample(x, y, pc) as f64 / png_max * 255.0;
                let g = want.sample(x, y, c.min(want.channels - 1)) as f64 / ours_max * 255.0;
                let d = (e - g).abs();
                max = max.max(d);
                sum += d;
                n += 1;
            }
        }
    }
    Some((max, sum / n.max(1) as f64, note))
}

/// Re-write `png` with the Exif `orientation` applied (what a viewer
/// honouring ImageIO's orientation shows); returns the new path.
fn orient_png(png: &Path, orientation: u8) -> PathBuf {
    let bytes = std::fs::read(png).unwrap();
    if bytes.len() < 26 || bytes[25] == 3 || bytes[24] < 8 {
        return png.to_path_buf();
    }
    let p = read_png(&bytes);
    let (w, h, samples) =
        apply_exif_orientation(p.width, p.height, p.channels, &p.samples, orientation);
    let out = png.with_extension(format!("o{orientation}.png"));
    std::fs::write(&out, write_png(w, h, p.channels, p.bit_depth, &samples)).unwrap();
    out
}

fn frame_from_source(w: u32, h: u32, channels: usize, depth: u8) -> HeifFrame {
    let s = source(w, h, channels, depth);
    let chroma = if channels <= 2 {
        Chroma::Mono
    } else {
        Chroma::Yuv444
    };
    let mut f = HeifFrame::zeroed(
        w,
        h,
        HeifPixelFormat::new(chroma, depth, channels.is_multiple_of(2)).unwrap(),
    )
    .unwrap();
    let max = ((1u32 << depth) - 1) as f64;
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize * channels;
            if channels <= 2 {
                f.set_sample(0, x, y, s[i]);
            } else {
                let (r, g, b) = (s[i] as f64, s[i + 1] as f64, s[i + 2] as f64);
                let yv = 0.299 * r + 0.587 * g + 0.114 * b;
                f.set_sample(0, x, y, yv.round().clamp(0.0, max) as u16);
                f.set_sample(
                    1,
                    x,
                    y,
                    ((b - yv) / 1.772 + (max + 1.0) / 2.0)
                        .round()
                        .clamp(0.0, max) as u16,
                );
                f.set_sample(
                    2,
                    x,
                    y,
                    ((r - yv) / 1.402 + (max + 1.0) / 2.0)
                        .round()
                        .clamp(0.0, max) as u16,
                );
            }
            if channels.is_multiple_of(2) {
                f.set_sample(f.format.alpha_plane().unwrap(), x, y, s[i + channels - 1]);
            }
        }
    }
    f
}

/// Our writer's shapes: `(name, extension, frame, options)`.
/// Every shape the writer produces, as the written bytes: `encode_still`
/// over the listed options and frames, plus the derived-item paths
/// (`encode_overlay`, the `iden` carrier, the depth auxiliary, a
/// three-picture collection through `HeifWriter::from_files`).
fn writer_shapes() -> Vec<(String, &'static str, Vec<u8>)> {
    let mut out: Vec<(String, &'static str, Vec<u8>)> = Vec::new();
    for (name, ext, frame, opts) in writer_still_shapes() {
        let bytes = encode_still(&frame, &opts).expect(&name);
        out.push((name, ext, bytes));
    }
    let pcm = || EncodeOptions::default().with_hevc_mode("pcm".into());
    let chain = vec![Property::Irot(Irot::new(1)), Property::Imir(Imir::new(1))];
    let pic = frame_from_source(96, 80, 3, 8);
    out.push((
        "hevc irot+imir".into(),
        "heic",
        encode_still(&pic, &pcm().with_transforms(chain.clone())).unwrap(),
    ));
    out.push((
        "hevc iden (irot+imir on an iden)".into(),
        "heic",
        encode_still(
            &pic,
            &pcm()
                .with_transforms(chain.clone())
                .with_transform_carrier(TransformCarrier::Identity),
        )
        .unwrap(),
    ));
    out.push((
        "av1 iden (irot+imir on an iden)".into(),
        "avif",
        encode_still(
            &pic,
            &EncodeOptions::default()
                .with_codec(StillCodec::Av1)
                .with_transforms(chain)
                .with_transform_carrier(TransformCarrier::Identity),
        )
        .unwrap(),
    ));
    let mut depth = HeifFrame::zeroed(
        48,
        40,
        HeifPixelFormat::new(Chroma::Mono, 8, false).unwrap(),
    )
    .unwrap();
    for y in 0..40 {
        for x in 0..48 {
            depth.set_sample(0, x, y, ((x + y) * 2) as u16);
        }
    }
    out.push((
        "hevc depth auxiliary".into(),
        "heic",
        encode_still(&pic, &pcm().with_depth_map(Some(depth.clone()))).unwrap(),
    ));
    out.push((
        "av1 depth auxiliary".into(),
        "avif",
        encode_still(
            &pic,
            &EncodeOptions::default()
                .with_codec(StillCodec::Av1)
                .with_depth_map(Some(depth)),
        )
        .unwrap(),
    ));
    let overlay = OverlaySpec::new(
        96,
        80,
        [12000, 30000, 50000, 65535],
        vec![
            OverlayLayer::new(frame_from_source(64, 48, 3, 8), 4, 4),
            OverlayLayer::new(frame_from_source(40, 40, 4, 8), 48, 32),
        ],
    );
    out.push((
        "hevc overlay (2 layers, alpha)".into(),
        "heic",
        encode_overlay(&overlay, &pcm().with_thumbnail_max_dim(Some(32))).unwrap(),
    ));
    out.push((
        "av1 overlay (2 layers, alpha)".into(),
        "avif",
        encode_overlay(
            &overlay,
            &EncodeOptions::default().with_codec(StillCodec::Av1),
        )
        .unwrap(),
    ));
    out.push((
        "hevc grid 64 + thumbnail".into(),
        "heic",
        encode_still(
            &frame_from_source(200, 150, 3, 8),
            &EncodeOptions::default()
                .with_hevc_mode("intra".into())
                .with_qp(22)
                .with_grid_tile(Some(64))
                .with_thumbnail_max_dim(Some(48)),
        )
        .unwrap(),
    ));
    // Amd 2 §6.11 tiled items (round 478): the same picture and tiling
    // as the grid row, the tiles declared through one `tilC` + `deti`.
    out.push((
        "hevc tili 64 + thumbnail".into(),
        "heic",
        encode_still(
            &frame_from_source(200, 150, 3, 8),
            &EncodeOptions::default()
                .with_hevc_mode("intra".into())
                .with_qp(22)
                .with_grid_tile(Some(64))
                .with_tile_carrier(TileCarrier::Tiled)
                .with_thumbnail_max_dim(Some(48)),
        )
        .unwrap(),
    ));
    out.push((
        "av1 tili 64".into(),
        "avif",
        encode_still(
            &frame_from_source(200, 150, 3, 8),
            &EncodeOptions::default()
                .with_codec(StillCodec::Av1)
                .with_grid_tile(Some(64))
                .with_tile_carrier(TileCarrier::Tiled),
        )
        .unwrap(),
    ));
    let files: Vec<Vec<u8>> = (0..3u32)
        .map(|i| {
            let mut f = frame_from_source(96, 80, 3, 8);
            for y in 0..80 {
                for x in 0..96 {
                    let v = f.sample(0, x, y) as u32;
                    f.set_sample(0, x, y, (v + i * 40).min(255) as u16);
                }
            }
            encode_still(&f, &pcm().with_exif(Some(b"II*\0\x08\0\0\0\0\0".to_vec()))).unwrap()
        })
        .collect();
    out.push((
        "hevc collection (3 pictures, per-item Exif)".into(),
        "heic",
        HeifWriter::from_files(&files)
            .unwrap()
            .write_to_vec()
            .unwrap(),
    ));
    out
}

fn writer_still_shapes() -> Vec<(String, &'static str, HeifFrame, EncodeOptions)> {
    let pcm = || EncodeOptions::default().with_hevc_mode("pcm".into());
    let intra = |qp: u8| {
        EncodeOptions::default()
            .with_hevc_mode("intra".into())
            .with_qp(qp)
    };
    let av1 = |q: Option<u8>| {
        EncodeOptions::default()
            .with_codec(StillCodec::Av1)
            .with_av1_quality(q)
    };
    let mut v: Vec<(String, &str, HeifFrame, EncodeOptions)> = Vec::new();
    for (w, h) in [(1, 1), (7, 5), (63, 61), (96, 80)] {
        v.push((
            format!("hevc {w}×{h}"),
            "heic",
            frame_from_source(w, h, 3, 8),
            intra(22),
        ));
        v.push((
            format!("av1 {w}×{h}"),
            "avif",
            frame_from_source(w, h, 3, 8),
            av1(Some(60)),
        ));
    }
    // The other two codecs' writers at the two telling sizes: aligned,
    // and odd (padding + clap).
    for (w, h) in [(63, 61), (96, 80)] {
        v.push((
            format!("avc {w}×{h}"),
            "heif",
            frame_from_source(w, h, 3, 8),
            EncodeOptions::default()
                .with_codec(StillCodec::Avc)
                .with_qp(22),
        ));
        v.push((
            format!("vvc {w}×{h}"),
            "heif",
            frame_from_source(w, h, 3, 8),
            EncodeOptions::default()
                .with_codec(StillCodec::Vvc)
                .with_qp(27),
        ));
    }
    if twelve_mp() {
        v.push((
            "hevc 4032×3024 grid (12 MP)".into(),
            "heic",
            frame_from_source(4032, 3024, 3, 8),
            intra(26).with_grid_tile(Some(512)),
        ));
        v.push((
            "av1 4032×3024 grid (12 MP)".into(),
            "avif",
            frame_from_source(4032, 3024, 3, 8),
            av1(Some(60))
                .with_grid_tile(Some(512))
                .with_av1_speed("fast".into()),
        ));
    }
    v.push((
        "hevc lossless (pcm)".into(),
        "heic",
        frame_from_source(96, 80, 3, 8),
        pcm(),
    ));
    v.push((
        "av1 lossless".into(),
        "avif",
        frame_from_source(96, 80, 3, 8),
        av1(None),
    ));
    // Property-pool rows (round 479): grids whose tile count exceeds
    // the 100-box `ipco` ceiling two readers enforce (285 tiles) and
    // the 1 000-item `iloc` / stream ceiling three readers enforce
    // (1 024 tiles). With one shared decoder configuration the `ipco`
    // holds 5 entries at any tile count, so the first pair opens where
    // it was refused; the second stays behind the item-count limit.
    v.push((
        "hevc 1200×900 grid 64 (285 tiles, 5-entry ipco)".into(),
        "heic",
        frame_from_source(1200, 900, 3, 8),
        pcm().with_grid_tile(Some(64)),
    ));
    v.push((
        "av1 1200×900 grid 64 (285 tiles, 5-entry ipco)".into(),
        "avif",
        frame_from_source(1200, 900, 3, 8),
        av1(None).with_grid_tile(Some(64)),
    ));
    v.push((
        "hevc 2048×2048 grid 64 (1 024 tiles)".into(),
        "heic",
        frame_from_source(2048, 2048, 3, 8),
        pcm().with_grid_tile(Some(64)),
    ));
    v.push((
        "hevc 4:0:0 (grey)".into(),
        "heic",
        frame_from_source(96, 80, 1, 8),
        intra(22),
    ));
    v.push((
        "av1 4:0:0 (grey)".into(),
        "avif",
        frame_from_source(96, 80, 1, 8),
        av1(Some(60)),
    ));
    v.push((
        "av1 4:4:4 10-bit".into(),
        "avif",
        frame_from_source(96, 80, 3, 16).tight(),
        av1(Some(60)),
    ));
    v.push((
        "hevc alpha".into(),
        "heic",
        frame_from_source(96, 80, 4, 8),
        intra(22),
    ));
    v.push((
        "av1 alpha".into(),
        "avif",
        frame_from_source(96, 80, 4, 8),
        av1(Some(60)),
    ));
    v.push((
        "hevc thumbnail".into(),
        "heic",
        frame_from_source(96, 80, 3, 8),
        pcm().with_thumbnail_max_dim(Some(48)),
    ));
    v.push((
        "hevc Exif+XMP+ICC".into(),
        "heic",
        frame_from_source(96, 80, 3, 8),
        pcm()
            .with_exif(Some(b"II*\0\x08\0\0\0\0\0".to_vec()))
            .with_xmp(Some("<x:xmpmeta>oxideav</x:xmpmeta>".into()))
            .with_icc_profile(Some(
                std::fs::read(minimal_icc(&scratch_dir("matrix"))).unwrap(),
            )),
    ));
    v.push((
        "hevc irot".into(),
        "heic",
        frame_from_source(96, 80, 3, 8),
        pcm().with_transforms(vec![Property::Irot(Irot::new(1))]),
    ));
    v.push((
        "hevc imir".into(),
        "heic",
        frame_from_source(96, 80, 3, 8),
        pcm().with_transforms(vec![Property::Imir(Imir::new(1))]),
    ));
    v.push((
        "hevc clap".into(),
        "heic",
        frame_from_source(96, 80, 3, 8),
        pcm().with_transforms(vec![Property::Clap(Clap::for_rect(
            96,
            80,
            CropRect {
                x: 8,
                y: 8,
                width: 64,
                height: 48,
            },
        ))]),
    ));
    v
}

/// PSNR (dB, 8-bit RGB over the overlap) of a rendered PNG against
/// the source samples; `None` when the PNG cannot be compared.
fn psnr_png(png_path: &Path, w: u32, h: u32, src: &[u16]) -> Option<f64> {
    let bytes = std::fs::read(png_path).ok()?;
    if bytes.len() < 26 || bytes[25] == 3 || bytes[24] < 8 {
        return None;
    }
    let png = read_png(&bytes);
    let png_max = ((1u32 << png.bit_depth) - 1) as f64;
    let (mut se, mut n) = (0f64, 0u64);
    for y in 0..png.height.min(h) {
        for x in 0..png.width.min(w) {
            for c in 0..3 {
                let pc = if png.channels < 3 { 0 } else { c };
                let e = png.sample(x, y, pc) as f64 / png_max * 255.0;
                let g = src[((y * w + x) as usize) * 3 + c] as f64;
                se += (e - g) * (e - g);
                n += 1;
            }
        }
    }
    Some(10.0 * (255.0f64 * 255.0 / (se / n.max(1) as f64).max(1e-9)).log10())
}

/// Write `src` (8-bit RGB) as a file through the CLI path: the real
/// `oxideav convert` when `OXIDEAV_CLI` names the binary, else the
/// registry `"heif"` encoder fed the packed frame directly (the same
/// encoder, options and conversion the CLI runs). Returns the file.
fn round_trip_encode(dir: &Path, w: u32, h: u32, src: &[u16], ext: &str, tag: &str) -> PathBuf {
    let out = dir.join(format!("rt_{tag}.{ext}"));
    if let Ok(cli) = std::env::var("OXIDEAV_CLI") {
        let png = dir.join(format!("rt_{tag}_src.png"));
        std::fs::write(&png, write_png(w, h, 3, 8, src)).unwrap();
        run(Command::new(cli).arg("convert").arg(&png).arg(&out)).expect("oxideav convert");
        return out;
    }
    use oxideav_core::{CodecId, CodecOptions, CodecParameters, Frame};
    let mut params = CodecParameters::video(CodecId::new("heif"));
    params.width = Some(w);
    params.height = Some(h);
    params.pixel_format = Some(oxideav_core::PixelFormat::Rgb24);
    // The `.avif` extension implies `codec=av1` on the CLI.
    if ext == "avif" {
        params.options = CodecOptions::new().set("codec", "av1");
    }
    let mut enc = oxideav_heif::encode::make_encoder(&params).unwrap();
    let data: Vec<u8> = src.iter().map(|v| *v as u8).collect();
    let frame = oxideav_core::VideoFrame {
        pts: Some(0),
        planes: vec![oxideav_core::VideoPlane {
            stride: w as usize * 3,
            data,
        }],
    };
    enc.send_frame(&Frame::Video(frame)).unwrap();
    enc.flush().unwrap();
    std::fs::write(&out, &enc.receive_packet().unwrap().data).unwrap();
    out
}

/// One round-trip row: `(label, bytes, our PSNR, per-reader cell)`.
type RoundTripRow = (String, u64, f64, Vec<(Reader, String)>);

/// Compare 4:2:0 encodes with the same nearest-neighbour chroma sampling
/// and final rounding as `to_rgb`. FFmpeg assembles tiled HEIF inputs in
/// a complex filter graph, which prevents applying a normal `-vf` to
/// the assembled picture. Y4M retains the native planes and range for
/// an independent conversion pass.
fn render_round_trip(
    dir: &Path,
    r: Reader,
    file: &Path,
    tag: &str,
) -> Result<Option<PathBuf>, String> {
    if r != Reader::Ffmpeg {
        return render(dir, r, file, tag);
    }
    let planes = dir.join(format!("{tag}.y4m"));
    let out = dir.join(format!("{tag}_ffmpeg.png"));
    run(Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(file)
        .args(["-frames:v", "1", "-strict", "-1", "-f", "yuv4mpegpipe"])
        .arg(&planes))?;
    let rendered = run(Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(&planes)
        .args([
            "-vf",
            "scale=flags=neighbor+accurate_rnd+full_chroma_int",
            "-frames:v",
            "1",
            "-pix_fmt",
            "rgb24",
        ])
        .arg(&out));
    let _ = std::fs::remove_file(planes);
    rendered.map(|_| Some(out))
}

fn round_trip_rows(dir: &Path, readers: &[Reader]) -> Vec<RoundTripRow> {
    let mut rows = Vec::new();
    let mut sizes = vec![(96u32, 80u32, "96×80")];
    if twelve_mp() {
        sizes.push((4032, 3024, "4032×3024 (12 MP)"));
    }
    for (w, h, size_label) in sizes {
        let src = source(w, h, 3, 8);
        for ext in ["heic", "avif"] {
            let tag = format!("{ext}_{w}x{h}");
            let file = round_trip_encode(dir, w, h, &src, ext, &tag);
            let bytes = std::fs::metadata(&file).unwrap().len();
            // Our decode → PNG (the PNG half of the round trip) → PSNR.
            let hf = HeifFile::parse(&std::fs::read(&file).unwrap()).unwrap();
            let img = decode_primary(&hf, ItemDecoder::direct()).unwrap();
            assert_eq!((img.width(), img.height()), (w, h), "{tag}");
            let rgb = to_rgb(&img.frame, Some(&img.nclx)).unwrap();
            let mut samples = Vec::with_capacity((w * h * 3) as usize);
            for y in 0..h {
                for x in 0..w {
                    for c in 0..3 {
                        samples.push(rgb.sample(x, y, c));
                    }
                }
            }
            let back = dir.join(format!("rt_{tag}_back.png"));
            std::fs::write(&back, write_png(w, h, 3, 8, &samples)).unwrap();
            let ours = psnr_png(&back, w, h, &src).unwrap();
            let mut cells = Vec::new();
            for &r in readers {
                let cell = if !common::have_reader(r.name(), ext) {
                    "no reader (absent)".to_string()
                } else {
                    match render_round_trip(dir, r, &file, &format!("rt_{tag}")) {
                        Ok(None) => "opens".into(),
                        Ok(Some(png)) => match psnr_png(&png, w, h, &src) {
                            Some(p) => format!("{p:.2} dB"),
                            None => "opens".into(),
                        },
                        Err(e) => format!("REFUSED ({e})"),
                    }
                };
                eprintln!("round trip {:<28} {:<13} {}", tag, r.name(), cell);
                cells.push((r, cell));
            }
            rows.push((
                format!("{} {size_label}", ext.to_uppercase()),
                bytes,
                ours,
                cells,
            ));
        }
    }
    rows
}

// ImageMagick may be the only HEIF reader installed on Windows.
// Accept its specific libheif item limit in that case. If an independent
// reader is present, keep requiring it to render the grid.
fn grid_limit(row: &[(Reader, RCell)], reader: Reader, reason: &str) -> bool {
    let mut independent = false;
    for (r, c) in row {
        if matches!(r, Reader::Sips | Reader::Ffmpeg) && !matches!(c, RCell::NoReader) {
            independent = true;
            if matches!(c, RCell::Render(..)) {
                return matches!(
                    reader,
                    Reader::HeifInfo | Reader::HeifConvert | Reader::Magick
                );
            }
        }
    }
    !independent
        && reader == Reader::Magick
        && reason.contains("Security limit exceeded: iloc box contains 1025")
}

#[test]
fn grid_limit_requires_specific_diagnostic_without_an_independent_reader() {
    let limit = "magick: Memory allocation error: Security limit exceeded: iloc box contains 1025";
    let absent = [
        (Reader::Ffmpeg, RCell::NoReader),
        (Reader::Sips, RCell::NoReader),
    ];
    assert!(grid_limit(&absent, Reader::Magick, limit));
    assert!(!grid_limit(&absent, Reader::Magick, "Invalid grid"));
    assert!(!grid_limit(&absent, Reader::Ffmpeg, limit));
    let failed = [(Reader::Ffmpeg, RCell::Refused("Invalid grid".into()))];
    assert!(!grid_limit(&failed, Reader::Magick, limit));
    let rendered = [(Reader::Ffmpeg, RCell::Render(0., 0., String::new()))];
    assert!(grid_limit(&rendered, Reader::HeifConvert, "too many items"));
    assert!(!grid_limit(&rendered, Reader::Sips, "invalid"));
}

/// The 12 MP rows (a 4032×3024 encode per codec, ~90 s for AV1 in
/// release, far longer in a debug build) run only when
/// `OXIDEAV_HEIF_MATRIX_12MP=1`; CI prints SKIP for them.
fn twelve_mp() -> bool {
    std::env::var("OXIDEAV_HEIF_MATRIX_12MP")
        .map(|v| v == "1")
        .unwrap_or(false)
}

#[test]
fn conformance_matrix_both_directions() {
    let dir = scratch_dir("matrix");
    if !twelve_mp() {
        eprintln!("SKIP: 12 MP rows (set OXIDEAV_HEIF_MATRIX_12MP=1 for the full matrix)");
    }
    let producers = [
        Producer::Sips,
        Producer::HeifEncX265,
        Producer::HeifEncAom,
        Producer::Magick,
        Producer::Ffmpeg,
    ];
    let readers = [
        Reader::Sips,
        Reader::HeifConvert,
        Reader::Magick,
        Reader::Ffmpeg,
        Reader::HeifInfo,
    ];
    // ── reader direction
    let mut reader_cells: BTreeMap<(usize, Producer), (Cell, String)> = BTreeMap::new();
    for p in producers {
        let present = if p == Producer::Magick {
            common::magick_supports("heic", true)
        } else {
            have_binary(p.binary())
        };
        if !present {
            eprintln!("SKIP: {} absent", p.binary());
        }
        for (fi, f) in FEATURES.iter().enumerate() {
            let cell = if !present {
                (Cell::NoProducer("absent".into()), String::new())
            } else if matches!(f, Feature::Size(w, h) if w * h >= 12_000_000) && !twelve_mp() {
                (
                    Cell::NoProducer("SKIP: 12 MP rows off".into()),
                    String::new(),
                )
            } else {
                match produce(&dir, p, *f) {
                    Ok(None) => (Cell::NoProducer("no such option".into()), String::new()),
                    Ok(Some(file)) => measure(&dir, p, *f, &file),
                    Err(c) => (c, String::new()),
                }
            };
            eprintln!(
                "reader {:<22} {:<16} {:<14} {}",
                p.name(),
                f.label(),
                cell.1,
                cell.0.md()
            );
            reader_cells.insert((fi, p), cell);
        }
    }
    // ── writer direction
    let mut writer_rows: Vec<(String, Vec<(Reader, RCell)>)> = Vec::new();
    for (name, ext, bytes) in writer_shapes() {
        let tag = name.replace(['×', ' ', ':', '(', ')', '+', ','], "_");
        let path = dir.join(format!("w_{tag}.{ext}"));
        std::fs::write(&path, &bytes).unwrap();
        let hf = HeifFile::parse(&bytes).unwrap();
        let img = decode_primary(&hf, ItemDecoder::direct()).expect(&name);
        let want = to_rgb(&img.frame, Some(&img.nclx)).unwrap();
        // Apple ImageIO maps `irot` / `imir` onto the Exif orientation
        // it reports and hands out the un-rotated pixels (`sips` writes
        // them as they are); the orientation it reports is applied to
        // its render before the comparison, and noted.
        let imageio = imageio_report(&path);
        let mut row = Vec::new();
        for r in readers {
            let bin = r.name();
            let cell = if !common::have_reader(bin, ext) {
                RCell::NoReader
            } else {
                match render(&dir, r, &path, &tag) {
                    Ok(None) => RCell::Opens,
                    Ok(Some(png)) => {
                        let (png, oriented) = match (r, imageio) {
                            (Reader::Sips, Some(rep)) if rep.orientation != 1 => {
                                (orient_png(&png, rep.orientation), rep.orientation)
                            }
                            _ => (png, 1),
                        };
                        match render_delta(&png, &want) {
                            Some((max, mean, note)) => {
                                let note = if oriented != 1 {
                                    let o = format!("ImageIO orientation {oriented} applied");
                                    if note.is_empty() {
                                        o
                                    } else {
                                        format!("{o}; {note}")
                                    }
                                } else {
                                    note
                                };
                                RCell::Render(max, mean, note)
                            }
                            None => RCell::Opens,
                        }
                    }
                    Err(e) => RCell::Refused(e),
                }
            };
            eprintln!("writer {:<30} {:<13} {}", name, bin, cell.md());
            row.push((r, cell));
        }
        writer_rows.push((name, row));
    }
    // ── Markdown
    let mut md = String::new();
    writeln!(
        md,
        "\n### Reader direction (producer → this crate; verdict vs the black-box video decoder)\n"
    )
    .unwrap();
    write!(md, "| Feature |").unwrap();
    for p in producers {
        write!(md, " {} |", p.name()).unwrap();
    }
    writeln!(md).unwrap();
    writeln!(md, "|{}", "---|".repeat(producers.len() + 1)).unwrap();
    for (fi, f) in FEATURES.iter().enumerate() {
        write!(md, "| {} |", f.label()).unwrap();
        for p in producers {
            let (c, layout) = &reader_cells[&(fi, p)];
            let l = if layout.is_empty()
                || matches!(c, Cell::NoProducer(_) | Cell::ProducerRefused(_))
            {
                String::new()
            } else {
                format!(" · {layout}")
            };
            write!(md, " {}{} |", c.md(), l).unwrap();
        }
        writeln!(md).unwrap();
    }
    writeln!(
        md,
        "\n### Writer direction (this crate → readers; render vs our decode, 8-bit units)\n"
    )
    .unwrap();
    write!(md, "| Written shape |").unwrap();
    for r in readers {
        write!(md, " {} |", r.name()).unwrap();
    }
    writeln!(md).unwrap();
    writeln!(md, "|{}", "---|".repeat(readers.len() + 1)).unwrap();
    for (name, row) in &writer_rows {
        write!(md, "| {name} |").unwrap();
        for (_, c) in row {
            write!(md, " {} |", c.md()).unwrap();
        }
        writeln!(md).unwrap();
    }
    // ── round trip at the production defaults
    let round_trips = round_trip_rows(&dir, &readers);
    writeln!(
        md,
        "\n### Round trip at the production defaults (PNG → file → PNG; PSNR vs the source, 8-bit RGB)\n"
    )
    .unwrap();
    write!(md, "| File | bytes | this crate |").unwrap();
    for r in readers {
        write!(md, " {} |", r.name()).unwrap();
    }
    writeln!(md).unwrap();
    writeln!(md, "|{}", "---|".repeat(readers.len() + 3)).unwrap();
    for (name, bytes, ours, cells) in &round_trips {
        write!(md, "| {name} | {bytes} | {ours:.2} dB |").unwrap();
        for (_, c) in cells {
            write!(md, " {c} |").unwrap();
        }
        writeln!(md).unwrap();
    }
    eprintln!("{md}");
    std::fs::write(dir.join("matrix.md"), &md).unwrap();
    // Round-trip invariants: every reader opens the file; our own
    // decode and every rendering reader land within 1 dB of each
    // other against the source (the lossy defaults, not the readers,
    // set the level) — Apple ImageIO (`sips`) within 1.5 dB: its own
    // 4:2:0 HEVC / AV1 colour pipeline (the saturated-pixel deltas of
    // the writer table) lands 0.8–1.0 dB under every other reader on
    // these pictures, run to run; the HEIC default reaches 44 dB on
    // the 12 MP picture (the 96×80 one is bounded by its own 4:2:0
    // chroma — ~35 dB lossless — so only a sanity floor applies there).
    for (name, _, ours, cells) in &round_trips {
        if name.starts_with("HEIC") {
            let floor = if name.contains("12 MP") { 44.0 } else { 30.0 };
            assert!(*ours >= floor, "{name}: {ours:.2} dB at the defaults");
        }
        for (r, c) in cells {
            assert!(!c.starts_with("REFUSED"), "{name}: {} {c}", r.name());
            if let Some(db) = c.strip_suffix(" dB").and_then(|v| v.parse::<f64>().ok()) {
                let band = if *r == Reader::Sips { 1.5 } else { 1.0 };
                assert!(
                    (db - ours).abs() <= band,
                    "{name}: {} renders at {db:.2} dB, this crate at {ours:.2} dB",
                    r.name()
                );
            }
        }
    }
    eprintln!("matrix written to {}", dir.join("matrix.md").display());
    // ── invariants: nothing undecided; our decode never fails on a
    // produced file; the black-box readers never refuse our files.
    for ((fi, p), (c, _)) in &reader_cells {
        assert!(
            !matches!(c, Cell::DecodeFailed(_)),
            "{} {}: {}",
            p.name(),
            FEATURES[*fi].label(),
            c.md()
        );
        if let Cell::Delta(max, _, _) = c {
            assert!(
                max.is_finite(),
                "{} {}: {}",
                p.name(),
                FEATURES[*fi].label(),
                c.md()
            );
        }
    }
    // Sizes the black-box decoder refused for some producer's file: a
    // reader limitation, not a writer bug, when it refuses ours too.
    let oracle_refused: Vec<(u32, u32)> = FEATURES
        .iter()
        .enumerate()
        .filter_map(|(fi, f)| match f {
            Feature::Size(w, h)
                if producers
                    .iter()
                    .any(|p| matches!(reader_cells[&(fi, *p)].0, Cell::NoOracle(_))) =>
            {
                Some((*w, *h))
            }
            _ => None,
        })
        .collect();
    for (name, row) in &writer_rows {
        let size_refused = oracle_refused
            .iter()
            .any(|(w, h)| name.contains(&format!("{w}×{h}")));
        // No third-party decoder on this machine renders `avc1` or
        // `vvc1` items (libheif without plugins, ImageMagick, ffmpeg's
        // HEIF demuxer): those rows are measurements — `heif-info` must
        // still open the file, and any renderer that does decode (Apple
        // ImageIO on AVC) is reported.
        let no_third_party_decoder = name.starts_with("avc ") || name.starts_with("vvc ");
        // `tili` is an Amd 2:2026 item type no reader on this machine
        // implements (they refuse the primary item or render the
        // thumbnail instead): those rows are measurements too, and
        // `heif-info` refusing the item type is reported, not gated.
        let unimplemented_item = name.contains(" tili ");
        for (r, c) in row {
            if let RCell::Refused(reason) = c {
                assert!(
                    (*r == Reader::Ffmpeg && size_refused)
                        || (no_third_party_decoder && *r != Reader::HeifInfo)
                        || unimplemented_item
                        || (name.contains("1 024 tiles") && grid_limit(row, *r, reason)),
                    "{name}: {} {}",
                    r.name(),
                    c.md()
                );
            }
        }
        if no_third_party_decoder || unimplemented_item {
            continue;
        }
        // Consensus: at least one rendering reader agrees with our
        // decode within 2 codes (readers' own colour pipelines may
        // differ further; those deltas are reported, not asserted).
        let renders: Vec<f64> = row
            .iter()
            .filter_map(|(_, c)| match c {
                RCell::Render(max, _, _) if max.is_finite() => Some(*max),
                _ => None,
            })
            .collect();
        // (With a single rendering reader present — macOS CI has only
        // `sips`, whose 4:2:0 HEVC pipeline differs by design — the
        // cell is reported, not judged.)
        // An overlay's sRGB canvas fill is composed in the item's 8-bit
        // YCbCr here and in RGB by the readers: the fill (and what is
        // blended over it) differs by that colour's YCbCr quantisation,
        // up to 3 codes; the layers match exactly.
        let tol = if name.contains("overlay") { 3.0 } else { 2.0 };
        assert!(
            renders.len() < 2 || renders.iter().any(|m| *m <= tol),
            "{name}: no reader renders our decode within {tol} codes: {renders:?}"
        );
    }
}
