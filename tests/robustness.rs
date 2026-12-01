//! Hostile and damaged files: every committed fixture and a set of
//! files written on the spot (grid, overlay, alpha, thumbnail,
//! sequence, low-overhead) cut at **every box boundary** of their tree
//! (and one byte to either side, and inside every box header), with
//! every box size field over-written by hostile values, and with the
//! reference graph bent into loops. Each damaged file goes through
//! every public reading surface — `probe`, `info`, the contract
//! `decode_with` / `decode_all_with` under limits, the registry
//! demuxer + decoder. The assertion is the same everywhere: the call
//! **returns** (an image or a typed error — never a panic), within a
//! time bound, and what it returns is within the limits it was given.
//!
//! No external tool is involved.
#![cfg(feature = "registry")]

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use oxideav_heif::encode::{EncodeOptions, StillCodec, encode_still, encode_still_minimized};
use oxideav_heif::image::{Chroma, HeifFrame, HeifPixelFormat};
use oxideav_heif::{DecodeOptions, HeifFile};

/// No single read of a damaged small file may take longer than this
/// (the fixtures decode in milliseconds; the bound only has to tell a
/// loop from a decode on a loaded CI machine).
const TIME_BOUND: Duration = Duration::from_secs(60);

/// The pixel budget every read is given: a damaged header must not
/// make the reader build anything larger.
const MAX_PIXELS: u64 = 1 << 22;

// ───────────────────────── inputs ─────────────────────────

fn fixture_files() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = vec![common::vendored_root(), common::interop_root()];
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for sub in ["gainmap", "layered", "vvc", "robustness"] {
        stack.push(root.join(sub));
    }
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if !matches!(
                ext.as_str(),
                "heic" | "heif" | "avif" | "heics" | "hif" | "avci" | "mp4" | "hmg" | "avcs"
            ) {
                continue;
            }
            if let Ok(b) = std::fs::read(&p) {
                let name = p
                    .strip_prefix(&root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .into_owned();
                out.push((name, b));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

fn picture(w: u32, h: u32, alpha: bool) -> HeifFrame {
    let format = HeifPixelFormat::new(Chroma::Yuv420, 8, alpha).unwrap();
    let mut f = HeifFrame::zeroed(w, h, format).unwrap();
    let mut state = 0x1234_5678u32;
    for p in &mut f.planes {
        for (i, s) in p.data.iter_mut().enumerate() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *s = ((i as u32).wrapping_mul(7) ^ (state >> 24)) as u8;
        }
    }
    f
}

/// Files of this crate's writer: the shapes whose reading walks the
/// reference graph (grid, alpha, thumbnail) and the low-overhead form.
fn written_files() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for (codec, name) in [(StillCodec::Hevc, "hevc"), (StillCodec::Av1, "av1")] {
        let grid = EncodeOptions::default()
            .with_codec(codec)
            .with_grid_tile(Some(64))
            .with_thumbnail_max_dim(Some(32));
        if let Ok(b) = encode_still(&picture(160, 96, true), &grid) {
            out.push((format!("written/{name}_grid_alpha_thumb"), b));
        }
        if let Ok(b) = encode_still_minimized(
            &picture(48, 40, true),
            &EncodeOptions::default().with_codec(codec),
        ) {
            out.push((format!("written/{name}_low_overhead_alpha"), b));
        }
    }
    assert!(!out.is_empty(), "the writer produced nothing to damage");
    out
}

// ───────────────────────── the box tree ─────────────────────────

/// Offsets of interest of one box: its start, the end of its header
/// and its end.
#[derive(Clone, Copy, Debug)]
struct BoxSpan {
    start: usize,
    body: usize,
    end: usize,
}

/// Every box of the tree, found by descending into the containers of
/// ISO/IEC 14496-12 and HEIF that this crate reads.
fn spans(file: &[u8]) -> Vec<BoxSpan> {
    fn walk(file: &[u8], mut at: usize, end: usize, depth: usize, out: &mut Vec<BoxSpan>) {
        while at + 8 <= end && out.len() < 4096 {
            let size32 = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = file[at + 4..at + 8].try_into().unwrap();
            let (mut header, size) = match size32 {
                0 => (8, end - at),
                1 if at + 16 <= end => (
                    16,
                    u64::from_be_bytes(file[at + 8..at + 16].try_into().unwrap()) as usize,
                ),
                n => (8, n),
            };
            if size < header || at + size > end {
                return;
            }
            let box_end = at + size;
            out.push(BoxSpan {
                start: at,
                body: at + header,
                end: box_end,
            });
            let children = match &kind {
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"dinf" | b"iprp" | b"ipco"
                | b"edts" | b"udta" | b"grpl" | b"tref" | b"sinf" | b"schi" | b"ipro" => true,
                b"meta" | b"iref" => {
                    header += 4;
                    true
                }
                b"iinf" => {
                    // version (1) + flags (3) + a 16- or 32-bit count.
                    let v = file.get(at + header).copied().unwrap_or(0);
                    header += 4 + if v == 0 { 2 } else { 4 };
                    true
                }
                _ => false,
            };
            if children && depth < 12 && at + header <= box_end {
                walk(file, at + header, box_end, depth + 1, out);
            }
            at = box_end;
        }
    }
    let mut out = Vec::new();
    walk(file, 0, file.len(), 0, &mut out);
    out
}

// ───────────────────────── the reads ─────────────────────────

/// Put one (damaged) file through every reading surface. Returns
/// whether the contract decode produced a picture.
fn read_everywhere(what: &str, bytes: &[u8]) -> bool {
    let started = Instant::now();
    let options = DecodeOptions::default()
        .with_max_pixels(Some(MAX_PIXELS))
        .with_max_width(Some(1 << 14))
        .with_max_height(Some(1 << 14));
    let _ = oxideav_heif::probe(bytes);
    let _ = oxideav_heif::info(bytes);
    if let Ok(f) = HeifFile::parse(bytes) {
        let _ = oxideav_heif::miaf::check(&f, oxideav_heif::MiafProfile::Miaf);
        let _ = oxideav_heif::sequence::parse_movie(&f);
    }
    let decoded = oxideav_heif::decode_with(bytes, &options);
    if let Ok(img) = &decoded {
        assert!(
            u64::from(img.width()) * u64::from(img.height()) <= MAX_PIXELS,
            "{what}: a {}x{} picture came out of a {MAX_PIXELS}-pixel budget",
            img.width(),
            img.height()
        );
        img.validate()
            .unwrap_or_else(|e| panic!("{what}: decoded picture is inconsistent: {e}"));
    }
    if let Ok(frames) = oxideav_heif::decode_all_with(bytes, &options) {
        for f in &frames {
            assert!(
                u64::from(f.image.width()) * u64::from(f.image.height()) <= MAX_PIXELS,
                "{what}: decode_all went over the pixel budget"
            );
        }
    }
    let threaded = oxideav_heif::decode_with(bytes, &options.clone().with_threads(Some(3)));
    match (&decoded, &threaded) {
        (Ok(a), Ok(b)) => assert!(
            a.to_frame().ok() == b.to_frame().ok(),
            "{what}: the thread budget changed the picture"
        ),
        (Err(_), Err(_)) => {}
        _ => panic!("{what}: the thread budget changed whether the file decodes"),
    }
    registry_read(bytes);
    let took = started.elapsed();
    assert!(
        took < TIME_BOUND,
        "{what}: reading took {took:?} (bound {TIME_BOUND:?})"
    );
    decoded.is_ok()
}

/// The registry path: probe, demuxer, then a decoder for every
/// stream over its packets.
fn registry_read(bytes: &[u8]) {
    use oxideav_core::RuntimeContext;
    use std::io::Cursor;
    let mut ctx = RuntimeContext::new();
    oxideav_h265::register(&mut ctx);
    oxideav_av1::register(&mut ctx);
    oxideav_heif::register(&mut ctx);
    let mut cur = Cursor::new(bytes.to_vec());
    let Ok(name) = ctx.containers.probe_input(&mut cur, None) else {
        return;
    };
    let Ok(mut demuxer) =
        ctx.containers
            .open_demuxer(&name, Box::new(Cursor::new(bytes.to_vec())), &ctx.codecs)
    else {
        return;
    };
    let streams = demuxer.streams().to_vec();
    let mut decoders: Vec<_> = streams
        .iter()
        .map(|s| ctx.codecs.first_decoder(&s.params).ok())
        .collect();
    let mut packets = 0;
    while let Ok(packet) = demuxer.next_packet() {
        packets += 1;
        if packets > 4096 {
            break;
        }
        let Some(Some(d)) = decoders.get_mut(packet.stream_index as usize) else {
            continue;
        };
        if d.send_packet(&packet).is_ok() {
            let mut frames = 0;
            while d.receive_frame().is_ok() {
                frames += 1;
                if frames > 4096 {
                    break;
                }
            }
        }
    }
}

// ───────────────────────── the damage ─────────────────────────

/// Every cut point of a file: each box's start, header end and end,
/// one byte to either side of each, and the middle of each header.
fn cut_points(bytes: &[u8]) -> Vec<usize> {
    let mut cuts = vec![0, 1, 4, 7, 8, 9, 12, 16];
    for s in spans(bytes) {
        for p in [s.start, s.start + 4, s.body, s.end] {
            cuts.extend([p.saturating_sub(1), p, p + 1]);
        }
    }
    cuts.retain(|c| *c < bytes.len());
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

#[test]
fn truncation_at_every_box_boundary() {
    let mut files = fixture_files();
    files.extend(written_files());
    let (mut cuts_made, mut decoded_anyway) = (0usize, 0usize);
    for (name, bytes) in &files {
        assert!(
            read_everywhere(name, bytes) || name.contains("layered") || name.contains("vvc"),
            "{name}: the undamaged file does not decode"
        );
        for cut in cut_points(bytes) {
            cuts_made += 1;
            if read_everywhere(&format!("{name} cut at {cut}"), &bytes[..cut]) {
                decoded_anyway += 1;
            }
        }
    }
    println!(
        "{} files, {cuts_made} truncations, {decoded_anyway} still decode (the cut fell after the \
         primary's data)",
        files.len()
    );
    assert!(cuts_made > 1000, "the sweep found too few box boundaries");
}

#[test]
fn hostile_box_sizes() {
    let mut files = fixture_files();
    files.extend(written_files());
    let mut patched = 0usize;
    for (name, bytes) in &files {
        // The larger fixtures are covered by the truncation sweep; the
        // size sweep multiplies every box by seven patches.
        if bytes.len() > 64 * 1024 {
            continue;
        }
        for s in spans(bytes) {
            let size = (s.end - s.start) as u32;
            for hostile in [
                0u32,
                1,
                7,
                8,
                size.wrapping_sub(1),
                size.wrapping_add(1),
                size.wrapping_add(0x1000),
                0x7FFF_FFFF,
                0xFFFF_FFFF,
            ] {
                if hostile == size {
                    continue;
                }
                let mut b = bytes.clone();
                b[s.start..s.start + 4].copy_from_slice(&hostile.to_be_bytes());
                patched += 1;
                read_everywhere(&format!("{name} box at {} sized {hostile}", s.start), &b);
            }
        }
    }
    println!("{patched} hostile box sizes");
    assert!(patched > 1000);
}

/// Position of the body of the first box of `kind` (searched in the
/// flattened tree).
fn find_box(bytes: &[u8], kind: &[u8; 4]) -> Option<BoxSpan> {
    spans(bytes)
        .into_iter()
        .find(|s| &bytes[s.start + 4..s.start + 8] == kind)
}

#[test]
fn reference_loops_are_errors() {
    for (name, bytes) in written_files() {
        if !name.contains("grid") {
            continue;
        }
        let file = HeifFile::parse(&bytes).expect("written grid parses");
        let grid = file.primary_item().expect("primary").id;
        // The `iref` box of a written file is version 0: each child is
        // a SingleItemTypeReferenceBox — from_item_ID (16), count (16),
        // to_item_ID (16) × count (ISO/IEC 14496-12 8.11.12.2).
        let iref = find_box(&bytes, b"iref").expect("iref");
        assert_eq!(bytes[iref.body], 0, "{name}: iref version 0 expected");
        let mut at = iref.body + 4;
        let mut loops = Vec::new();
        while at + 12 <= iref.end {
            let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            let kind = &bytes[at + 4..at + 8];
            let from = u16::from_be_bytes(bytes[at + 8..at + 10].try_into().unwrap());
            let count = u16::from_be_bytes(bytes[at + 10..at + 12].try_into().unwrap());
            if kind == b"dimg" && u32::from(from) == grid && count > 0 {
                // (a) the grid is its own first tile.
                let mut own = bytes.clone();
                own[at + 12..at + 14].copy_from_slice(&from.to_be_bytes());
                loops.push(("grid of itself", own));
                // (b) every tile is the grid.
                let mut all = bytes.clone();
                for k in 0..count as usize {
                    all[at + 12 + 2 * k..at + 14 + 2 * k].copy_from_slice(&from.to_be_bytes());
                }
                loops.push(("grid of itself, every tile", all));
            }
            if (kind == b"auxl" || kind == b"thmb") && count > 0 {
                // (c) an auxiliary / thumbnail of itself.
                let mut own = bytes.clone();
                own[at + 12..at + 14].copy_from_slice(&from.to_be_bytes());
                loops.push(("auxiliary of itself", own));
                // (d) the primary is the auxiliary of its own auxiliary:
                // a two-item loop.
                let mut swap = bytes.clone();
                swap[at + 8..at + 10].copy_from_slice(&(grid as u16).to_be_bytes());
                swap[at + 12..at + 14].copy_from_slice(&from.to_be_bytes());
                loops.push(("auxiliary pointing back", swap));
            }
            if size < 8 {
                break;
            }
            at += size;
        }
        assert!(
            loops.len() >= 4,
            "{name}: the reference boxes were not found"
        );
        for (what, b) in loops {
            let label = format!("{name}: {what}");
            let decodes = read_everywhere(&label, &b);
            if what.starts_with("grid of itself") {
                assert!(!decodes, "{label}: a derivation loop decoded");
                let e = oxideav_heif::decode(&b).unwrap_err().to_string();
                assert!(
                    e.contains("cycle") || e.contains("itself") || e.contains("loop"),
                    "{label}: error does not name the loop: {e}"
                );
            }
        }
    }
}

#[test]
fn huge_declared_dimensions_over_tiny_data() {
    for (name, bytes) in written_files() {
        // Every `ispe` of the file declares 65 535 × 65 535, then
        // 2³¹ × 2³¹: the coded data is a few hundred bytes.
        for dim in [0xFFFFu32, 0x8000_0000, 0xFFFF_FFFF] {
            let mut b = bytes.clone();
            let mut patched = 0;
            for s in spans(&bytes) {
                if &bytes[s.start + 4..s.start + 8] == b"ispe" && s.end - s.body >= 12 {
                    b[s.body + 4..s.body + 8].copy_from_slice(&dim.to_be_bytes());
                    b[s.body + 8..s.body + 12].copy_from_slice(&dim.to_be_bytes());
                    patched += 1;
                }
            }
            if patched == 0 {
                // A low-overhead file has no `ispe`: its dimensions are
                // fields of the `mini` box.
                continue;
            }
            let started = Instant::now();
            let decodes = read_everywhere(&format!("{name}: ispe {dim}"), &b);
            assert!(
                !decodes,
                "{name}: a picture declared {dim}x{dim} decoded under a {MAX_PIXELS}-pixel budget"
            );
            assert!(started.elapsed() < Duration::from_secs(20));
        }
        // The grid descriptor's own output size (the `grid` item's
        // data: version, flags, rows-1, columns-1, width, height).
        if name.contains("grid") {
            let file = HeifFile::parse(&bytes).unwrap();
            let id = file.primary_item().unwrap().id;
            let data = file.item_data(id).unwrap().to_vec();
            let at = bytes
                .windows(data.len())
                .position(|w| w == data.as_slice())
                .expect("grid descriptor bytes");
            for (rows, cols) in [(255u8, 255u8), (0, 255), (255, 0)] {
                let mut b = bytes.clone();
                b[at + 2] = rows;
                b[at + 3] = cols;
                read_everywhere(&format!("{name}: grid {rows}x{cols}"), &b);
            }
            if data[1] & 1 == 0 && data.len() >= 8 {
                let mut b = bytes.clone();
                b[at + 4..at + 8].copy_from_slice(&[0xFF; 4]);
                assert!(
                    !read_everywhere(&format!("{name}: grid canvas 65535"), &b)
                        || MAX_PIXELS >= 65_535 * 65_535
                );
            }
        }
    }
}

#[test]
fn hostile_counts_in_item_tables() {
    for (name, bytes) in written_files() {
        // The entry counts of `iinf`, `iloc`, `ipma` and the reference
        // counts of `iref` raised to their field's ceiling over a file
        // of a few kilobytes: the tables must be sized by the bytes
        // that are there.
        for kind in [b"iinf", b"iloc", b"ipma", b"pitm", b"iref", b"ipco"] {
            let Some(s) = find_box(&bytes, kind) else {
                continue;
            };
            for at in s.body..(s.body + 24).min(s.end) {
                for v in [0x00u8, 0x7F, 0xFF] {
                    let mut b = bytes.clone();
                    b[at] = v;
                    read_everywhere(
                        &format!(
                            "{name}: {} byte {} = {v}",
                            String::from_utf8_lossy(kind),
                            at - s.body
                        ),
                        &b,
                    );
                }
            }
        }
    }
}

/// The files the sweeps damage are what their names say.
#[test]
fn written_inputs_are_what_they_say() {
    for (name, bytes) in written_files() {
        let img = oxideav_heif::decode(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        let frame = img.to_frame().unwrap();
        assert_eq!(frame.format.chroma, Chroma::Yuv420, "{name}");
        assert!(frame.format.has_alpha, "{name}: alpha kept");
    }
}
