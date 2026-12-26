//! The registry-gated half of the image-crate contract: `decode*`,
//! `decode_all`, `encode*` and the bridges to the framework's
//! `VideoFrame` / `PixelFormat`.
//!
//! HEIF pixels come from the HEVC / AV1 / AVC codec crates, which are
//! framework-only, so everything here needs the default-on `registry`
//! feature. The functions are the *one* implementation: the `"heif"`
//! framework decoder / encoder ([`crate::demux::HeifCodec`],
//! [`crate::encode::HeifEncoder`]) are thin adapters over them.

use std::io::{Read, Write};
use std::time::Duration;

use oxideav_core::{
    BlobKind, CodecId, CodecParameters, Error as CoreError, Frame as CoreFrame, MetadataBlob,
    Packet, TimeBase,
};

use crate::api::{
    ColorInfo, ColorRange, DecodeOptions, Frame, HeifImage, Metadata, PartialDecode, PixelFormat,
    RgbImage, RgbaImage, SkippedEntry,
};
use crate::compose::{apply_clap, attach_alpha_owned};
use crate::decode::{
    Attempt, DecodedImage, ItemDecoder, StreamShape, ToneMapOutput, adopt_stream_params,
    decode_item, frame_from_planes,
};
use crate::derived::build_graph;
use crate::encode::{
    EncodeOptions, SequenceInput, StillCodec, coded_depth, encode_sequence, encode_still_into,
    encode_still_owned, packed_bytes_to_planar, packed_bytes_to_planar_threads,
};
use crate::error::{HeifError, Result};
use crate::file::HeifFile;
use crate::image::{Chroma, HeifFrame, HeifPixelFormat, Plane};
use crate::layout::entry_layout;
use crate::props::Colr;
use crate::sequence::{MetadataTrackKind, Movie, SampleEntry, Track, parse_movie, sample_bytes};
use crate::writer::HeifWriter;

// ---------------------------------------------------------------------
// Decode
// ---------------------------------------------------------------------

/// Decode the primary image to its native layout, colour and metadata
/// filled from the file ([`DecodeOptions::default`]).
pub fn decode(bytes: &[u8]) -> Result<HeifImage> {
    decode_with(bytes, &DecodeOptions::default())
}

/// [`decode`] with limits, strictness and the HEIF selections of
/// `opts` (another item, the tone-mapped rendition, …).
pub fn decode_with(bytes: &[u8], opts: &DecodeOptions) -> Result<HeifImage> {
    opts.check_input(bytes.len())?;
    let file = HeifFile::parse_borrowed(bytes)?;
    decode_file(&file, opts)
}

/// [`decode_with`] over an already parsed file.
pub fn decode_file<D: AsRef<[u8]>>(file: &HeifFile<D>, opts: &DecodeOptions) -> Result<HeifImage> {
    Ok(HeifImage::from(decode_file_item(file, opts)?))
}

/// The item decode behind [`decode_file`], keeping the whole
/// [`DecodedImage`] (depth map, thumbnails, gain map, layers, typed
/// properties): limits and strictness of `opts` applied, the item
/// `opts.item_id` or the primary. A primary that cannot be decoded
/// falls back to the other members of its `altr` group, in group
/// order (HEIF §10.2.1: under any brand the primary item, or an
/// alternative, shall be processable — the `altr` semantics of
/// [`decode_all`]); an explicit `item_id` never falls back.
pub fn decode_file_item<D: AsRef<[u8]>>(
    file: &HeifFile<D>,
    opts: &DecodeOptions,
) -> Result<DecodedImage> {
    check_strict(file, opts)?;
    let id = match opts.item_id {
        Some(id) => id,
        None => file.primary_item()?.id,
    };
    let err = match decode_checked_item(file, id, opts) {
        Ok(img) => return Ok(img),
        Err(e) => e,
    };
    if opts.item_id.is_some() {
        return Err(err);
    }
    let Ok(meta) = file.meta() else {
        return Err(err);
    };
    for group in meta.groups_containing(id, b"altr") {
        for &alt in group.entity_ids.iter().filter(|&&alt| alt != id) {
            if let Ok(img) = decode_checked_item(file, alt, opts) {
                return Ok(img);
            }
        }
    }
    Err(err)
}

/// Decode `id` with the geometry limits of `opts` checked against the
/// item's announced output size before any pixel is produced.
fn decode_checked_item<D: AsRef<[u8]>>(
    file: &HeifFile<D>,
    id: u32,
    opts: &DecodeOptions,
) -> Result<DecodedImage> {
    decode_checked_item_sharing(file, id, opts, None)
}

/// [`decode_checked_item`] as one of several item decodes of `file`
/// that share the pictures behind its HEVC tile items.
fn decode_checked_item_sharing<D: AsRef<[u8]>>(
    file: &HeifFile<D>,
    id: u32,
    opts: &DecodeOptions,
    tile_pictures: Option<&crate::decode::TilePictures>,
) -> Result<DecodedImage> {
    let node = build_graph(file, id)?;
    let (w, h) = node.output_size()?;
    opts.check_dims(w, h)?;
    let mut decoder = item_decoder_for(opts);
    if let Some(t) = tile_pictures {
        decoder = decoder.with_tile_pictures(t);
    }
    let img = decode_item(file, id, decoder)?;
    // A tone-mapped reconstruction / layered output may differ from the
    // announced size (the tmap's own geometry): re-check what came out.
    opts.check_dims(img.frame.width, img.frame.height)?;
    Ok(img)
}

/// Decode the image band by band into `sink` — the bounded-memory
/// path for large pictures: `sink` receives the row a band starts at
/// and the band as a [`HeifImage`] of the full width (colour
/// information filled, metadata left to [`info`](crate::info) /
/// [`decode_file_item`]), top to bottom; the bands' planes one after
/// another are byte for byte what [`decode_with`] returns.
///
/// A picture stored as a `grid` of plain coded tiles (a phone's 12 MP
/// or 48 MP still) is decoded one tile row at a time, so the reader
/// never holds more than one row of tiles (plus the tiles in flight
/// under `opts.threads`, which decodes the tiles of a row in
/// parallel): a caller that scales, converts or stores each band and
/// drops it keeps the peak near one band whatever the picture's size.
/// Every other shape is decoded whole and delivered as one band
/// ([`BandedDecode::is_banded`](crate::decode::BandedDecode::is_banded)).
/// The limits and strictness of `opts` apply as in [`decode_with`];
/// the item is `opts.item_id` or the primary (no `altr` fall-back).
pub fn decode_bands_with<F>(
    bytes: &[u8],
    opts: &DecodeOptions,
    mut sink: F,
) -> Result<crate::decode::BandedDecode>
where
    F: FnMut(u32, HeifImage) -> Result<()>,
{
    opts.check_input(bytes.len())?;
    let file = HeifFile::parse_borrowed(bytes)?;
    check_strict(&file, opts)?;
    let id = match opts.item_id {
        Some(id) => id,
        None => file.primary_item()?.id,
    };
    let node = build_graph(&file, id)?;
    let (w, h) = node.output_size()?;
    opts.check_dims(w, h)?;
    // The colour of the picture [`decode_file_item`] reports: a tone
    // map shown as its base rendition carries the base's.
    let colour_node = match (&node.kind, opts.tone_mapped, node.inputs.first()) {
        (crate::derived::ImageKind::ToneMap(_), false, Some(base)) => base,
        _ => &node,
    };
    let color = ColorInfo::from_colr(&item_decoder(opts).colour_of(&file, colour_node).0);
    crate::decode::decode_item_bands(&file, id, item_decoder_for(opts), |y, band| {
        opts.check_dims(band.width, band.height)?;
        sink(y, HeifImage::from_frame(band, color, Metadata::default()))
    })
}

/// The [`ItemDecoder`] `opts` describe (direct codec factories),
/// without `opts.tile_resolver` (see [`item_decoder_for`]).
pub fn item_decoder(opts: &DecodeOptions) -> ItemDecoder<'static> {
    let mut d = ItemDecoder::direct().with_threads(opts.threads.unwrap_or(1));
    if opts.tone_mapped {
        d = d.with_tone_map(ToneMapOutput::Applied);
    }
    if opts.base_layer_fallback {
        d = d.base_layer_fallback();
    }
    d = d
        .with_irap_layers_only(opts.irap_layers_only)
        .with_unsignalled_colour(opts.unsignalled_colour);
    if let Some(n) = opts.reference_white_nits {
        d = d.with_reference_white(n);
    }
    d
}

/// [`item_decoder`] plus the external-tile resolver and the
/// decryptor of `opts`.
pub fn item_decoder_for(opts: &DecodeOptions) -> ItemDecoder<'_> {
    let mut d = item_decoder(opts);
    if let Some(r) = &opts.tile_resolver {
        d = d.with_tile_resolver(r.resolver());
    }
    if let Some(c) = &opts.decryptor {
        d = d
            .with_decryptor(c.cipher())
            .with_cenc_reading(opts.cenc_reading);
    }
    d
}

/// `strict`: a HEIF-family brand is required, and a MIAF-branded file
/// must pass the MIAF checks.
fn check_strict<D: AsRef<[u8]>>(file: &HeifFile<D>, opts: &DecodeOptions) -> Result<()> {
    if !opts.strict {
        return Ok(());
    }
    if !file.file_type.is_heif_family() {
        return Err(HeifError::invalid(
            "strict: ftyp declares no HEIF-family brand",
        ));
    }
    if file.file_type.has_brand(&crate::ftyp::BRAND_MIAF) {
        let report = crate::miaf::check(file, crate::miaf::MiafProfile::Miaf)?;
        if !report.is_conformant() {
            let first = &report.violations[0];
            return Err(HeifError::invalid(format!(
                "strict: {} MIAF violation(s); first: {} ({})",
                report.violations.len(),
                first.message,
                first.clause
            )));
        }
    }
    Ok(())
}

/// Decode the primary image straight to tightly packed 8-bit RGB
/// (alpha dropped).
pub fn decode_rgb8(bytes: &[u8]) -> Result<RgbImage> {
    let img = decode(bytes)?;
    Ok(RgbImage::new(img.width, img.height, img.to_rgb8()))
}

/// Decode the primary image straight to tightly packed 8-bit RGBA (the
/// alpha auxiliary when the item has one, opaque otherwise).
pub fn decode_rgba8(bytes: &[u8]) -> Result<RgbaImage> {
    let img = decode(bytes)?;
    Ok(RgbaImage::new(img.width, img.height, img.to_rgba8()))
}

/// Read a HEIF file to its end and [`decode`] it.
pub fn decode_from<R: Read>(mut r: R) -> Result<HeifImage> {
    let mut bytes = Vec::new();
    r.read_to_end(&mut bytes)?;
    decode(&bytes)
}

/// Every image of the file: the displayable image items first (the
/// primary, then the others by ascending item id; an `altr` group
/// yields its first decodable member), then every sample of every
/// image-sequence track in composition order, each with its display
/// duration from the track timing. Alpha auxiliaries (items and
/// tracks) are composed into their master's frame.
pub fn decode_all(bytes: &[u8]) -> Result<Vec<Frame>> {
    decode_all_with(bytes, &DecodeOptions::default())
}

/// [`decode_all`] with the limits / strictness / thread budget of
/// `opts` (`item_id` and `tone_mapped` are ignored: every displayable
/// item comes back as its base rendition).
pub fn decode_all_with(bytes: &[u8], opts: &DecodeOptions) -> Result<Vec<Frame>> {
    decode_all_inner(bytes, opts, None)
}

/// [`decode_all_with`] for a viewer that shows what it can: an entry
/// that does not decode — a displayable item none of whose `altr`
/// alternatives decodes, an image-sequence track one of whose samples
/// the codec refuses — is left out of `frames` and listed in `skipped`
/// with the error, instead of failing the whole file. The frames that
/// are returned are exactly the ones [`decode_all_with`] yields for
/// them (same order, pixels, metadata and delays; a track is all of
/// its frames or none). A file that does not parse, exceeds the input
/// limit or fails the `strict` check is still an error, and so is one
/// of which nothing decodes (the first entry's error).
pub fn decode_all_partial(bytes: &[u8], opts: &DecodeOptions) -> Result<PartialDecode> {
    let mut skipped = Vec::new();
    let frames = decode_all_inner(bytes, opts, Some(&mut skipped))?;
    Ok(PartialDecode::new(frames, skipped))
}

/// What one entry of the display order decodes to: the item shown and
/// its image, `None` for an entry without alternatives, or the error
/// of the first alternative when none decodes.
type EntryOutcome = Result<Option<(u32, HeifImage)>>;

/// One entry of the display order: its first alternative that decodes.
fn decode_entry<D: AsRef<[u8]>>(
    file: &HeifFile<D>,
    alternatives: &[u32],
    opts: &DecodeOptions,
    tile_pictures: &crate::decode::TilePictures,
) -> EntryOutcome {
    let mut first_err = None;
    for &id in alternatives {
        match decode_checked_item_sharing(file, id, opts, Some(tile_pictures)) {
            Ok(img) => return Ok(Some((id, HeifImage::from(img)))),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    first_err.map_or(Ok(None), Err)
}

/// [`decode_entry`] for every entry on `workers` threads, in entry
/// order. Entries are taken in order; with `stop_on_error` no entry is
/// started after one has failed (those stay `None` — they all follow
/// the failed entry, whose error the caller returns).
fn decode_entries_parallel<D: AsRef<[u8]> + Sync>(
    file: &HeifFile<D>,
    entries: &[Vec<u32>],
    opts: &DecodeOptions,
    tile_pictures: &crate::decode::TilePictures,
    workers: usize,
    stop_on_error: bool,
) -> Vec<Option<EntryOutcome>> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let slots: Vec<Mutex<Option<EntryOutcome>>> =
        entries.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    if stop_on_error && failed.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(alternatives) = entries.get(i) else {
                        break;
                    };
                    let outcome = decode_entry(file, alternatives, opts, tile_pictures);
                    if outcome.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    if let Ok(mut slot) = slots[i].lock() {
                        *slot = Some(outcome);
                    }
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|s| s.into_inner().unwrap_or(None))
        .collect()
}

fn decode_all_inner(
    bytes: &[u8],
    opts: &DecodeOptions,
    mut skipped: Option<&mut Vec<SkippedEntry>>,
) -> Result<Vec<Frame>> {
    opts.check_input(bytes.len())?;
    let file = HeifFile::parse_borrowed(bytes)?;
    check_strict(&file, opts)?;
    let mut frames = Vec::new();
    if let Ok(meta) = file.meta() {
        let primary = file.primary_item().ok().map(|i| i.id);
        let mut entries = meta.display_order();
        entries.sort_by_key(|e| {
            (
                !primary.map(|p| e.contains(&p)).unwrap_or(false),
                e.first().copied().unwrap_or(u32::MAX),
            )
        });
        // The primary comes first even when the display order leaves
        // it out (a thumbnail named by `pitm`, conformance C005): the
        // viewer's own picture, then the other masters.
        if let Some(p) = primary
            && !entries.iter().any(|e| e.contains(&p))
        {
            entries.insert(0, vec![p]);
        }
        // Under a thread budget the entries of a collection decode as
        // ordered parallel jobs (a burst of single-item pictures has
        // nothing else to spend the budget on); one entry at a time
        // otherwise, each with the whole budget.
        // The tile items of one picture, shown as entries of their
        // own, share one decode of it.
        let tile_pictures = crate::decode::TilePictures::new();
        let budget = opts.threads.unwrap_or(1).max(1);
        let workers = budget.min(entries.len());
        let mut outcomes = if workers > 1 {
            let per_entry = opts.clone().with_threads(Some((budget / workers).max(1)));
            decode_entries_parallel(
                &file,
                &entries,
                &per_entry,
                &tile_pictures,
                workers,
                skipped.is_none(),
            )
        } else {
            Vec::new()
        }
        .into_iter();
        for alternatives in entries {
            let outcome = match outcomes.next() {
                Some(o) => o,
                None => Some(decode_entry(&file, &alternatives, opts, &tile_pictures)),
            };
            match outcome {
                Some(Ok(Some((id, image)))) => {
                    frames.push(Frame::new(image, None, Some(id), None));
                }
                Some(Err(e)) => match skipped.as_deref_mut() {
                    Some(list) => list.push(SkippedEntry::new(alternatives, None, e)),
                    None => return Err(e),
                },
                // An entry without alternatives; or one the workers
                // never started, which only follows a failed entry.
                Some(Ok(None)) | None => {}
            }
        }
    }
    if let Some(movie) = parse_movie(&file)? {
        for track in crate::api::sequence_tracks_of(&movie, opts.all_tracks) {
            match decode_track(&file, &movie, track, opts) {
                Ok(f) => frames.extend(f),
                Err(e) => match skipped.as_deref_mut() {
                    Some(list) => {
                        list.push(SkippedEntry::new(Vec::new(), Some(track.track_id), e));
                    }
                    None => return Err(e),
                },
            }
        }
    }
    if frames.is_empty() {
        let first = skipped.and_then(|list| (!list.is_empty()).then(|| list.remove(0).error));
        return Err(first.unwrap_or_else(|| {
            HeifError::invalid("file carries neither image items nor image-sequence tracks")
        }));
    }
    Ok(frames)
}

/// Codec parameters of a visual sample entry (`hvcC` / `av1C` / `avcC`
/// as `extradata`).
fn track_params(entry: &SampleEntry, layout: HeifPixelFormat) -> Result<CodecParameters> {
    let (id, extradata) = match &entry.entry_type {
        b"hvc1" | b"hev1" => (
            crate::decode::CODEC_ID_HEVC,
            entry.hvcc.as_ref().map(|h| h.raw.clone()),
        ),
        b"av01" => (
            crate::decode::CODEC_ID_AV1,
            entry.av1c.as_ref().map(|a| a.raw.clone()),
        ),
        b"avc1" | b"avc3" => (
            crate::decode::CODEC_ID_AVC,
            entry.avcc.as_ref().map(|a| a.raw.clone()),
        ),
        b"vvc1" | b"vvi1" => (
            crate::decode::CODEC_ID_VVC,
            entry.vvcc.as_ref().map(|v| v.to_bytes()),
        ),
        other => {
            return Err(HeifError::unsupported(format!(
                "sample entry type {}",
                crate::boxes::fourcc_str(other)
            )));
        }
    };
    let mut params = CodecParameters::video(CodecId::new(id));
    params.extradata = extradata.unwrap_or_default();
    params.width = Some(entry.width as u32);
    params.height = Some(entry.height as u32);
    params.pixel_format = layout.to_core();
    Ok(params)
}

/// Decode every sample of `track` through one codec instance; the
/// pictures come back in output (composition) order with the sample
/// durations (in track timescale units) they display for.
fn decode_samples<D: AsRef<[u8]>>(
    file: &HeifFile<D>,
    track: &Track,
    opts: &DecodeOptions,
) -> Result<(Vec<HeifFrame>, Vec<u32>, Option<oxideav_core::ColorSignal>)> {
    let entry = track
        .primary_entry()
        .ok_or_else(|| HeifError::invalid(format!("track {}: no sample entry", track.track_id)))?;
    let layout = entry_layout(entry).ok_or_else(|| {
        HeifError::unsupported(format!(
            "track {}: sample entry without a known decoder configuration",
            track.track_id
        ))
    })?;
    let (w, h) = (entry.width as u32, entry.height as u32);
    opts.check_dims(w, h)?;
    let params = track_params(entry, layout)?;
    let time_base = TimeBase::new(1, track.timescale.max(1) as i64);
    // One implementation decodes the whole track. The candidates are
    // walked as `ItemDecoder::with_registry` documents: one that fails
    // before its first picture hands the track over to the next, from
    // the first sample; after a picture the implementation is kept
    // and its error stands.
    let (out, signal) = item_decoder(opts).decode_through(&params, true, None, |mut dec, _| {
        let mut out: Vec<HeifFrame> = Vec::with_capacity(track.samples.len());
        let mut shape: StreamShape = (layout, Some((w, h)));
        let verdict = |out: &[HeifFrame], e: HeifError| {
            if out.is_empty() {
                Attempt::Next(e)
            } else {
                Attempt::Stop(e)
            }
        };
        for (i, s) in track.samples.iter().enumerate() {
            let data = sample_bytes(file, s)
                .map_err(|e| verdict(&out, e))?
                .to_vec();
            let pkt = Packet::new(0, time_base, data)
                .with_pts(s.pts() as i64)
                .with_keyframe(s.is_sync);
            dec.send_packet(&pkt).map_err(|e| {
                verdict(
                    &out,
                    HeifError::invalid(format!(
                        "track {} sample {i}: decoder rejected the sample: {e}",
                        track.track_id
                    )),
                )
            })?;
            drain_track(dec.as_mut(), &mut shape, opts, track.track_id, &mut out)
                .map_err(|e| verdict(&out, e))?;
        }
        dec.flush().map_err(|e| {
            verdict(
                &out,
                HeifError::invalid(format!("track {}: flush: {e}", track.track_id)),
            )
        })?;
        drain_track(dec.as_mut(), &mut shape, opts, track.track_id, &mut out)
            .map_err(|e| verdict(&out, e))?;
        // What the bitstream says of its own colour (VUI / sequence
        // header), for a sample entry without a `colr`.
        let signal = dec.output_params().map(|p| p.color_signal);
        Ok((out, signal))
    })?;
    // Durations in composition order.
    let mut by_pts: Vec<(u64, u32)> = track
        .samples
        .iter()
        .map(|s| (s.pts(), s.duration))
        .collect();
    by_pts.sort_by_key(|(pts, _)| *pts);
    let durations = by_pts.into_iter().map(|(_, d)| d).collect();
    Ok((out, durations, signal))
}

/// Pull every picture `dec` has ready into `out`, read at `shape` —
/// the sample entry's layout and size until the codec announces a
/// mid-stream change with a `Frame::StreamParams` event (oxideav-core
/// 0.1.43), which re-shapes the pictures after it (its size checked
/// against the decode limits) and is never a picture itself.
fn drain_track(
    dec: &mut dyn oxideav_core::Decoder,
    shape: &mut StreamShape,
    opts: &DecodeOptions,
    track_id: u32,
    out: &mut Vec<HeifFrame>,
) -> Result<()> {
    loop {
        match dec.receive_frame() {
            Ok(CoreFrame::Video(v)) => out.push(frame_from_planes(v, shape.0, shape.1, track_id)?),
            Ok(CoreFrame::StreamParams(p)) => {
                adopt_stream_params(&p, shape);
                if let Some((w, h)) = shape.1 {
                    opts.check_dims(w, h)?;
                }
            }
            Ok(_) => {}
            Err(CoreError::NeedMore) | Err(CoreError::Eof) => return Ok(()),
            Err(e) => {
                return Err(HeifError::invalid(format!(
                    "track {track_id}: decode failed: {e}"
                )));
            }
        }
    }
}

/// The colour description of a track's pictures: the sample entry's
/// `nclx` `colr`; without one, what the bitstream signals (ISO/IEC
/// 14496-12 §12.1.5.1: the box over-rides the information in the
/// bitstream — which therefore stands when there is no box), each
/// code point it leaves unspecified taken from the MIAF §7.3.6.4
/// default. A bitstream that names no range is limited range when its
/// codec infers the absent flag that way (`inferred_limited`: HEVC and
/// AVC — H.265 E.3.1, H.264 E.2.1), else the default's full range.
fn track_color(
    colrs: &[Colr],
    bitstream: Option<&oxideav_core::ColorSignal>,
    inferred_limited: bool,
) -> ColorInfo {
    if let Some(colr) = colrs.iter().find(|c| matches!(c, Colr::Nclx { .. })) {
        return ColorInfo::from_colr(colr);
    }
    match bitstream {
        Some(signal) => {
            ColorInfo::from_colr(&crate::decode::colr_of_signal(signal, inferred_limited))
        }
        None => ColorInfo::from_colr(&Colr::MIAF_DEFAULT),
    }
}

/// The frames of one image-sequence track (its alpha track composed
/// in, its sample entry's `clap` applied, then the track header's
/// rotation / mirror).
fn decode_track<D: AsRef<[u8]>>(
    file: &HeifFile<D>,
    movie: &Movie,
    track: &Track,
    opts: &DecodeOptions,
) -> Result<Vec<Frame>> {
    let entry = track
        .primary_entry()
        .ok_or_else(|| HeifError::invalid(format!("track {}: no sample entry", track.track_id)))?;
    let (pictures, durations, signal) = decode_samples(file, track, opts)?;
    let alpha = match movie.alpha_track_of(track.track_id) {
        Some(a) => {
            let mut planes = decode_samples(file, a, opts)?.0;
            // The alpha entry's draft alpha information box names the
            // opaque / transparent sample values.
            if let Some(info) = a.primary_entry().and_then(|e| e.alpha_information()) {
                for p in &mut planes {
                    crate::compose::normalise_alpha(p, &info);
                }
            }
            Some(planes)
        }
        None => None,
    };
    let inferred_limited = entry_layout(entry).is_some()
        && matches!(
            &entry.entry_type,
            b"hvc1" | b"hev1" | b"hvc2" | b"hev2" | b"avc1" | b"avc3"
        );
    let color = track_color(&entry.colr, signal.as_ref(), inferred_limited);
    // The sequence-level metadata (HEIF §8.3: the track's MetaBox) on
    // every frame, refined per frame by the time-parallel samples of
    // the Exif / XMP metadata tracks describing this track.
    let (seq_exif, seq_xmp) = track.sequence_metadata(file);
    let metadata = Metadata::new(
        entry.colr.iter().find_map(|c| match c {
            Colr::Icc { profile, .. } => Some(profile.clone()),
            _ => None,
        }),
        seq_exif,
        seq_xmp,
        None,
    );
    let metadata_tracks: Vec<(&Track, MetadataTrackKind)> = movie
        .metadata_tracks_of(track.track_id)
        .into_iter()
        .filter_map(|m| m.metadata_kind().map(|k| (m, k)))
        .collect();
    let mut pts_sorted: Vec<u64> = track.samples.iter().map(|s| s.pts()).collect();
    pts_sorted.sort_unstable();
    let timescale = track.timescale.max(1) as u64;
    let mut frames = Vec::with_capacity(pictures.len());
    let mut alpha = alpha.map(|a| a.into_iter());
    let orientation = track.orientation();
    for (i, mut pic) in pictures.into_iter().enumerate() {
        if let Some(plane) = alpha.as_mut().and_then(|a| a.next()) {
            pic = attach_alpha_owned(pic, plane)?;
        }
        let mut metadata = metadata.clone();
        if let Some(pts) = pts_sorted.get(i) {
            for (m, kind) in &metadata_tracks {
                let Some(bytes) = m
                    .sample_index_at(*pts, track.timescale)
                    .and_then(|j| m.samples.get(j))
                    .and_then(|s| sample_bytes(file, s).ok())
                else {
                    continue;
                };
                match kind {
                    MetadataTrackKind::Exif => {
                        if let Ok(payload) = crate::meta::exif_payload(bytes) {
                            metadata.exif = Some(payload);
                        }
                    }
                    _ => metadata.xmp = Some(bytes.to_vec()),
                }
            }
        }
        if let Some(clap) = &entry.clap {
            pic = apply_clap(&pic, clap)?;
        }
        // The track header's matrix (HEIF §7.2.1: a mirror and / or a
        // rotation by a multiple of 90°, which readers shall support),
        // after the clean aperture (its NOTE 2). A matrix outside the
        // permitted set is left unapplied.
        if let Some(o) = orientation {
            if o.mirror {
                pic = crate::compose::apply_imir(&pic, &crate::props::Imir::new(1))?;
            }
            if o.rotation & 3 != 0 {
                pic = crate::compose::apply_irot(&pic, &crate::props::Irot::new(o.rotation))?;
            }
        }
        let delay = durations.get(i).map(|d| {
            let d = *d as u64;
            Duration::new(
                d / timescale,
                ((d % timescale) * 1_000_000_000 / timescale) as u32,
            )
        });
        frames.push(Frame::new(
            HeifImage::from_frame(pic, color, metadata),
            delay,
            None,
            Some(track.track_id),
        ));
    }
    Ok(frames)
}

impl From<DecodedImage> for HeifImage {
    /// The output image with the item's colour information and
    /// metadata (depth map, thumbnails, gain map and layers are left
    /// behind: hold the [`DecodedImage`] for those).
    fn from(d: DecodedImage) -> Self {
        let color = ColorInfo::from_colr(&d.nclx);
        let metadata = Metadata::new(d.icc_profile, d.exif, d.xmp.map(String::into_bytes), None);
        HeifImage::from_frame(d.frame, color, metadata)
    }
}

// ---------------------------------------------------------------------
// Encode
// ---------------------------------------------------------------------

/// Encode `image` as a complete HEIF (or AVIF, per
/// [`EncodeOptions::codec`]) file. Planar YCbCr / grey images are coded
/// in the codec's layout (HEVC: 4:2:0 at the coded depth; AV1: the
/// image's own chroma layout); the image's [`HeifImage::color`] is
/// written as the `colr` (code points left unspecified fall back to
/// `opts.colr`). Packed `Rgb24` / `Rgba` and planar `Gbrp*` images are
/// converted to YCbCr through `opts.colr`'s matrix (an AV1 `Gbrp*`
/// image at ≤ 12 bits is coded as-is with the identity matrix); the
/// alpha channel becomes the alpha auxiliary item. [`HeifImage::metadata`]
/// is embedded unless `opts` carries its own.
pub fn encode(image: &HeifImage, opts: &EncodeOptions) -> Result<Vec<u8>> {
    image.validate()?;
    if image.format.is_packed() {
        let plane = &image.planes[0];
        return encode_packed_bytes(
            image.width,
            image.height,
            image.format,
            plane.stride,
            &plane.data,
            &image.color,
            &image.metadata,
            opts,
        );
    }
    // A planar YCbCr / grey picture already in its coding layout that
    // is coded as tiles: the tiles are cut from the caller's planes,
    // no copy of the picture is made.
    if !image.format.is_planar_rgb()
        && let Ok(format) = crate::image::HeifPixelFormat::try_from(image.format)
    {
        let colr = effective_colr(&image.color, image.format, opts);
        let opts = effective_options(&image.metadata, colr, opts);
        let view = crate::encode::PlanesRef::new(image.width, image.height, format, &image.planes);
        if let Some(bytes) = crate::encode::encode_still_in_place(view, &opts)? {
            return Ok(bytes);
        }
    }
    encode_owned(image.clone(), opts)
}

/// Encode `frames` as one file — the mirror of [`decode_all`]. Frames
/// without a `delay` become image items (the first is the primary, the
/// rest a burst in order; one delay-less frame is exactly [`encode`]);
/// frames with a `delay` become the samples of an image-sequence track
/// (timescale 1000, every sample a sync sample, an alpha track when the
/// pictures carry alpha), all sharing frame 0's geometry, codec and
/// coding layout. Both kinds may be mixed, as [`decode_all`] returns
/// them. Each image's `color` / `metadata` are written as for a still
/// (item frames: per item; sequence frames: the first picture's `colr`
/// / ICC on the sample entry).
///
/// `decode_all(encode_all(frames)) == frames` (planes, colour, delays)
/// holds for planar `Yuv420P` frames coded with the lossless HEVC mode
/// (`with_hevc_mode("pcm")`); the lossy defaults preserve geometry,
/// delays and colour. Sequence frames read back with `track_id`
/// `Some(1)` and item frames with their `item_id`.
pub fn encode_all(frames: &[Frame], opts: &EncodeOptions) -> Result<Vec<u8>> {
    if frames.is_empty() {
        return Err(HeifError::invalid("encode_all needs at least one frame"));
    }
    if let [single] = frames
        && single.delay.is_none()
    {
        return encode(&single.image, opts);
    }
    let mut still: Option<HeifWriter> = None;
    for f in frames.iter().filter(|f| f.delay.is_none()) {
        let (frame, o) = prepare_item(&f.image, opts)?;
        let first = still.is_none();
        let w = still.get_or_insert_with(HeifWriter::new);
        let id = encode_still_into(w, &frame, &o)?;
        if first {
            w.set_primary(id);
        }
    }
    // The timed pictures are prepared (converted to their coding
    // layout) by the sequence encoder's workers, one in flight each.
    let timed: Vec<(&Frame, Duration)> = frames
        .iter()
        .filter_map(|f| f.delay.map(|d| (f, d)))
        .collect();
    match (timed.is_empty(), still) {
        (true, Some(w)) => w.write_to_vec(),
        (true, None) => unreachable!("frames are non-empty"),
        (false, still) => encode_sequence(
            timed.len(),
            opts.workers(),
            |i| {
                let (f, d) = timed[i];
                let (frame, o) = prepare_item(&f.image, opts)?;
                Ok(SequenceInput {
                    frame,
                    opts: o,
                    duration_ms: u32::try_from(d.as_millis()).unwrap_or(u32::MAX),
                })
            },
            still,
        ),
    }
}

/// The planar frame [`encode`] codes for `image` (packed RGB converted
/// through the effective `colr`, planar RGB converted or kept per the
/// codec, YCbCr / grey copied) plus the options carrying the image's
/// colour and metadata.
fn prepare_item(image: &HeifImage, opts: &EncodeOptions) -> Result<(HeifFrame, EncodeOptions)> {
    image.validate()?;
    let colr = effective_colr(&image.color, image.format, opts);
    let opts = effective_options(&image.metadata, colr.clone(), opts);
    if image.format.is_packed() {
        let plane = &image.planes[0];
        let bpp = image.format.packed_bytes_per_pixel().unwrap_or(4);
        let (colr, opts, target) = packed_coding(colr, opts, image.format == PixelFormat::Rgba)?;
        let frame = packed_bytes_to_planar(
            &plane.data,
            plane.stride,
            image.width,
            image.height,
            bpp,
            [0, 1, 2, 3],
            false,
            false,
            &colr,
            target,
        )?;
        return Ok((frame, opts));
    }
    let planar = image.to_frame()?;
    if image.format.is_planar_rgb() {
        let identity = identity_colr(&colr);
        if keeps_planar_rgb(&opts, planar.format.bit_depth) {
            let opts = EncodeOptions {
                colr: identity,
                ..opts
            };
            return Ok((planar, opts));
        }
        let rgb = crate::rgb::to_rgb(&planar, Some(&identity))?;
        drop(planar);
        let ycc = crate::rgb::from_rgb(&rgb, Some(&opts.colr), Chroma::Yuv444)?;
        drop(rgb);
        let target = planar_rgb_target_chroma(&opts);
        let ycc = if target == Chroma::Yuv444 {
            ycc
        } else {
            let converted = crate::encode::to_layout(&ycc, target, ycc.format.bit_depth)?;
            match ycc.alpha_as_frame() {
                Some(a) => converted.with_alpha_plane(&a)?,
                None => converted,
            }
        };
        return Ok((ycc, opts));
    }
    Ok((planar, opts))
}

/// [`encode`] taking the image by value: a planar image already in the
/// coding layout is handed to the codec without a copy of its planes.
pub fn encode_owned(image: HeifImage, opts: &EncodeOptions) -> Result<Vec<u8>> {
    image.validate()?;
    let colr = effective_colr(&image.color, image.format, opts);
    let opts = effective_options(&image.metadata, colr.clone(), opts);
    if image.format.is_packed() {
        return encode(&image, &opts);
    }
    if image.format.is_planar_rgb() {
        // Planar RGB in: AV1 codes the G, B, R planes as a 4:4:4 item
        // with `matrix_coefficients = 0` (H.273 identity, no conversion
        // — lossless stays lossless), and so does lossless HEVC
        // (`pcm`); lossy HEVC, which codes 4:2:0, converts through the
        // configured matrix first.
        let planar = image.into_frame()?;
        let identity = identity_colr(&colr);
        return if keeps_planar_rgb(&opts, planar.format.bit_depth) {
            let opts = EncodeOptions {
                colr: identity,
                ..opts
            };
            encode_still_owned(planar, &opts)
        } else {
            let rgb = crate::rgb::to_rgb(&planar, Some(&identity))?;
            drop(planar);
            let ycc = crate::rgb::from_rgb(&rgb, Some(&opts.colr), Chroma::Yuv444)?;
            drop(rgb);
            let target = planar_rgb_target_chroma(&opts);
            let ycc = if target == Chroma::Yuv444 {
                ycc
            } else {
                let converted = crate::encode::to_layout(&ycc, target, ycc.format.bit_depth)?;
                match ycc.alpha_as_frame() {
                    Some(a) => converted.with_alpha_plane(&a)?,
                    None => converted,
                }
            };
            encode_still_owned(ycc, &opts)
        };
    }
    encode_still_owned(image.into_frame()?, &opts)
}

/// Encode tightly packed 8-bit RGB (`3 × width × height` bytes) at the
/// production defaults of `opts`: HEVC 4:2:0 (AV1 keeps
/// [`EncodeOptions::chroma`]) through `opts.colr`'s matrix and range.
pub fn encode_rgb8(width: u32, height: u32, rgb: &[u8], opts: &EncodeOptions) -> Result<Vec<u8>> {
    encode_packed_bytes(
        width,
        height,
        PixelFormat::Rgb24,
        width as usize * 3,
        rgb,
        &ColorInfo::srgb(),
        &Metadata::default(),
        opts,
    )
}

/// Encode tightly packed 8-bit RGBA (`4 × width × height` bytes); the
/// alpha channel becomes the alpha auxiliary item.
pub fn encode_rgba8(width: u32, height: u32, rgba: &[u8], opts: &EncodeOptions) -> Result<Vec<u8>> {
    encode_packed_bytes(
        width,
        height,
        PixelFormat::Rgba,
        width as usize * 4,
        rgba,
        &ColorInfo::srgb(),
        &Metadata::default(),
        opts,
    )
}

/// [`encode`] into a writer.
pub fn encode_to<W: Write>(image: &HeifImage, opts: &EncodeOptions, mut w: W) -> Result<()> {
    let bytes = encode(image, opts)?;
    w.write_all(&bytes)?;
    Ok(())
}

/// The packed path shared by [`encode`], [`encode_rgb8`] /
/// [`encode_rgba8`] and the framework encoder: packed 8-bit RGB(A)
/// rows straight into the coding layout, row pair by row pair.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_packed_bytes(
    width: u32,
    height: u32,
    format: PixelFormat,
    stride: usize,
    data: &[u8],
    color: &ColorInfo,
    metadata: &Metadata,
    opts: &EncodeOptions,
) -> Result<Vec<u8>> {
    let bpp = format.packed_bytes_per_pixel().ok_or_else(|| {
        HeifError::unsupported(format!("{format:?} is not a packed 8-bit RGB layout"))
    })?;
    if width == 0 || height == 0 {
        return Err(HeifError::invalid("zero-sized image"));
    }
    let row = width as usize * bpp;
    if stride < row || data.len() < stride * (height as usize - 1) + row {
        return Err(HeifError::invalid(format!(
            "{} bytes at stride {stride} for {width}x{height}x{bpp}",
            data.len()
        )));
    }
    let colr = effective_colr(color, format, opts);
    let opts = effective_options(metadata, colr.clone(), opts);
    let (colr, opts, target) = packed_coding(colr, opts, format == PixelFormat::Rgba)?;
    let frame = packed_bytes_to_planar_threads(
        data,
        stride,
        width,
        height,
        bpp,
        [0, 1, 2, 3],
        false,
        false,
        &colr,
        target,
        opts.workers(),
    )?;
    encode_still_owned(frame, &opts)
}

/// The colour information and coding layout a packed 8-bit RGB(A)
/// source is converted to: under a lossless mode ([`lossless_mode`])
/// at full range the identity matrix and 4:4:4 — the G, B, R planes as
/// they are, so `decode(encode(rgb)) == rgb` — otherwise
/// [`packed_target`]'s layout through the effective `colr` (an
/// explicitly limited range asks for that YCbCr conversion).
pub(crate) fn packed_coding(
    colr: Colr,
    opts: EncodeOptions,
    alpha: bool,
) -> Result<(Colr, EncodeOptions, HeifPixelFormat)> {
    if lossless_mode(&opts) && full_range(&colr) {
        let identity = identity_colr(&colr);
        let opts = EncodeOptions {
            colr: identity.clone(),
            ..opts
        };
        let target = HeifPixelFormat::new(Chroma::Yuv444, 8, alpha)?;
        return Ok((identity, opts, target));
    }
    let target = packed_target(&opts, false, 8, alpha)?;
    Ok((colr, opts, target))
}

/// The configured coding is lossless: HEVC / AVC / VVC `pcm`, or AV1
/// without a quality (`mode=pcm`) / at quality 100.
pub(crate) fn lossless_mode(opts: &EncodeOptions) -> bool {
    match opts.codec {
        StillCodec::Hevc | StillCodec::Avc | StillCodec::Vvc => opts.hevc_mode == "pcm",
        StillCodec::Av1 => !matches!(opts.av1_quality, Some(q) if q < 100),
    }
}

/// A planar RGB source of `depth` bits is coded as it is — a 4:4:4
/// item with `matrix_coefficients = 0` (H.273 identity) — rather than
/// converted to YCbCr: always by AV1, and by HEVC in its lossless mode
/// at full range (both ≤ 12 bits; deeper sources convert at the coded
/// depth, and an explicitly limited range asks for the YCbCr
/// conversion).
pub(crate) fn keeps_planar_rgb(opts: &EncodeOptions, depth: u8) -> bool {
    depth <= 12
        && (opts.codec == StillCodec::Av1 || (lossless_mode(opts) && full_range(&opts.colr)))
}

/// `colr` describes full-range samples (an ICC / absent description
/// counts as full: the MIAF default).
fn full_range(colr: &Colr) -> bool {
    !matches!(
        colr,
        Colr::Nclx {
            full_range: false,
            ..
        }
    )
}

/// `colr` with the identity matrix and full range (the RGB planes'
/// own description), keeping its primaries / transfer (BT.709 / sRGB
/// for an ICC or absent description).
pub(crate) fn identity_colr(colr: &Colr) -> Colr {
    let (p, t) = match colr {
        Colr::Nclx {
            primaries,
            transfer,
            ..
        } => (*primaries, *transfer),
        _ => (1, 13),
    };
    Colr::Nclx {
        primaries: p,
        transfer: t,
        matrix: 0,
        full_range: true,
    }
}

/// The coding layout a packed source of `depth` bits is converted to
/// for the configured codec: [`EncodeOptions::chroma`] (4:2:0 by
/// default, 4:4:4 on request) — monochrome for a packed grey source
/// (4:2:0 with neutral chroma on AVC, its encoder's grey line) — at
/// the coded depth (VVC: at most 10 bits). With the source's alpha.
#[doc(hidden)]
pub fn packed_target(
    opts: &EncodeOptions,
    grey: bool,
    depth: u8,
    alpha: bool,
) -> Result<HeifPixelFormat> {
    let coded = match opts.codec {
        StillCodec::Vvc => {
            opts.vvc_coded_format(HeifPixelFormat::new(Chroma::Yuv420, depth, false)?)?
                .bit_depth
        }
        _ => coded_depth(depth, opts.hevc_depth)?,
    };
    let chroma = match opts.codec {
        StillCodec::Hevc | StillCodec::Av1 | StillCodec::Vvc if grey => Chroma::Mono,
        _ => opts.chroma.unwrap_or(Chroma::Yuv420),
    };
    HeifPixelFormat::new(chroma, coded, alpha)
}

/// The chroma sampling a planar RGB source is converted to when the
/// codec does not keep it as an identity-matrix item: AV1 converts to
/// 4:4:4 (it codes any sampling; a 16-bit RGB source becomes 4:4:4 at
/// the coded depth), HEVC, AVC and VVC to [`EncodeOptions::chroma`]
/// (4:2:0 by default, as a packed RGB source).
pub(crate) fn planar_rgb_target_chroma(opts: &EncodeOptions) -> Chroma {
    match opts.codec {
        StillCodec::Av1 => Chroma::Yuv444,
        StillCodec::Hevc | StillCodec::Avc | StillCodec::Vvc => {
            opts.chroma.unwrap_or(Chroma::Yuv420)
        }
    }
}

/// The `colr` an image is written with: `opts.colr` (the MIAF default
/// unless configured) refined by the image's colour description — code
/// points that are not "unspecified" (2) replace the defaults, a
/// specified range replaces the default range. For packed / planar RGB
/// sources the image's matrix describes RGB, not the YCbCr the encoder
/// derives, so only primaries / transfer / range are taken.
pub(crate) fn effective_colr(color: &ColorInfo, format: PixelFormat, opts: &EncodeOptions) -> Colr {
    let rgb_source = format.is_packed() || format.is_planar_rgb();
    let Colr::Nclx {
        primaries,
        transfer,
        matrix,
        full_range,
    } = &opts.colr
    else {
        return opts.colr.clone();
    };
    let pick = |code: u8, default: u16| if code == 2 { default } else { code as u16 };
    let range = match color.range {
        ColorRange::Full => true,
        ColorRange::Limited => false,
        _ => *full_range,
    };
    Colr::Nclx {
        primaries: pick(color.primaries, *primaries),
        transfer: pick(color.transfer, *transfer),
        matrix: if rgb_source || color.matrix == 0 {
            *matrix
        } else {
            pick(color.matrix, *matrix)
        },
        full_range: range,
    }
}

/// `opts` with the effective `colr` and the image's metadata where
/// `opts` carries none.
pub(crate) fn effective_options(
    metadata: &Metadata,
    colr: Colr,
    opts: &EncodeOptions,
) -> EncodeOptions {
    let mut o = opts.clone();
    o.colr = colr;
    if o.icc_profile.is_none() {
        o.icc_profile = metadata.icc.clone();
    }
    if o.exif.is_none() {
        o.exif = metadata.exif.clone();
    }
    if o.xmp.is_none() {
        o.xmp = metadata
            .xmp
            .as_ref()
            .map(|x| String::from_utf8_lossy(x).into_owned());
    }
    o
}

// ---------------------------------------------------------------------
// Framework bridges
// ---------------------------------------------------------------------

impl From<PixelFormat> for oxideav_core::PixelFormat {
    /// One to one by name.
    fn from(f: PixelFormat) -> Self {
        use PixelFormat::*;
        use oxideav_core::PixelFormat as C;
        match f {
            Gray8 => C::Gray8,
            Gray10Le => C::Gray10Le,
            Gray12Le => C::Gray12Le,
            Gray16Le => C::Gray16Le,
            Yuv420P => C::Yuv420P,
            Yuv420P10Le => C::Yuv420P10Le,
            Yuv420P12Le => C::Yuv420P12Le,
            Yuv420P16Le => C::Yuv420P16Le,
            Yuva420P => C::Yuva420P,
            Yuva420P10Le => C::Yuva420P10Le,
            Yuv422P => C::Yuv422P,
            Yuv422P10Le => C::Yuv422P10Le,
            Yuv422P12Le => C::Yuv422P12Le,
            Yuv422P16Le => C::Yuv422P16Le,
            Yuva422P => C::Yuva422P,
            Yuva422P10Le => C::Yuva422P10Le,
            Yuva422P12Le => C::Yuva422P12Le,
            Yuva422P16Le => C::Yuva422P16Le,
            Yuv444P => C::Yuv444P,
            Yuv444P10Le => C::Yuv444P10Le,
            Yuv444P12Le => C::Yuv444P12Le,
            Yuv444P16Le => C::Yuv444P16Le,
            Yuva444P => C::Yuva444P,
            Yuva444P10Le => C::Yuva444P10Le,
            Yuva444P12Le => C::Yuva444P12Le,
            Yuva444P16Le => C::Yuva444P16Le,
            Gbrp8 => C::Gbrp8,
            Gbrap8 => C::Gbrap8,
            Gbrp10Le => C::Gbrp10Le,
            Gbrap10Le => C::Gbrap10Le,
            Gbrp12Le => C::Gbrp12Le,
            Gbrap12Le => C::Gbrap12Le,
            Gbrp14Le => C::Gbrp14Le,
            Gbrap14Le => C::Gbrap14Le,
            Gbrp16Le => C::Gbrp16Le,
            Gbrap16Le => C::Gbrap16Le,
            Rgb24 => C::Rgb24,
            Rgba => C::Rgba,
        }
    }
}

impl TryFrom<oxideav_core::PixelFormat> for PixelFormat {
    type Error = HeifError;

    /// The variant of the same name; the framework's full-range
    /// `YuvJ*` labels map to the plain YCbCr variants (range lives in
    /// [`ColorInfo`]). `Unsupported` for layouts this crate has no
    /// variant for.
    fn try_from(f: oxideav_core::PixelFormat) -> Result<Self> {
        use PixelFormat::*;
        use oxideav_core::PixelFormat as C;
        Ok(match f {
            C::Gray8 => Gray8,
            C::Gray10Le => Gray10Le,
            C::Gray12Le => Gray12Le,
            C::Gray16Le => Gray16Le,
            C::Yuv420P | C::YuvJ420P => Yuv420P,
            C::Yuv420P10Le => Yuv420P10Le,
            C::Yuv420P12Le => Yuv420P12Le,
            C::Yuv420P16Le => Yuv420P16Le,
            C::Yuva420P => Yuva420P,
            C::Yuva420P10Le => Yuva420P10Le,
            C::Yuv422P | C::YuvJ422P => Yuv422P,
            C::Yuv422P10Le => Yuv422P10Le,
            C::Yuv422P12Le => Yuv422P12Le,
            C::Yuv422P16Le => Yuv422P16Le,
            C::Yuva422P => Yuva422P,
            C::Yuva422P10Le => Yuva422P10Le,
            C::Yuva422P12Le => Yuva422P12Le,
            C::Yuva422P16Le => Yuva422P16Le,
            C::Yuv444P | C::YuvJ444P => Yuv444P,
            C::Yuv444P10Le => Yuv444P10Le,
            C::Yuv444P12Le => Yuv444P12Le,
            C::Yuv444P16Le => Yuv444P16Le,
            C::Yuva444P => Yuva444P,
            C::Yuva444P10Le => Yuva444P10Le,
            C::Yuva444P12Le => Yuva444P12Le,
            C::Yuva444P16Le => Yuva444P16Le,
            C::Gbrp8 => Gbrp8,
            C::Gbrap8 => Gbrap8,
            C::Gbrp10Le => Gbrp10Le,
            C::Gbrap10Le => Gbrap10Le,
            C::Gbrp12Le => Gbrp12Le,
            C::Gbrap12Le => Gbrap12Le,
            C::Gbrp14Le => Gbrp14Le,
            C::Gbrap14Le => Gbrap14Le,
            C::Gbrp16Le => Gbrp16Le,
            C::Gbrap16Le => Gbrap16Le,
            C::Rgb24 => Rgb24,
            C::Rgba => Rgba,
            other => {
                return Err(HeifError::unsupported(format!(
                    "framework pixel format {other:?} has no HEIF image layout"
                )));
            }
        })
    }
}

impl PixelFormat {
    /// The framework label the `"heif"` decoder emits for this layout
    /// under `color`: the 8-bit YCbCr variants carry the full-range
    /// `YuvJ*` label when the range is full.
    pub fn to_core_labelled(self, color: &ColorInfo) -> oxideav_core::PixelFormat {
        let pf = oxideav_core::PixelFormat::from(self);
        if color.range == ColorRange::Full && !self.is_planar_rgb() {
            crate::image::core_bridge::full_range_variant(pf)
        } else {
            pf
        }
    }
}

impl ColorInfo {
    /// The framework colour-signal record.
    pub fn to_color_signal(&self) -> oxideav_core::ColorSignal {
        let mut s = oxideav_core::ColorSignal::from_code_points(
            self.primaries,
            self.transfer,
            self.matrix,
            self.is_full_range(),
        );
        if self.range == ColorRange::Unspecified {
            s.range = oxideav_core::ColorRange::Unspecified;
        }
        s
    }

    /// From the framework colour-signal record (code points as they
    /// are; an unspecified range stays unspecified).
    pub fn from_color_signal(s: &oxideav_core::ColorSignal) -> Self {
        Self::new(
            match s.range {
                oxideav_core::ColorRange::Full => ColorRange::Full,
                oxideav_core::ColorRange::Limited => ColorRange::Limited,
                _ => ColorRange::Unspecified,
            },
            s.primaries.code_point(),
            s.transfer.code_point(),
            s.matrix.code_point(),
        )
    }
}

/// The framework blobs of an image's metadata (round 476, core
/// 0.1.40): the ICC profile, the Exif payload (TIFF header on) and the
/// XMP packet under the well-known kinds — the payload conventions of
/// `oxideav_core::blob` are this crate's own forms, so the bytes move
/// unchanged.
pub fn blobs_of_metadata(metadata: &Metadata) -> Vec<MetadataBlob> {
    let mut v = Vec::new();
    if let Some(icc) = &metadata.icc {
        v.push(MetadataBlob::new(BlobKind::ICC, icc.clone()));
    }
    if let Some(exif) = &metadata.exif {
        v.push(MetadataBlob::new(BlobKind::EXIF, exif.clone()));
    }
    if let Some(xmp) = &metadata.xmp {
        v.push(MetadataBlob::new(BlobKind::XMP, xmp.clone()).with_mime("application/rdf+xml"));
    }
    v
}

/// The image metadata of framework blobs: the frame's own
/// (`per_frame`) refine the stream's (`stream`) per kind — the first
/// blob of each well-known kind wins; other kinds are not this
/// crate's.
pub fn metadata_of_blobs(per_frame: &[MetadataBlob], stream: &[MetadataBlob]) -> Metadata {
    let pick = |kind: &BlobKind| -> Option<Vec<u8>> {
        per_frame
            .iter()
            .chain(stream.iter())
            .find(|b| b.is(kind))
            .map(|b| b.data.clone())
    };
    Metadata::new(
        pick(&BlobKind::ICC),
        pick(&BlobKind::EXIF),
        pick(&BlobKind::XMP),
        None,
    )
}

impl HeifImage {
    /// Into a framework frame plus the label it carries (the planes
    /// move; the colour description rides as the frame's
    /// `ColorSignal`, the metadata as its blobs —
    /// [`blobs_of_metadata`]).
    pub fn into_video_frame(self) -> (oxideav_core::VideoFrame, oxideav_core::PixelFormat) {
        let pf = self.format.to_core_labelled(&self.color);
        let blobs = blobs_of_metadata(&self.metadata);
        let planes = self
            .planes
            .into_iter()
            .map(|p| oxideav_core::VideoPlane {
                stride: p.stride,
                data: p.data,
            })
            .collect();
        let mut vf = oxideav_core::VideoFrame { pts: None, planes }
            .with_color_signal(self.color.to_color_signal());
        if !blobs.is_empty() {
            vf.set_blobs(blobs);
        }
        (vf, pf)
    }

    /// From a framework frame and the stream parameters that describe
    /// it (`width`, `height`, `pixel_format`): the planar YCbCr / grey /
    /// `Gbrp*` layouts and packed `Rgb24` / `Rgba` (planes copied). The
    /// colour description comes from the frame's `ColorSignal`, else the
    /// parameters' (unspecified when neither says); the metadata from
    /// the frame's blobs refined over the parameters'
    /// ([`metadata_of_blobs`]).
    pub fn from_video_frame(
        frame: &oxideav_core::VideoFrame,
        params: &CodecParameters,
    ) -> Result<Self> {
        let (width, height) = match (params.width, params.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
            _ => return Err(HeifError::invalid("codec parameters without a geometry")),
        };
        let pf = params
            .pixel_format
            .ok_or_else(|| HeifError::invalid("codec parameters without a pixel format"))?;
        let mut img = Self::from_video_frame_parts(frame, width, height, pf)?;
        if frame.color_signal().is_none() {
            img.color = ColorInfo::from_color_signal(&params.color_signal);
        }
        img.metadata = metadata_of_blobs(&frame.blobs(), params.blobs());
        Ok(img)
    }

    /// [`HeifImage::from_video_frame`] with the geometry and label given
    /// directly; the colour description is the frame's signal
    /// (unspecified without one), the metadata the frame's blobs.
    pub fn from_video_frame_parts(
        frame: &oxideav_core::VideoFrame,
        width: u32,
        height: u32,
        pf: oxideav_core::PixelFormat,
    ) -> Result<Self> {
        let format = PixelFormat::try_from(pf)?;
        let need = format.plane_count();
        let planes = frame.image_planes();
        if planes.len() < need {
            return Err(HeifError::invalid(format!(
                "framework frame has {} planes, {pf:?} needs {need}",
                planes.len()
            )));
        }
        let mut img = HeifImage::new(
            width,
            height,
            format,
            planes[..need]
                .iter()
                .map(|p| Plane::new(p.stride, p.data.clone()))
                .collect(),
        )?;
        img.color = match frame.color_signal() {
            Some(s) => ColorInfo::from_color_signal(&s),
            None => ColorInfo::unspecified(),
        };
        img.metadata = metadata_of_blobs(&frame.blobs(), &[]);
        Ok(img)
    }
}

impl TryFrom<(&oxideav_core::VideoFrame, &CodecParameters)> for HeifImage {
    type Error = HeifError;

    fn try_from((frame, params): (&oxideav_core::VideoFrame, &CodecParameters)) -> Result<Self> {
        Self::from_video_frame(frame, params)
    }
}

impl From<HeifImage> for oxideav_core::VideoFrame {
    fn from(img: HeifImage) -> Self {
        img.into_video_frame().0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A codec that replays a scripted frame list (sequence-track
    /// consumer test).
    struct Replay(std::collections::VecDeque<CoreFrame>, CodecId);

    impl oxideav_core::Decoder for Replay {
        fn codec_id(&self) -> &CodecId {
            &self.1
        }
        fn send_packet(&mut self, _: &Packet) -> oxideav_core::Result<()> {
            Ok(())
        }
        fn receive_frame(&mut self) -> oxideav_core::Result<CoreFrame> {
            self.0.pop_front().ok_or(CoreError::Eof)
        }
        fn flush(&mut self) -> oxideav_core::Result<()> {
            Ok(())
        }
    }

    fn flat(w: u32, h: u32, fmt: HeifPixelFormat, v: u16) -> oxideav_core::VideoFrame {
        let (vf, _) = HeifFrame::filled(w, h, fmt, v).unwrap().to_core().unwrap();
        vf.with_layer(oxideav_core::LayerIdentity::new(0).with_access_unit(0))
    }

    /// A sequence track whose codec switches shape mid-stream: the
    /// `Frame::StreamParams` event re-shapes the pictures after it (the
    /// sample entry's layout / size before), is never a picture, and
    /// the layer side channel never an image plane.
    /// A track's colour: the sample entry's `nclx` over the
    /// bitstream's, the bitstream's over the MIAF default, code point
    /// by code point where the bitstream leaves one unspecified.
    #[test]
    fn track_colour_falls_back_to_the_bitstream_then_the_default() {
        use oxideav_core::{ColorRange as R, ColorSignal};
        let default = ColorInfo::new(ColorRange::Full, 1, 13, 6);
        assert_eq!(track_color(&[], None, false), default);
        assert_eq!(track_color(&[], None, true), default);
        // Limited range, nothing else named (what a video encoder
        // writes for an untagged source).
        let limited = ColorSignal::from_code_points(2, 2, 2, false);
        assert_eq!(
            track_color(&[], Some(&limited), false),
            ColorInfo::new(ColorRange::Limited, 1, 13, 6)
        );
        // No range named: full for a codec that always codes one, and
        // limited where the codec infers the absent flag as limited
        // (an HEVC / AVC bitstream without the VUI fields).
        let bt2020 = ColorSignal::new(R::Unspecified, 9.into(), 16.into(), 9.into());
        assert_eq!(
            track_color(&[], Some(&bt2020), false),
            ColorInfo::new(ColorRange::Full, 9, 16, 9)
        );
        assert_eq!(
            track_color(&[], Some(&bt2020), true),
            ColorInfo::new(ColorRange::Limited, 9, 16, 9)
        );
        assert_eq!(
            track_color(&[], Some(&ColorSignal::default()), true),
            ColorInfo::new(ColorRange::Limited, 1, 13, 6)
        );
        // The box wins (ISO/IEC 14496-12 12.1.5.1), an ICC box alone
        // does not stand in for the code points.
        let nclx = Colr::Nclx {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: true,
        };
        assert_eq!(
            track_color(std::slice::from_ref(&nclx), Some(&limited), true),
            ColorInfo::new(ColorRange::Full, 1, 1, 1)
        );
    }

    #[test]
    fn track_drain_follows_the_codec_shape_events() {
        use crate::image::Chroma;
        let yuv = HeifPixelFormat::new(Chroma::Yuv420, 8, false).unwrap();
        let grey10 = HeifPixelFormat::new(Chroma::Mono, 10, false).unwrap();
        let id = CodecId::new("h265");
        let mut event = CodecParameters::video(id.clone());
        event.width = Some(8);
        event.height = Some(4);
        event.pixel_format = Some(oxideav_core::PixelFormat::Gray10Le);
        let mut dec = Replay(
            [
                CoreFrame::Video(flat(16, 8, yuv, 100)),
                CoreFrame::StreamParams(Box::new(event.clone())),
                CoreFrame::Video(flat(8, 4, grey10, 700)),
                CoreFrame::Video(flat(8, 4, grey10, 701)),
            ]
            .into(),
            id.clone(),
        );
        let mut shape: StreamShape = (yuv, Some((16, 8)));
        let mut out = Vec::new();
        drain_track(&mut dec, &mut shape, &DecodeOptions::default(), 1, &mut out).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], HeifFrame::filled(16, 8, yuv, 100).unwrap());
        assert_eq!(out[1], HeifFrame::filled(8, 4, grey10, 700).unwrap());
        assert_eq!(out[2], HeifFrame::filled(8, 4, grey10, 701).unwrap());
        assert_eq!(shape, (grey10, Some((8, 4))));
        // An announced size over the decode limits is refused.
        let mut dec = Replay(
            [
                CoreFrame::Video(flat(16, 8, yuv, 1)),
                CoreFrame::StreamParams(Box::new(event)),
            ]
            .into(),
            id,
        );
        let mut shape: StreamShape = (yuv, Some((16, 8)));
        let tight = DecodeOptions::default().with_max_width(Some(4));
        assert!(drain_track(&mut dec, &mut shape, &tight, 1, &mut Vec::new()).is_err());
    }

    #[test]
    fn effective_colr_follows_the_framework_rule() {
        let opts = EncodeOptions::default();
        // Unspecified image colour → the options' colr.
        let c = effective_colr(&ColorInfo::unspecified(), PixelFormat::Yuv420P, &opts);
        assert_eq!(c, Colr::MIAF_DEFAULT);
        // A decoded limited-range BT.709 image keeps its description.
        let bt709 = ColorInfo::new(ColorRange::Limited, 1, 1, 1);
        assert_eq!(
            effective_colr(&bt709, PixelFormat::Yuv420P, &opts),
            Colr::Nclx {
                primaries: 1,
                transfer: 1,
                matrix: 1,
                full_range: false
            }
        );
        // RGB sources: the matrix is the options' (it describes the
        // YCbCr the encoder derives), range / primaries the image's.
        let rgb = ColorInfo::new(ColorRange::Limited, 9, 16, 0);
        assert_eq!(
            effective_colr(&rgb, PixelFormat::Rgb24, &opts),
            Colr::Nclx {
                primaries: 9,
                transfer: 16,
                matrix: 6,
                full_range: false
            }
        );
        // An ICC colr in the options is kept verbatim.
        let icc = EncodeOptions::default().with_colr(Colr::Icc {
            restricted: false,
            profile: vec![1, 2, 3],
        });
        assert!(effective_colr(&bt709, PixelFormat::Yuv420P, &icc).is_icc());
    }

    #[test]
    fn pixel_format_maps_one_to_one_with_core() {
        use oxideav_core::PixelFormat as C;
        for f in [
            PixelFormat::Gray8,
            PixelFormat::Yuv420P10Le,
            PixelFormat::Yuva444P16Le,
            PixelFormat::Gbrap14Le,
            PixelFormat::Rgba,
        ] {
            let c = C::from(f);
            assert_eq!(format!("{c:?}"), format!("{f:?}"), "same name");
            assert_eq!(PixelFormat::try_from(c).unwrap(), f);
        }
        assert_eq!(
            PixelFormat::try_from(C::YuvJ420P).unwrap(),
            PixelFormat::Yuv420P
        );
        assert!(PixelFormat::try_from(C::Nv12).is_err());
        let full = ColorInfo::default();
        assert_eq!(PixelFormat::Yuv420P.to_core_labelled(&full), C::YuvJ420P);
        assert_eq!(PixelFormat::Yuva420P.to_core_labelled(&full), C::Yuva420P);
        assert_eq!(PixelFormat::Gbrp8.to_core_labelled(&full), C::Gbrp8);
        let limited = ColorInfo::new(ColorRange::Limited, 1, 1, 1);
        assert_eq!(PixelFormat::Yuv420P.to_core_labelled(&limited), C::Yuv420P);
    }

    #[test]
    fn video_frame_round_trip_keeps_planes_and_signal() {
        let img = HeifImage::from_rgba8(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8])
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Limited, 9, 16, 9));
        let (vf, pf) = img.clone().into_video_frame();
        assert_eq!(pf, oxideav_core::PixelFormat::Rgba);
        let mut params = CodecParameters::video(CodecId::new("heif"));
        params.width = Some(2);
        params.height = Some(1);
        params.pixel_format = Some(pf);
        let back = HeifImage::from_video_frame(&vf, &params).unwrap();
        assert_eq!(back, img);
        assert_eq!(HeifImage::try_from((&vf, &params)).unwrap(), img);
        // Without a frame signal the parameters' colour is taken.
        let bare = oxideav_core::VideoFrame {
            pts: None,
            planes: vf.planes.clone(),
        };
        let p2 = params
            .clone()
            .with_color_signal(ColorInfo::new(ColorRange::Limited, 9, 16, 9).to_color_signal());
        assert_eq!(
            HeifImage::from_video_frame(&bare, &p2).unwrap().color,
            ColorInfo::new(ColorRange::Limited, 9, 16, 9)
        );
        // Unspecified range survives the signal.
        let u = HeifImage::from_rgb8(1, 1, vec![0, 0, 0])
            .unwrap()
            .with_color(ColorInfo::unspecified());
        let (vf, _) = u.into_video_frame();
        assert_eq!(
            vf.color_signal().unwrap().range,
            oxideav_core::ColorRange::Unspecified
        );
        assert!(
            HeifImage::from_video_frame_parts(&vf, 4, 4, oxideav_core::PixelFormat::Rgb24).is_err()
        );
        let mut p3 = CodecParameters::video(CodecId::new("heif"));
        p3.pixel_format = Some(oxideav_core::PixelFormat::Rgb24);
        assert!(
            HeifImage::from_video_frame(&vf, &p3).is_err(),
            "no geometry"
        );
    }
}
