//! Pixel composition of derived images and transformative properties
//! (ISO/IEC 23008-12 §6.3, §6.5.9–§6.5.12, §6.6.2, §6.9.1; ISO/IEC
//! 23000-22 §7.3.6.7), framework-free on [`HeifFrame`].
//!
//! * [`composite_grid`] — §6.6.2.3: tiles in row-major order, trimmed
//!   on the right / bottom to the declared output size.
//! * [`composite_overlay`] — §6.6.2.2: canvas filled with the sRGB
//!   `canvas_fill_value` (converted with the H.273 matrix the output
//!   colour information names), inputs painted bottom-most first at
//!   their offsets, clipped to the canvas, alpha planes blended with
//!   the §6.9.1 straight / pre-multiplied "visual context" update
//!   (per pixel, so alpha inputs promote the canvas to 4:4:4).
//!   A translucent fill yields an output alpha plane.
//! * [`apply_clap`] / [`apply_irot`] / [`apply_imir`] — the
//!   transformative properties; [`apply_transforms`] runs an item's
//!   chain in association order.
//! * [`attach_alpha`] — §6.9.1 alpha auxiliary attachment (resized to
//!   the master when the sizes differ, depth-matched).
//!
//! Chroma subsampling and odd geometry follow MIAF §7.3.6.7's rule for
//! `clap`: whenever an operation would need a sub-sample chroma
//! position (odd crop edge / size, odd overlay offset, odd grid tile
//! size, 90° rotation of an odd picture), the picture is first
//! implicitly promoted to 4:4:4 and the result stays 4:4:4.

use crate::derived::{GridDescriptor, OverlayDescriptor};
use crate::error::{HeifError, Result};
use crate::image::{Chroma, HeifFrame, HeifPixelFormat};
use crate::props::{Clap, Colr, Imir, Irot, Property, PropertyEntry};

#[doc(hidden)]
/// Whether an operation touching an odd luma column (`x_odd`) or row
/// (`y_odd`) in a `chroma`-subsampled picture needs a chroma sample
/// that does not exist — the trigger for the implicit 4:4:4 promotion.
pub fn needs_444(chroma: Chroma, x_odd: bool, y_odd: bool) -> bool {
    let (sx, sy) = chroma.shift();
    (sx == 1 && x_odd) || (sy == 1 && y_odd)
}

fn ensure_444(f: &HeifFrame, x_odd: bool, y_odd: bool) -> Result<std::borrow::Cow<'_, HeifFrame>> {
    if needs_444(f.format.chroma, x_odd, y_odd) {
        Ok(std::borrow::Cow::Owned(f.promote_to_444()?))
    } else {
        Ok(std::borrow::Cow::Borrowed(f))
    }
}

/// Copy the `w × h` block of `src` at `(sx, sy)` into `dst` at `(dx, dy)`
/// (luma coordinates; every plane copied at its own resolution). The
/// caller guarantees the chroma alignment.
fn blit(
    dst: &mut HeifFrame,
    (dx, dy): (u32, u32),
    src: &HeifFrame,
    (sx, sy): (u32, u32),
    (w, h): (u32, u32),
) {
    let bps = dst.format.bytes_per_sample();
    let planes = dst.format.plane_count().min(src.format.plane_count());
    for p in 0..planes {
        let (shx, shy) = if p == 0 || Some(p) == dst.format.alpha_plane() {
            (0, 0)
        } else {
            dst.format.chroma.shift()
        };
        let pw = (w + (1 << shx) - 1) >> shx;
        let ph = (h + (1 << shy) - 1) >> shy;
        let (dpw, dph) = dst.plane_dims(p);
        let (spw, sph) = src.plane_dims(p);
        let pw = pw
            .min(dpw.saturating_sub(dx >> shx))
            .min(spw.saturating_sub(sx >> shx));
        let ph = ph
            .min(dph.saturating_sub(dy >> shy))
            .min(sph.saturating_sub(sy >> shy));
        if pw == 0 || ph == 0 {
            // Entirely outside the destination (a grid tile past the
            // output canvas).
            continue;
        }
        let row_bytes = pw as usize * bps;
        for r in 0..ph as usize {
            let s_off =
                ((sy >> shy) as usize + r) * src.planes[p].stride + (sx >> shx) as usize * bps;
            let d_off =
                ((dy >> shy) as usize + r) * dst.planes[p].stride + (dx >> shx) as usize * bps;
            let src_row = &src.planes[p].data[s_off..s_off + row_bytes];
            dst.planes[p].data[d_off..d_off + row_bytes].copy_from_slice(src_row);
        }
    }
}

/// Crop `f` to the `w × h` rectangle at `(x, y)`.
pub fn crop(f: &HeifFrame, x: u32, y: u32, w: u32, h: u32) -> Result<HeifFrame> {
    if w == 0
        || h == 0
        || x as u64 + w as u64 > f.width as u64
        || y as u64 + h as u64 > f.height as u64
    {
        return Err(HeifError::invalid(format!(
            "crop {w}x{h}@({x},{y}) outside the {}x{} picture",
            f.width, f.height
        )));
    }
    let src = ensure_444(f, x % 2 == 1 || w % 2 == 1, y % 2 == 1 || h % 2 == 1)?;
    let mut out = HeifFrame::zeroed(w, h, src.format)?;
    blit(&mut out, (0, 0), &src, (x, y), (w, h));
    Ok(out)
}

/// The `w × h` region of `f` at `(x, y)` in `f`'s own layout — no
/// promotion: the offset must sit on the chroma sampling grid (a
/// region that does not is `Unsupported`), and an odd extent keeps the
/// chroma sample its last column / row shares, as a coded picture of
/// that size does. HEIF §6.5.7 (`rloc`): the pixel sampling of the
/// region is that of the related image, the grids aligned.
#[doc(hidden)]
pub fn region(f: &HeifFrame, x: u32, y: u32, w: u32, h: u32) -> Result<HeifFrame> {
    if w == 0
        || h == 0
        || x as u64 + w as u64 > f.width as u64
        || y as u64 + h as u64 > f.height as u64
    {
        return Err(HeifError::invalid(format!(
            "region {w}x{h}@({x},{y}) outside the {}x{} picture",
            f.width, f.height
        )));
    }
    let (sx, sy) = f.format.chroma.shift();
    if !x.is_multiple_of(1 << sx) || !y.is_multiple_of(1 << sy) {
        return Err(HeifError::unsupported(format!(
            "region at ({x},{y}) is off the chroma sampling grid of a {:?} picture",
            f.format.chroma
        )));
    }
    let mut out = HeifFrame::zeroed(w, h, f.format)?;
    blit(&mut out, (0, 0), f, (x, y), (w, h));
    Ok(out)
}

/// Apply a `clap` property (§6.5.9).
pub fn apply_clap(f: &HeifFrame, clap: &Clap) -> Result<HeifFrame> {
    let r = clap.resolve(f.width, f.height)?;
    crop(f, r.x, r.y, r.width, r.height)
}

/// Apply an `irot` property (§6.5.10): `angle × 90°` anti-clockwise.
pub fn apply_irot(f: &HeifFrame, irot: &Irot) -> Result<HeifFrame> {
    apply_irot_threads(f, irot, 1)
}

/// [`apply_irot`] on up to `threads` workers: the output rows of a
/// large plane are filled in disjoint bands, one group per worker
/// (the same bytes for every budget).
#[doc(hidden)]
pub fn apply_irot_threads(f: &HeifFrame, irot: &Irot, threads: usize) -> Result<HeifFrame> {
    let angle = irot.angle & 3;
    if angle == 0 {
        return Ok(f.clone());
    }
    // A quarter turn exchanges the axes: a layout subsampled on one
    // axis only (4:2:2) has no rotated counterpart, so the picture is
    // promoted to 4:4:4 (MIAF §7.3.6.7) before rotating, as are odd
    // extents that would land a chroma sample between positions.
    let (sx, sy) = f.format.chroma.shift();
    let axis_swap = angle % 2 == 1 && sx != sy;
    let src = ensure_444(
        f,
        axis_swap || f.width % 2 == 1,
        axis_swap || f.height % 2 == 1,
    )?;
    let (ow, oh) = if angle % 2 == 1 {
        (src.height, src.width)
    } else {
        (src.width, src.height)
    };
    let mut out = HeifFrame::zeroed(ow, oh, src.format)?;
    let bps = src.format.bytes_per_sample();
    for p in 0..src.format.plane_count() {
        let (pw, ph) = src.plane_dims(p);
        let (pw, ph) = (pw as usize, ph as usize);
        let from = &src.planes[p];
        // The plane must hold what its geometry says (a frame built by
        // hand may not).
        let needed = (ph - 1) * from.stride + pw * bps;
        if from.stride < pw * bps || from.data.len() < needed {
            return Err(HeifError::invalid(format!(
                "plane {p} holds {} bytes at stride {}, {pw}x{ph} samples need {needed}",
                from.data.len(),
                from.stride
            )));
        }
        let to = &mut out.planes[p];
        let out_rows = if angle == 2 { ph } else { pw };
        // Worth a thread only when each worker gets a real share.
        let workers = threads
            .min(pw * ph / ROTATE_SAMPLES_PER_WORKER)
            .min(out_rows / ROTATE_BAND_ROWS)
            .max(1);
        if workers == 1 {
            rotate_rows(
                &from.data,
                from.stride,
                (pw, ph),
                bps,
                angle,
                0,
                &mut to.data,
                to.stride,
            );
            continue;
        }
        // Whole bands per worker, so every worker walks the bands the
        // serial pass does.
        let rows_each = out_rows.div_ceil(workers).div_ceil(ROTATE_BAND_ROWS) * ROTATE_BAND_ROWS;
        let (src_data, sstride, dstride) = (&from.data[..], from.stride, to.stride);
        std::thread::scope(|scope| {
            for (i, rows) in to
                .data
                .chunks_mut(rows_each * dstride)
                .take(out_rows.div_ceil(rows_each))
                .enumerate()
            {
                scope.spawn(move || {
                    rotate_rows(
                        src_data,
                        sstride,
                        (pw, ph),
                        bps,
                        angle,
                        i * rows_each,
                        rows,
                        dstride,
                    )
                });
            }
        });
    }
    Ok(out)
}

/// A rotation worker takes at least this many samples of a plane.
const ROTATE_SAMPLES_PER_WORKER: usize = 1 << 18;

/// Output rows a quarter turn fills per pass: the source samples one
/// pass reads sit in this many adjacent columns, so every source row
/// is read once per pass, in memory order, and the writes go to as
/// many row streams.
const ROTATE_BAND_ROWS: usize = 32;

/// Fill output rows `first_row..` (as many whole rows as `dst`
/// holds, up to the plane's last) of one plane of `pw × ph` samples
/// (`bps` bytes each) rotated by `angle × 90°` anti-clockwise; `dst`
/// has rows of `dstride` bytes. The mapping is §6.5.10's — source
/// `(x, y)` lands at `(y, pw − 1 − x)` for one quarter turn,
/// `(pw − 1 − x, ph − 1 − y)` for two, `(ph − 1 − y, x)` for three —
/// walked destination band by destination band rather than sample by
/// sample.
#[allow(clippy::too_many_arguments)]
fn rotate_rows(
    src: &[u8],
    sstride: usize,
    (pw, ph): (usize, usize),
    bps: usize,
    angle: u8,
    first_row: usize,
    dst: &mut [u8],
    dstride: usize,
) {
    if angle == 2 {
        let rows = ph.saturating_sub(first_row);
        for (k, drow) in dst.chunks_mut(dstride).take(rows).enumerate() {
            let ny = first_row + k;
            let srow = &src[(ph - 1 - ny) * sstride..][..pw * bps];
            let drow = &mut drow[..pw * bps];
            if bps == 1 {
                drow.copy_from_slice(srow);
                drow.reverse();
            } else {
                for (d, s) in drow.chunks_exact_mut(bps).zip(srow.chunks_exact(bps).rev()) {
                    d.copy_from_slice(s);
                }
            }
        }
        return;
    }
    // A quarter turn: the output is `ph` samples wide and `pw` rows
    // high. Output row `ny` is source column `pw − 1 − ny` read top to
    // bottom (one turn) or column `ny` read bottom to top (three).
    let rows_here = (dst.len() / dstride.max(1)).min(pw.saturating_sub(first_row));
    for (band, rows) in dst
        .chunks_mut(dstride * ROTATE_BAND_ROWS)
        .take(rows_here.div_ceil(ROTATE_BAND_ROWS))
        .enumerate()
    {
        let ny0 = first_row + band * ROTATE_BAND_ROWS;
        let n = ROTATE_BAND_ROWS.min(first_row + rows_here - ny0);
        for nx in 0..ph {
            let y = if angle == 1 { nx } else { ph - 1 - nx };
            let srow = &src[y * sstride..][..pw * bps];
            for k in 0..n {
                let x = if angle == 1 {
                    pw - 1 - (ny0 + k)
                } else {
                    ny0 + k
                };
                let at = k * dstride + nx * bps;
                if bps == 1 {
                    rows[at] = srow[x];
                } else {
                    rows[at..at + bps].copy_from_slice(&srow[x * bps..(x + 1) * bps]);
                }
            }
        }
    }
}

/// Apply an `imir` property (§6.5.12): axis 0 exchanges top and bottom,
/// axis 1 exchanges left and right.
///
/// A subsampled picture whose extent along the mirrored direction is
/// odd has a last chroma sample that covers one luma position only;
/// reversed, the chroma grid would start on that half-covered sample
/// and every chroma sample would sit one luma position off. Such a
/// picture is promoted to 4:4:4 first (MIAF §7.3.6.7, NOTE 2), as a
/// rotation of it is.
pub fn apply_imir(f: &HeifFrame, imir: &Imir) -> Result<HeifFrame> {
    let horizontal = imir.axis & 1 == 1;
    let mut out = if needs_444(
        f.format.chroma,
        horizontal && f.width % 2 == 1,
        !horizontal && f.height % 2 == 1,
    ) {
        f.promote_to_444()?
    } else {
        f.tight()
    };
    let bps = out.format.bytes_per_sample();
    for p in 0..out.format.plane_count() {
        let (pw, ph) = out.plane_dims(p);
        let stride = out.planes[p].stride;
        let data = &mut out.planes[p].data;
        if imir.axis & 1 == 0 {
            for y in 0..(ph / 2) as usize {
                let (a, b) = (y * stride, (ph as usize - 1 - y) * stride);
                let (lo, hi) = data.split_at_mut(b);
                lo[a..a + stride].swap_with_slice(&mut hi[..stride]);
            }
        } else {
            for y in 0..ph as usize {
                let row = &mut data[y * stride..y * stride + pw as usize * bps];
                if bps == 1 {
                    row.reverse();
                } else {
                    let n = pw as usize;
                    for i in 0..n / 2 {
                        let j = n - 1 - i;
                        let (a0, a1) = (row[2 * i], row[2 * i + 1]);
                        row[2 * i] = row[2 * j];
                        row[2 * i + 1] = row[2 * j + 1];
                        row[2 * j] = a0;
                        row[2 * j + 1] = a1;
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Run an item's transformative chain in association order (§6.3).
/// `essential_only` skips non-essential transforms (a permitted reader
/// choice); the default reader applies every recognised transform.
pub fn apply_transforms<'a>(
    f: &HeifFrame,
    chain: impl IntoIterator<Item = &'a PropertyEntry>,
    essential_only: bool,
) -> Result<HeifFrame> {
    let mut cur: Option<HeifFrame> = None;
    for e in chain {
        if essential_only && !e.essential {
            continue;
        }
        let input = cur.as_ref().unwrap_or(f);
        let next = match &e.property {
            Property::Clap(c) => match e.selected_clap(c, input.width, input.height)? {
                Some(r) => crop(input, r.x, r.y, r.width, r.height)?,
                // A non-essential aperture that does not fit: left out
                // of the chain (§6.3).
                None => continue,
            },
            Property::Irot(r) => apply_irot(input, r)?,
            Property::Imir(m) => apply_imir(input, m)?,
            Property::Iscl(s) => apply_iscl(input, s)?,
            _ => continue,
        };
        cur = Some(next);
    }
    Ok(cur.unwrap_or_else(|| f.clone()))
}

/// [`apply_transforms`] taking the reconstructed image by value: an
/// item without a (selected) transform hands its image back without a
/// copy.
pub fn apply_transforms_owned<'a>(
    f: HeifFrame,
    chain: impl IntoIterator<Item = &'a PropertyEntry>,
    essential_only: bool,
) -> Result<HeifFrame> {
    apply_transforms_owned_threads(f, chain, essential_only, 1)
}

/// [`apply_transforms_owned`] under a thread budget (the rotation of a
/// large picture runs on up to `threads` workers; the output is the
/// same for every budget).
#[doc(hidden)]
pub fn apply_transforms_owned_threads<'a>(
    f: HeifFrame,
    chain: impl IntoIterator<Item = &'a PropertyEntry>,
    essential_only: bool,
    threads: usize,
) -> Result<HeifFrame> {
    let mut cur = f;
    for e in chain {
        if essential_only && !e.essential {
            continue;
        }
        cur = match &e.property {
            Property::Clap(c) => match e.selected_clap(c, cur.width, cur.height)? {
                Some(r) => crop(&cur, r.x, r.y, r.width, r.height)?,
                None => continue,
            },
            // No turn: the picture as it is, not a copy of it.
            Property::Irot(r) if r.angle & 3 == 0 => continue,
            Property::Irot(r) => apply_irot_threads(&cur, r, threads)?,
            Property::Imir(m) => apply_imir(&cur, m)?,
            Property::Iscl(s) => apply_iscl(&cur, s)?,
            _ => continue,
        };
    }
    Ok(cur)
}

/// Apply an `iscl` property (§6.5.13): the output is
/// `ceil(input × numerator / denominator)` on each axis; the resampling
/// filter is left to the reader by the specification, and this crate
/// uses [`resize_area`] (box average on downscale, bilinear on upscale)
/// on every plane at its own resolution.
pub fn apply_iscl(f: &HeifFrame, iscl: &crate::props::Iscl) -> Result<HeifFrame> {
    let (w, h) = iscl.output_size(f.width, f.height)?;
    resize_area(f, w, h)
}

/// Area-weighted resize of every plane to the plane sizes of a `w × h`
/// picture: each output sample averages the source samples its
/// footprint covers (box filter when shrinking, bilinear interpolation
/// between the two nearest source samples when growing). Deterministic
/// integer arithmetic in 1/256 sub-sample units.
pub fn resize_area(f: &HeifFrame, w: u32, h: u32) -> Result<HeifFrame> {
    if (w, h) == (f.width, f.height) {
        return Ok(f.clone());
    }
    let mut out = HeifFrame::zeroed(w, h, f.format)?;
    for p in 0..f.format.plane_count() {
        let (sw, sh) = f.plane_dims(p);
        let (dw, dh) = out.plane_dims(p);
        let xw = axis_weights(sw, dw);
        let yw = axis_weights(sh, dh);
        for (y, (y0, ys)) in yw.iter().enumerate() {
            for (x, (x0, xs)) in xw.iter().enumerate() {
                let mut acc: u64 = 0;
                let mut den: u64 = 0;
                for (dy, wy) in ys.iter().enumerate() {
                    for (dx, wx) in xs.iter().enumerate() {
                        let wgt = *wy as u64 * *wx as u64;
                        acc += f.sample(p, x0 + dx as u32, y0 + dy as u32) as u64 * wgt;
                        den += wgt;
                    }
                }
                out.set_sample(p, x as u32, y as u32, ((acc + den / 2) / den) as u16);
            }
        }
    }
    Ok(out)
}

/// Per output index along one axis: the first source index and the
/// weights (1/256 units, at least one non-zero) of the consecutive
/// source samples the output footprint covers.
fn axis_weights(src: u32, dst: u32) -> Vec<(u32, Vec<u32>)> {
    let mut v = Vec::with_capacity(dst as usize);
    if src == dst {
        return (0..src).map(|i| (i, vec![256])).collect();
    }
    for i in 0..dst as u64 {
        if dst > src {
            // Upscale: linear interpolation between the two nearest
            // source centres (centre-aligned sampling grid).
            let centre = ((2 * i + 1) * src as u64 * 256) / (2 * dst as u64); // ×256
            let pos = centre.saturating_sub(128); // centre − ½ sample
            let i0 = (pos / 256).min(src as u64 - 1);
            let frac = pos - i0 * 256;
            if i0 + 1 >= src as u64 || frac == 0 {
                v.push((i0 as u32, vec![256]));
            } else {
                v.push((i0 as u32, vec![256 - frac as u32, frac as u32]));
            }
        } else {
            // Downscale: box filter over [i·src/dst, (i+1)·src/dst).
            let a = i * src as u64 * 256 / dst as u64;
            let b = (i + 1) * src as u64 * 256 / dst as u64;
            let i0 = a / 256;
            let i1 = b.div_ceil(256).min(src as u64);
            let mut ws = Vec::new();
            for j in i0..i1 {
                let lo = a.max(j * 256);
                let hi = b.min((j + 1) * 256);
                ws.push(hi.saturating_sub(lo) as u32);
            }
            if ws.iter().all(|w| *w == 0) {
                ws = vec![256];
            }
            v.push((i0 as u32, ws));
        }
    }
    v
}

/// Nearest-neighbour resize of a monochrome / planar frame.
pub fn resize_nearest(f: &HeifFrame, w: u32, h: u32) -> Result<HeifFrame> {
    if (w, h) == (f.width, f.height) {
        return Ok(f.clone());
    }
    let mut out = HeifFrame::zeroed(w, h, f.format)?;
    for p in 0..f.format.plane_count() {
        let (sw, sh) = f.plane_dims(p);
        let (dw, dh) = out.plane_dims(p);
        for y in 0..dh {
            let sy = ((y as u64 * sh as u64) / dh as u64) as u32;
            for x in 0..dw {
                let sx = ((x as u64 * sw as u64) / dw as u64) as u32;
                out.set_sample(p, x, y, f.sample(p, sx, sy));
            }
        }
    }
    Ok(out)
}

/// Rescale every sample of a frame from `f.format.bit_depth` to
/// `depth` proportionally to the code range — `round(v × (2^new − 1)
/// / (2^old − 1))` — so the maximum stays the maximum: HEIF §6.9.1
/// normalises an alpha plane by "the maximum value (e.g. 255 for
/// 8-bit)", and a shift would turn a fully opaque 8-bit plane into a
/// 99.7 % one at 10 bits.
pub fn rescale_depth(f: &HeifFrame, depth: u8) -> Result<HeifFrame> {
    if f.format.bit_depth == depth {
        return Ok(f.clone());
    }
    let fmt = HeifPixelFormat::new(f.format.chroma, depth, f.format.has_alpha)?;
    let mut out = HeifFrame::zeroed(f.width, f.height, fmt)?;
    let old_max = ((1u32 << f.format.bit_depth) - 1) as u64;
    let new_max = ((1u32 << depth) - 1) as u64;
    for p in 0..f.format.plane_count() {
        let (pw, ph) = f.plane_dims(p);
        for y in 0..ph {
            for x in 0..pw {
                let v = f.sample(p, x, y) as u64;
                let nv = ((v * new_max + old_max / 2) / old_max).min(new_max);
                out.set_sample(p, x, y, nv as u16);
            }
        }
    }
    Ok(out)
}

/// Bring an alpha plane described by a draft alpha information
/// property ([`crate::props::AlphaInformation`]) to the §6.9.1
/// convention every consumer of this crate reads: 0 transparent, the
/// maximum sample value opaque. Each luma sample becomes its position
/// between `transparent_value` and `opaque_value`, clamped and rounded
/// to nearest; the draft's own defaults (0 and the maximum) leave the
/// plane untouched. Floating-point values are compared against the
/// integer samples as numbers.
pub fn normalise_alpha(alpha: &mut HeifFrame, info: &crate::props::AlphaInformation) {
    let max = ((1u32 << alpha.format.bit_depth) - 1) as f64;
    if info.transparent() == 0.0 && info.opaque() == max {
        return;
    }
    let (w, h) = alpha.plane_dims(0);
    for y in 0..h {
        for x in 0..w {
            let v = alpha.sample(0, x, y) as f64;
            alpha.set_sample(0, x, y, (info.opacity(v) * max + 0.5) as u16);
        }
    }
}

/// Attach an alpha auxiliary (§6.9.1) to `master`: the auxiliary's luma
/// plane is used, resized to the master's size when they differ, and
/// rescaled to the master's bit depth.
pub fn attach_alpha(master: &HeifFrame, alpha: &HeifFrame) -> Result<HeifFrame> {
    let luma = HeifFrame {
        width: alpha.width,
        height: alpha.height,
        format: HeifPixelFormat::new(Chroma::Mono, alpha.format.bit_depth, false)?,
        planes: vec![alpha.planes[0].clone()],
    };
    let sized = resize_nearest(&luma, master.width, master.height)?;
    let depth = rescale_depth(&sized, master.format.bit_depth)?;
    master.with_alpha_plane(&depth)
}

/// [`attach_alpha`] taking both pictures by value: when the auxiliary
/// has the master's size and bit depth — the usual case — its luma
/// plane is moved next to the master's colour planes and nothing is
/// copied; otherwise the plane is resized / rescaled as
/// [`attach_alpha`] does. The frame is the one [`attach_alpha`]
/// returns.
#[doc(hidden)]
pub fn attach_alpha_owned(mut master: HeifFrame, mut alpha: HeifFrame) -> Result<HeifFrame> {
    let fits = (alpha.width, alpha.height) == (master.width, master.height)
        && alpha.format.bit_depth == master.format.bit_depth
        && !alpha.planes.is_empty();
    if !fits {
        return attach_alpha(&master, &alpha);
    }
    master.planes.truncate(master.format.chroma.colour_planes());
    master.format = master.format.without_alpha().with_alpha();
    master.planes.push(alpha.planes.swap_remove(0));
    master.validate()?;
    Ok(master)
}

/// One rotation or mirror of a transformative chain (`irot` / `imir`),
/// as [`GridCanvas::with_reorientation`] takes the leading ones of a
/// grid item's chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum Reorient {
    /// `irot`: `angle × 90°` anti-clockwise (§6.5.10).
    Rotate(u8),
    /// `imir`: axis 0 exchanges top and bottom, axis 1 left and right
    /// (§6.5.12).
    Mirror(u8),
}

impl Reorient {
    /// The operation of a transformative property, when it is a
    /// rotation or a mirror.
    pub fn of(property: &Property) -> Option<Self> {
        match property {
            Property::Irot(r) => Some(Self::Rotate(r.angle & 3)),
            Property::Imir(m) => Some(Self::Mirror(m.axis & 1)),
            _ => None,
        }
    }
}

/// A chain of quarter turns and mirrors as one sample permutation:
/// `turns` anti-clockwise quarter turns, then (when `mirror`) an
/// exchange of left and right. Every chain of `irot` / `imir` reduces
/// to one of these eight.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Orientation {
    turns: u8,
    mirror: bool,
}

impl Orientation {
    fn of(ops: &[Reorient]) -> Self {
        ops.iter().fold(Self::default(), |o, op| o.then(*op))
    }

    /// This orientation followed by `op`. With `R` a quarter turn and
    /// `M` the left-right mirror: a turn after `M` is `M` after the
    /// opposite turn, and the top-bottom mirror is `M` after a half
    /// turn.
    fn then(self, op: Reorient) -> Self {
        match op {
            Reorient::Rotate(a) => Self {
                turns: if self.mirror {
                    (self.turns + 4 - (a & 3)) & 3
                } else {
                    (self.turns + a) & 3
                },
                mirror: self.mirror,
            },
            Reorient::Mirror(axis) if axis & 1 == 1 => Self {
                turns: self.turns,
                mirror: !self.mirror,
            },
            Reorient::Mirror(_) => Self {
                turns: (self.turns + 2) & 3,
                mirror: !self.mirror,
            },
        }
    }

    fn is_identity(self) -> bool {
        self.turns == 0 && !self.mirror
    }

    fn swaps_axes(self) -> bool {
        self.turns & 1 == 1
    }

    /// Where sample `(x, y)` of a `pw × ph` plane lands (§6.5.10's
    /// mapping for the turns, then the mirror).
    fn map(self, (pw, ph): (usize, usize), (x, y): (usize, usize)) -> (usize, usize) {
        let (nx, ny, rw) = match self.turns {
            0 => (x, y, pw),
            1 => (y, pw - 1 - x, ph),
            2 => (pw - 1 - x, ph - 1 - y, pw),
            _ => (ph - 1 - y, x, ph),
        };
        (if self.mirror { rw - 1 - nx } else { nx }, ny)
    }

    /// Whether a picture of this layout and size goes through the
    /// chain without the implicit 4:4:4 promotion a rotation of a
    /// subsampled picture with an odd extent (or of a layout
    /// subsampled on one axis) brings: only then is the oriented
    /// picture a permutation of each plane on its own.
    fn keeps_layout(chroma: Chroma, width: u32, height: u32) -> bool {
        match chroma.shift() {
            (0, 0) => true,
            (1, 1) => width.is_multiple_of(2) && height.is_multiple_of(2),
            _ => false,
        }
    }

    /// Write the `w × h` samples of `src` (rows of `sstride` bytes)
    /// that sit at `(cx0, cy0)` of a `pw × ph` plane to their places
    /// in that plane's oriented counterpart `dst` (rows of `dstride`
    /// bytes).
    #[allow(clippy::too_many_arguments)]
    fn blit(
        self,
        dst: &mut [u8],
        dstride: usize,
        (pw, ph): (usize, usize),
        (cx0, cy0): (usize, usize),
        src: &[u8],
        sstride: usize,
        (w, h): (usize, usize),
        bps: usize,
    ) {
        if w == 0 || h == 0 {
            return;
        }
        // The region's oriented rectangle starts at the smaller of its
        // two mapped corners.
        let a = self.map((pw, ph), (cx0, cy0));
        let b = self.map((pw, ph), (cx0 + w - 1, cy0 + h - 1));
        let (dx0, dy0) = (a.0.min(b.0), a.1.min(b.1));
        if !self.swaps_axes() {
            // Source rows stay rows: in order or bottom-up, each
            // forwards or reversed.
            let rows_down = a.1 <= b.1;
            let forwards = a.0 <= b.0;
            for j in 0..h {
                let srow = &src[j * sstride..][..w * bps];
                let ny = if rows_down { dy0 + j } else { dy0 + h - 1 - j };
                let drow = &mut dst[ny * dstride + dx0 * bps..][..w * bps];
                if forwards {
                    drow.copy_from_slice(srow);
                } else if bps == 1 {
                    drow.copy_from_slice(srow);
                    drow.reverse();
                } else {
                    for (d, s) in drow.chunks_exact_mut(bps).zip(srow.chunks_exact(bps).rev()) {
                        d.copy_from_slice(s);
                    }
                }
            }
            return;
        }
        // Source rows become columns: source column `i` is the output
        // row `dy0 + i` (or the mirror of it), read top to bottom or
        // bottom to top. A band of adjacent source columns is written
        // per pass, so each source row is read in memory order and the
        // writes go to as many row streams.
        let cols_down = a.1 <= b.1;
        let rows_right = a.0 <= b.0;
        for i0 in (0..w).step_by(ROTATE_BAND_ROWS) {
            let n = ROTATE_BAND_ROWS.min(w - i0);
            for t in 0..h {
                let j = if rows_right { t } else { h - 1 - t };
                let srow = &src[j * sstride + i0 * bps..][..n * bps];
                for (k, sample) in srow.chunks_exact(bps).enumerate() {
                    let i = i0 + k;
                    let ny = if cols_down { dy0 + i } else { dy0 + w - 1 - i };
                    let at = ny * dstride + (dx0 + t) * bps;
                    dst[at..at + bps].copy_from_slice(sample);
                }
            }
        }
    }
}

/// How the rows of a picture taken through `ops` are fed by the
/// picture before them: `(columns, descending)` — whether a row of the
/// oriented picture is a column of the source (an odd number of
/// quarter turns), and whether the first oriented rows come from the
/// last source rows (or columns) instead of the first.
#[cfg(feature = "registry")]
pub(crate) fn oriented_row_source(ops: &[Reorient]) -> (bool, bool) {
    let o = Orientation::of(ops);
    // Any plane larger than one sample on both axes tells: where the
    // first sample lands.
    let (_, y) = o.map((2, 2), (0, 0));
    (o.swaps_axes(), y != 0)
}

/// A grid tile turned to the orientation of its canvas ahead of its
/// placement ([`TileTurner::turn`]): every plane of the tile permuted
/// as the canvas is, so that placing it is a copy of rows.
#[derive(Debug)]
#[doc(hidden)]
pub struct TurnedTile {
    /// Size and layout of the tile as decoded.
    width: u32,
    height: u32,
    format: HeifPixelFormat,
    /// The oriented planes, tight.
    planes: Vec<Vec<u8>>,
}

/// A decoded tile on its way into a [`GridCanvas`].
#[derive(Debug)]
#[doc(hidden)]
pub enum CanvasTile {
    /// As decoded.
    Plain(HeifFrame),
    /// Turned to the canvas orientation.
    Turned(TurnedTile),
}

/// Turns tiles for an oriented [`GridCanvas`] away from the thread
/// that owns the canvas ([`GridCanvas::turner`]).
#[derive(Clone, Copy, Debug)]
#[doc(hidden)]
pub struct TileTurner {
    desc: GridDescriptor,
    orientation: Orientation,
}

impl TileTurner {
    /// The tile turned to the canvas orientation when the canvas takes
    /// its tiles that way (see [`GridCanvas::with_reorientation`]), the
    /// tile itself otherwise.
    pub fn turn(&self, tile: HeifFrame) -> CanvasTile {
        if !GridCanvas::orients(&self.desc, self.orientation, &tile) {
            return CanvasTile::Plain(tile);
        }
        let bps = tile.format.bytes_per_sample();
        let mut planes = Vec::with_capacity(tile.planes.len());
        for (p, plane) in tile.planes.iter().enumerate() {
            let (pw, ph) = tile.plane_dims(p);
            let (pw, ph) = (pw as usize, ph as usize);
            if plane.stride < pw * bps
                || plane.data.len() < (ph.max(1) - 1) * plane.stride + pw * bps
            {
                // Not what its geometry says: placed (and refused) as it is.
                return CanvasTile::Plain(tile);
            }
            let ow = if self.orientation.swaps_axes() {
                ph
            } else {
                pw
            };
            let mut out = vec![0u8; pw * ph * bps];
            self.orientation.blit(
                &mut out,
                ow * bps,
                (pw, ph),
                (0, 0),
                &plane.data,
                plane.stride,
                (pw, ph),
                bps,
            );
            planes.push(out);
        }
        CanvasTile::Turned(TurnedTile {
            width: tile.width,
            height: tile.height,
            format: tile.format,
            planes,
        })
    }
}

/// §6.6.2.3 grid composition. Every tile must share one layout and one
/// size; tiles carrying alpha planes produce an output alpha plane
/// (tiles without one count as opaque).
pub fn composite_grid(desc: &GridDescriptor, tiles: &[HeifFrame]) -> Result<HeifFrame> {
    if tiles.len() != desc.tile_count() {
        return Err(HeifError::invalid(format!(
            "grid: {} tiles for a {}x{} layout",
            tiles.len(),
            desc.rows,
            desc.columns
        )));
    }
    let mut canvas = GridCanvas::new(desc);
    for (i, t) in tiles.iter().enumerate() {
        canvas.place(i, t)?;
    }
    canvas.finish()
}

/// Incremental §6.6.2.3 grid composition: tiles are written straight
/// into the output canvas as they become available (in any order), so
/// a caller decoding tiles one by one — or several at once — never
/// holds more than the canvas plus the tiles in flight. The result is
/// byte-identical to [`composite_grid`] over the same tiles: the first
/// tile placed fixes the tile size and layout, odd tile / canvas sizes
/// in a subsampled layout promote to 4:4:4, tiles are clipped to the
/// `output_width × output_height` canvas, and an alpha plane (opaque
/// where a tile has none) appears as soon as one tile carries alpha.
#[derive(Debug)]
pub struct GridCanvas {
    desc: GridDescriptor,
    /// `(tile width, tile height, layout, promote to 4:4:4)` once the
    /// first tile is placed.
    tile: Option<(u32, u32, HeifPixelFormat, bool)>,
    canvas: Option<HeifFrame>,
    placed: Vec<bool>,
    /// The rotations and mirrors the composed image goes through, in
    /// order, and the one permutation they amount to.
    ops: Vec<Reorient>,
    orientation: Orientation,
    /// The canvas is the oriented image: tiles are written to their
    /// oriented places and `finish` has nothing left to do.
    oriented: bool,
}

impl GridCanvas {
    /// An empty canvas for `desc`.
    pub fn new(desc: &GridDescriptor) -> Self {
        Self::with_reorientation(desc, &[])
    }

    /// An empty canvas for `desc` whose finished image has gone
    /// through `ops` — the rotations and mirrors that lead the grid
    /// item's transformative chain — in order. When the composed
    /// picture goes through them without a change of layout (4:4:4 and
    /// monochrome always, 4:2:0 at even sizes) every tile is written
    /// straight to its oriented place, so the unoriented picture never
    /// exists; otherwise the canvas is composed as usual and
    /// [`GridCanvas::finish`] applies the operations one by one. The
    /// image is the same bytes either way.
    #[doc(hidden)]
    pub fn with_reorientation(desc: &GridDescriptor, ops: &[Reorient]) -> Self {
        Self {
            desc: *desc,
            tile: None,
            canvas: None,
            placed: vec![false; desc.tile_count()],
            ops: ops.to_vec(),
            orientation: Orientation::of(ops),
            oriented: false,
        }
    }

    /// The size and layout of the tiles placed so far (the first tile
    /// fixes them).
    #[cfg(feature = "registry")]
    pub(crate) fn tile_shape(&self) -> Option<(u32, u32, HeifPixelFormat)> {
        self.tile.map(|(w, h, f, _)| (w, h, f))
    }

    /// What turns tiles for this canvas on another thread.
    #[doc(hidden)]
    pub fn turner(&self) -> TileTurner {
        TileTurner {
            desc: self.desc,
            orientation: self.orientation,
        }
    }

    /// Odd tile sizes in a subsampled layout put tile origins on odd
    /// chroma positions, as an odd canvas size does its edge: the
    /// tiles are promoted to 4:4:4.
    fn promotes(desc: &GridDescriptor, chroma: Chroma, tw: u32, th: u32) -> bool {
        needs_444(chroma, tw % 2 == 1, th % 2 == 1)
            || needs_444(
                chroma,
                desc.output_width % 2 == 1,
                desc.output_height % 2 == 1,
            )
    }

    /// Whether a canvas of `desc` whose tiles are like `tile` is
    /// composed oriented, with the tiles turned as they are decoded
    /// (tiles that need the 4:4:4 promotion are turned at placement).
    fn orients(desc: &GridDescriptor, orientation: Orientation, tile: &HeifFrame) -> bool {
        !orientation.is_identity()
            && !Self::promotes(desc, tile.format.chroma, tile.width, tile.height)
            && Orientation::keeps_layout(tile.format.chroma, desc.output_width, desc.output_height)
    }

    /// Check tile `index` of this size and layout against the grid and
    /// the tiles before it, allocating the canvas at the first tile
    /// and its alpha plane at the first tile that has one. Returns the
    /// tile size and whether tiles are promoted to 4:4:4.
    fn admit(
        &mut self,
        index: usize,
        (width, height): (u32, u32),
        format: HeifPixelFormat,
    ) -> Result<(u32, u32, bool)> {
        if index >= self.placed.len() {
            return Err(HeifError::invalid(format!(
                "grid: tile {index} outside the {}x{} layout",
                self.desc.rows, self.desc.columns
            )));
        }
        let (tw, th, first_fmt, promote) = match self.tile {
            Some(v) => v,
            None => {
                let (tw, th) = (width, height);
                let cols = self.desc.columns as u64;
                let rows = self.desc.rows as u64;
                if tw as u64 * cols < self.desc.output_width as u64
                    || th as u64 * rows < self.desc.output_height as u64
                {
                    return Err(HeifError::invalid(format!(
                        "grid: {cols}x{rows} tiles of {tw}x{th} do not cover the {}x{} canvas",
                        self.desc.output_width, self.desc.output_height
                    )));
                }
                let promote = Self::promotes(&self.desc, format.chroma, tw, th);
                let v = (tw, th, format, promote);
                self.tile = Some(v);
                v
            }
        };
        if width != tw || height != th {
            return Err(HeifError::invalid(format!(
                "grid: tile {index} is {width}x{height}, the first tile is {tw}x{th}"
            )));
        }
        if format.chroma != first_fmt.chroma || format.bit_depth != first_fmt.bit_depth {
            return Err(HeifError::unsupported(format!(
                "grid: tile {index} layout {format:?} differs from the first tile's {first_fmt:?}"
            )));
        }
        if self.canvas.is_none() {
            let chroma = if promote {
                Chroma::Yuv444
            } else {
                first_fmt.chroma
            };
            let fmt = HeifPixelFormat::new(chroma, first_fmt.bit_depth, false)?;
            let (w, h) = (self.desc.output_width, self.desc.output_height);
            self.oriented =
                !self.orientation.is_identity() && Orientation::keeps_layout(chroma, w, h);
            let (cw, ch) = if self.oriented && self.orientation.swaps_axes() {
                (h, w)
            } else {
                (w, h)
            };
            self.canvas = Some(HeifFrame::filled(cw, ch, fmt, 0)?);
        }
        let canvas = self.canvas.as_mut().expect("canvas allocated above");
        if format.has_alpha && !canvas.format.has_alpha {
            // Tiles without alpha count as opaque.
            let fmt = canvas.format.with_alpha();
            let mut alpha = HeifFrame::filled(
                canvas.width,
                canvas.height,
                HeifPixelFormat::new(Chroma::Mono, fmt.bit_depth, false)?,
                fmt.max_value(),
            )?;
            canvas.format = fmt;
            canvas.planes.push(alpha.planes.remove(0));
        }
        Ok((tw, th, promote))
    }

    /// For plane `p` of the canvas and tile `index`: the size of the
    /// unoriented canvas plane, the tile's origin in it and the part
    /// of a `tpw × tph` tile plane that lies inside (`None` when the
    /// tile is past the canvas edge on this plane).
    #[allow(clippy::type_complexity)]
    fn plane_region(
        &self,
        p: usize,
        index: usize,
        (tw, th): (u32, u32),
        (tpw, tph): (u32, u32),
    ) -> Option<((usize, usize), (usize, usize), (usize, usize))> {
        let fmt = self.canvas.as_ref()?.format;
        let (shx, shy) = if p == 0 || Some(p) == fmt.alpha_plane() {
            (0, 0)
        } else {
            fmt.chroma.shift()
        };
        let cols = self.desc.columns as usize;
        let (r, c) = ((index / cols) as u32, (index % cols) as u32);
        let (pcw, pch) = fmt.plane_dims(p, self.desc.output_width, self.desc.output_height);
        let (ox, oy) = ((c * tw) >> shx, (r * th) >> shy);
        let w = tpw.min(pcw.saturating_sub(ox));
        let h = tph.min(pch.saturating_sub(oy));
        (w > 0 && h > 0).then_some((
            (pcw as usize, pch as usize),
            (ox as usize, oy as usize),
            (w as usize, h as usize),
        ))
    }

    /// Place tile `index` (row-major).
    pub fn place(&mut self, index: usize, t: &HeifFrame) -> Result<()> {
        let (tw, th, promote) = self.admit(index, (t.width, t.height), t.format)?;
        let src = if promote {
            std::borrow::Cow::Owned(t.promote_to_444()?)
        } else {
            std::borrow::Cow::Borrowed(t)
        };
        if self.oriented {
            let bps = src.format.bytes_per_sample();
            let planes = self
                .canvas
                .as_ref()
                .map_or(0, |c| c.format.plane_count())
                .min(src.format.plane_count());
            for p in 0..planes {
                let (tpw, tph) = src.plane_dims(p);
                let from = &src.planes[p];
                if from.stride < tpw as usize * bps
                    || from.data.len()
                        < (tph.max(1) as usize - 1) * from.stride + tpw as usize * bps
                {
                    return Err(HeifError::invalid(format!(
                        "grid: tile {index} plane {p} holds {} bytes at stride {}, {tpw}x{tph} samples need more",
                        from.data.len(),
                        from.stride
                    )));
                }
                let Some((plane, origin, size)) = self.plane_region(p, index, (tw, th), (tpw, tph))
                else {
                    continue;
                };
                let orientation = self.orientation;
                let to = &mut self.canvas.as_mut().expect("admitted").planes[p];
                orientation.blit(
                    &mut to.data,
                    to.stride,
                    plane,
                    origin,
                    &from.data,
                    from.stride,
                    size,
                    bps,
                );
            }
        } else {
            let cols = self.desc.columns as usize;
            let (r, c) = ((index / cols) as u32, (index % cols) as u32);
            let canvas = self.canvas.as_mut().expect("admitted");
            blit(canvas, (c * tw, r * th), &src, (0, 0), (tw, th));
        }
        self.placed[index] = true;
        Ok(())
    }

    /// Place a tile that came through this canvas's
    /// [`GridCanvas::turner`].
    #[doc(hidden)]
    pub fn place_tile(&mut self, index: usize, tile: &CanvasTile) -> Result<()> {
        let t = match tile {
            CanvasTile::Plain(f) => return self.place(index, f),
            CanvasTile::Turned(t) => t,
        };
        let (tw, th, promote) = self.admit(index, (t.width, t.height), t.format)?;
        if !self.oriented || promote {
            return Err(HeifError::invalid(format!(
                "grid: tile {index} was turned for a canvas that is not composed oriented"
            )));
        }
        let o = self.orientation;
        let bps = t.format.bytes_per_sample();
        let planes = self
            .canvas
            .as_ref()
            .map_or(0, |c| c.format.plane_count())
            .min(t.planes.len());
        for p in 0..planes {
            let (tpw, tph) = t.format.plane_dims(p, t.width, t.height);
            let Some((plane, (ox, oy), (w, h))) = self.plane_region(p, index, (tw, th), (tpw, tph))
            else {
                continue;
            };
            // The part of the tile inside the canvas, in the turned
            // tile and in the oriented canvas: both rectangles start
            // at the smaller of their mapped corners.
            let tile_dims = (tpw as usize, tph as usize);
            let (a, b) = (o.map(tile_dims, (0, 0)), o.map(tile_dims, (w - 1, h - 1)));
            let (sx0, sy0) = (a.0.min(b.0), a.1.min(b.1));
            let (a, b) = (
                o.map(plane, (ox, oy)),
                o.map(plane, (ox + w - 1, oy + h - 1)),
            );
            let (dx0, dy0) = (a.0.min(b.0), a.1.min(b.1));
            let (rw, rh) = if o.swaps_axes() { (h, w) } else { (w, h) };
            let sstride = if o.swaps_axes() {
                tile_dims.1
            } else {
                tile_dims.0
            } * bps;
            let from = &t.planes[p];
            let to = &mut self.canvas.as_mut().expect("admitted").planes[p];
            for y in 0..rh {
                let srow = &from[(sy0 + y) * sstride + sx0 * bps..][..rw * bps];
                to.data[(dy0 + y) * to.stride + dx0 * bps..][..rw * bps].copy_from_slice(srow);
            }
        }
        self.placed[index] = true;
        Ok(())
    }

    /// Mark tile `index` as having no content (a `tili` empty tile):
    /// it renders as neutral grey (mid-code luma and chroma, opaque)
    /// in the layout the placed tiles fixed. At least one real tile must
    /// have been placed first.
    pub fn place_blank(&mut self, index: usize) -> Result<()> {
        let (tw, th, fmt, _) = self.tile.ok_or_else(|| {
            HeifError::invalid("grid: a blank tile needs a placed tile to take its layout from")
        })?;
        let mut blank = HeifFrame::filled(tw, th, fmt, 1 << (fmt.bit_depth - 1))?;
        if let Some(a) = fmt.alpha_plane() {
            let max = fmt.max_value();
            let bps = fmt.bytes_per_sample();
            if bps == 1 {
                blank.planes[a].data.fill(max as u8);
            } else {
                for px in blank.planes[a].data.as_chunks_mut::<2>().0 {
                    px.copy_from_slice(&max.to_le_bytes());
                }
            }
        }
        self.place(index, &blank)
    }

    /// The composed image; every tile must have been placed.
    pub fn finish(self) -> Result<HeifFrame> {
        self.finish_threads(1)
    }

    /// [`GridCanvas::finish`] under a thread budget, which the
    /// rotations of a canvas that was not composed oriented take (the
    /// same bytes for every budget).
    #[doc(hidden)]
    pub fn finish_threads(self, threads: usize) -> Result<HeifFrame> {
        if let Some(missing) = self.placed.iter().position(|p| !p) {
            return Err(HeifError::invalid(format!(
                "grid: tile {missing} of the {}x{} layout was never placed",
                self.desc.rows, self.desc.columns
            )));
        }
        let mut canvas = self
            .canvas
            .ok_or_else(|| HeifError::invalid("grid: no tiles"))?;
        canvas.validate()?;
        if !self.oriented {
            for op in &self.ops {
                canvas = match *op {
                    Reorient::Rotate(0) => continue,
                    Reorient::Rotate(angle) => {
                        apply_irot_threads(&canvas, &Irot::new(angle), threads)?
                    }
                    Reorient::Mirror(axis) => apply_imir(&canvas, &Imir::new(axis))?,
                };
            }
        }
        Ok(canvas)
    }
}

/// One overlay input: its decoded output image (alpha plane attached
/// when it has an alpha auxiliary) and whether its colour samples are
/// pre-multiplied by that alpha (`prem` reference).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct OverlayInput<'a> {
    /// The input image.
    pub frame: &'a HeifFrame,
    /// `prem` reference present from the master to its alpha.
    pub premultiplied: bool,
}
impl<'a> OverlayInput<'a> {
    /// Every field as a positional argument, in declaration order
    /// (the struct is `#[non_exhaustive]`: build it here or from
    /// `Default` where one exists, then read / assign its public fields).
    pub fn new(frame: &'a HeifFrame, premultiplied: bool) -> Self {
        Self {
            frame,
            premultiplied,
        }
    }
}

/// Convert an sRGB `canvas_fill_value` (16-bit R, G, B) to the coded
/// YCbCr triple of an output described by `colr` (H.273 matrices; the
/// MIAF §7.3.6.4 default when `None`).
pub fn fill_to_ycbcr(fill: [u16; 3], depth: u8, colr: Option<&Colr>) -> [u16; 3] {
    let (matrix, full_range) = match colr {
        Some(Colr::Nclx {
            matrix, full_range, ..
        }) => (*matrix, *full_range),
        _ => (6, true),
    };
    let max = ((1u32 << depth) - 1) as f64;
    let r = fill[0] as f64 / 65535.0;
    let g = fill[1] as f64 / 65535.0;
    let b = fill[2] as f64 / 65535.0;
    let scale = |v: f64| (v * max).round().clamp(0.0, max) as u16;
    // H.273 equations 38–41 / Table 4 constants.
    let (kr, kb) = match matrix {
        0 => {
            // Identity (GBR): Y = G, Cb = B, Cr = R (equations 41–43).
            return [scale(g), scale(b), scale(r)];
        }
        1 => (0.2126, 0.0722),
        4 => (0.30, 0.11),
        5 | 6 | 2 => (0.299, 0.114),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        _ => (0.299, 0.114),
    };
    let kg = 1.0 - kr - kb;
    let y = kr * r + kg * g + kb * b;
    let cb = (b - y) / (2.0 * (1.0 - kb));
    let cr = (r - y) / (2.0 * (1.0 - kr));
    let mid = (1u32 << (depth - 1)) as f64;
    let sh = (1u32 << (depth - 8)) as f64;
    if full_range {
        [
            scale(y),
            (cb * max + mid).round().clamp(0.0, max) as u16,
            (cr * max + mid).round().clamp(0.0, max) as u16,
        ]
    } else {
        [
            ((219.0 * y + 16.0) * sh).round().clamp(0.0, max) as u16,
            ((224.0 * cb + 128.0) * sh).round().clamp(0.0, max) as u16,
            ((224.0 * cr + 128.0) * sh).round().clamp(0.0, max) as u16,
        ]
    }
}

/// §6.6.2.2 overlay composition. Every input must share one layout
/// (chroma, depth). `colr` describes the output (used for the fill
/// colour conversion); the fill's `A` seeds the canvas opacity — a
/// translucent fill yields an output alpha plane.
pub fn composite_overlay(
    desc: &OverlayDescriptor,
    inputs: &[OverlayInput<'_>],
    colr: Option<&Colr>,
) -> Result<HeifFrame> {
    if inputs.len() != desc.offsets.len() {
        return Err(HeifError::invalid(format!(
            "iovl: {} inputs for {} offsets",
            inputs.len(),
            desc.offsets.len()
        )));
    }
    let first = inputs
        .first()
        .ok_or_else(|| HeifError::invalid("iovl: no inputs"))?
        .frame;
    // MIAF §7.3.11.3: the inputs share a bit depth. Their chroma
    // sampling may differ once each item's own transforms ran (an
    // odd-sized 4:2:0 input comes out of its `clap` promoted to 4:4:4,
    // an even-sized one does not): mixed samplings compose in 4:4:4.
    for (i, inp) in inputs.iter().enumerate() {
        if inp.frame.format.bit_depth != first.format.bit_depth {
            return Err(HeifError::unsupported(format!(
                "iovl: input {i} bit depth {} differs from input 0's {}",
                inp.frame.format.bit_depth, first.format.bit_depth
            )));
        }
    }
    let mixed_chroma = inputs
        .iter()
        .any(|i| i.frame.format.chroma != first.format.chroma);
    let depth = first.format.bit_depth;
    let max = ((1u32 << depth) - 1) as u64;
    let fill_alpha = (desc.canvas_fill[3] as u64 * max + 32767) / 65535;
    let canvas_translucent = fill_alpha < max;
    // Odd offsets or canvas sizes in a subsampled layout promote to
    // 4:4:4; so does any alpha-carrying input, because §6.9.1 blends
    // "each co-located pixel" and a subsampled chroma plane cannot hold
    // a per-pixel edge (the alpha boundary would smear over 2x2
    // blocks). Monochrome inputs have no chroma to promote: a mono
    // overlay stays mono, alpha or not.
    let any_alpha =
        first.format.chroma != Chroma::Mono && inputs.iter().any(|i| i.frame.format.has_alpha);
    let promote = any_alpha
        || mixed_chroma
        || needs_444(
            first.format.chroma,
            desc.offsets.iter().any(|(h, _)| h.rem_euclid(2) == 1) || desc.output_width % 2 == 1,
            desc.offsets.iter().any(|(_, v)| v.rem_euclid(2) == 1) || desc.output_height % 2 == 1,
        )
        || inputs.iter().any(|i| {
            needs_444(
                first.format.chroma,
                i.frame.width % 2 == 1,
                i.frame.height % 2 == 1,
            )
        });
    let chroma = if promote {
        Chroma::Yuv444
    } else {
        first.format.chroma
    };
    let out_fmt = HeifPixelFormat::new(chroma, depth, canvas_translucent)?;
    let colour_planes = chroma.colour_planes();
    let fill = fill_to_ycbcr(
        [
            desc.canvas_fill[0],
            desc.canvas_fill[1],
            desc.canvas_fill[2],
        ],
        depth,
        colr,
    );
    // Working canvas: colour pre-multiplied by canvas opacity, plus an
    // opacity plane, all in u64 fixed point scaled by `max`.
    let (ow, oh) = (desc.output_width, desc.output_height);
    let mut colour: Vec<Vec<u64>> = Vec::with_capacity(colour_planes);
    let mut dims: Vec<(u32, u32)> = Vec::with_capacity(colour_planes);
    for (p, &fv) in fill.iter().enumerate().take(colour_planes) {
        let (pw, ph) = out_fmt.plane_dims(p, ow, oh);
        dims.push((pw, ph));
        let v = fv as u64 * fill_alpha;
        colour.push(vec![v; pw as usize * ph as usize]);
    }
    let mut opacity: Vec<u64> = vec![fill_alpha; ow as usize * oh as usize];
    let (shx, shy) = chroma.shift();
    for (inp, &(hoff, voff)) in inputs.iter().zip(&desc.offsets) {
        let src = if promote {
            std::borrow::Cow::Owned(inp.frame.promote_to_444()?)
        } else {
            std::borrow::Cow::Borrowed(inp.frame)
        };
        let alpha_plane = src.format.alpha_plane();
        // Visible luma rectangle of this input on the canvas.
        let x0 = hoff.max(0) as i64;
        let y0 = voff.max(0) as i64;
        let x1 = (hoff as i64 + src.width as i64).min(ow as i64);
        let y1 = (voff as i64 + src.height as i64).min(oh as i64);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        for p in 0..colour_planes {
            let (sx, sy) = if p == 0 { (0, 0) } else { (shx, shy) };
            let (pw, _) = dims[p];
            let px0 = x0 >> sx;
            let py0 = y0 >> sy;
            let px1 = (x1 + (1 << sx) - 1) >> sx;
            let py1 = (y1 + (1 << sy) - 1) >> sy;
            for cy in py0..py1 {
                for cx in px0..px1 {
                    // Source sample position in this plane.
                    let lx = (cx << sx) - hoff as i64;
                    let ly = (cy << sy) - voff as i64;
                    let sxp = (lx >> sx) as u32;
                    let syp = (ly >> sy) as u32;
                    let m = src.sample(p, sxp, syp) as u64;
                    // Alpha of this sample: average over the covered luma block.
                    let a = match alpha_plane {
                        None => max,
                        Some(ap) => {
                            let mut sum = 0u64;
                            let mut n = 0u64;
                            for dy in 0..(1 << sy) {
                                for dx in 0..(1 << sx) {
                                    let ax = lx + dx;
                                    let ay = ly + dy;
                                    if ax >= 0
                                        && ay >= 0
                                        && (ax as u32) < src.width
                                        && (ay as u32) < src.height
                                    {
                                        sum += src.sample(ap, ax as u32, ay as u32) as u64;
                                        n += 1;
                                    }
                                }
                            }
                            (sum + n / 2).checked_div(n).unwrap_or(0)
                        }
                    };
                    let idx = cy as usize * pw as usize + cx as usize;
                    let vi = colour[p][idx]; // pre-multiplied by canvas opacity
                    // Straight: vu = m·α + vi·(1 − α); pre-multiplied: vu = m + vi·(1 − α).
                    let m_term = if inp.premultiplied { m * max } else { m * a };
                    colour[p][idx] = (m_term + (vi * (max - a) + max / 2) / max).min(max * max);
                }
            }
        }
        // Opacity: α + a·(1 − α), on the luma grid.
        for cy in y0..y1 {
            for cx in x0..x1 {
                let a = match alpha_plane {
                    None => max,
                    Some(ap) => {
                        src.sample(ap, (cx - hoff as i64) as u32, (cy - voff as i64) as u32) as u64
                    }
                };
                let idx = cy as usize * ow as usize + cx as usize;
                let ci = opacity[idx];
                opacity[idx] = (a + (ci * (max - a) + max / 2) / max).min(max);
            }
        }
    }
    // Resolve: un-premultiply by the canvas opacity.
    let mut out = HeifFrame::zeroed(ow, oh, out_fmt)?;
    for p in 0..colour_planes {
        let (pw, ph) = dims[p];
        let (sx, sy) = if p == 0 { (0, 0) } else { (shx, shy) };
        for y in 0..ph {
            for x in 0..pw {
                let idx = y as usize * pw as usize + x as usize;
                let pre = colour[p][idx];
                // Opacity at this plane position: average of the covered block.
                let mut sum = 0u64;
                let mut n = 0u64;
                for dy in 0..(1u32 << sy) {
                    for dx in 0..(1u32 << sx) {
                        let ax = (x << sx) + dx;
                        let ay = (y << sy) + dy;
                        if ax < ow && ay < oh {
                            sum += opacity[ay as usize * ow as usize + ax as usize];
                            n += 1;
                        }
                    }
                }
                let a = (sum + n / 2).checked_div(n).unwrap_or(0);
                // Fully transparent (a == 0): keep the fill colour.
                let v = match (pre + a / 2).checked_div(a) {
                    Some(q) => q.min(max),
                    None => fill[p] as u64,
                };
                out.set_sample(p, x, y, v as u16);
            }
        }
    }
    if let Some(ap) = out_fmt.alpha_plane() {
        for y in 0..oh {
            for x in 0..ow {
                let a = opacity[y as usize * ow as usize + x as usize].min(max);
                out.set_sample(ap, x, y, a as u16);
            }
        }
    }
    Ok(out)
}

/// A planned `cfen` composition: the output layout, its size, and per
/// input the plane its luma becomes (`None`: ignored). The unpacked
/// shape of [`CfenRegionPlan`]; kept for callers of
/// [`plan_colour_format_enhancement`].
pub type CfenPlan = (HeifPixelFormat, (u32, u32), Vec<Option<usize>>);

/// One channel region of a `cfen` input (HEIF Amd 1:2025 §6.6.2.5.3 as
/// amended by Amd 2:2026): the rectangle of the input's luma plane it
/// occupies and the output plane it feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CfenRegion {
    /// Left luma column of the region in the input (`OrigX`).
    pub x: u32,
    /// Top luma row of the region in the input (`OrigY`).
    pub y: u32,
    /// Region width in luma samples (`EndX - OrigX + 1`).
    pub width: u32,
    /// Region height in luma samples.
    pub height: u32,
    /// Output plane index the region's samples become; `None` for an
    /// unused (`packed_channel_id` 0) or unspecified (1) region, whose
    /// samples are ignored.
    pub plane: Option<usize>,
}

impl CfenRegion {
    /// Every field as a positional argument, in declaration order.
    pub fn new(x: u32, y: u32, width: u32, height: u32, plane: Option<usize>) -> Self {
        Self {
            x,
            y,
            width,
            height,
            plane,
        }
    }
}

/// A planned `cfen` composition over packed and unpacked inputs: the
/// output layout and size, and per input (reference order) the regions
/// of its luma plane — one for an unpacked input, `rows × cols`
/// (row-major) for a packed one.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CfenRegionPlan {
    /// The output sample layout.
    pub format: HeifPixelFormat,
    /// Output width (the Y / G region's).
    pub width: u32,
    /// Output height.
    pub height: u32,
    /// Per input, its regions.
    pub regions: Vec<Vec<CfenRegion>>,
}

impl CfenRegionPlan {
    /// Every field as a positional argument, in declaration order.
    pub fn new(
        format: HeifPixelFormat,
        width: u32,
        height: u32,
        regions: Vec<Vec<CfenRegion>>,
    ) -> Self {
        Self {
            format,
            width,
            height,
            regions,
        }
    }
}

/// A region's role with its `(x, y, width, height)` in the input.
type RoleRect = (CfenRole, (u32, u32, u32, u32));

/// The role of a `cfen` channel in this crate's plane model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CfenRole {
    Plane(usize),
    Alpha,
    Ignored,
}

/// Table 2 (Amd 1, as amended by Amd 2:2026): the role of `channel_id`
/// / `packed_channel_id` `c` under the output `colr`. With
/// `matrix_coefficients = 0` (RGB) 2 / 3 / 4 are R / G / B — this
/// crate's planes G, B, R, so plane 2 / 0 / 1 — otherwise Y / Cb / Cr.
/// Alpha (5) is an alpha plane. `packed` selects the wording of the
/// refusals and admits 0 (an unused packed partition).
fn cfen_role(c: u8, rgb: bool, i: usize, packed: bool) -> Result<CfenRole> {
    let what = if packed {
        "packed_channel_id"
    } else {
        "channel_id"
    };
    Ok(match c {
        0 if packed => CfenRole::Ignored,
        0 => {
            return Err(HeifError::invalid(format!(
                "cfen input {i}: channel_id 0 (shall not be 0)"
            )));
        }
        1 => CfenRole::Ignored,
        2..=4 => CfenRole::Plane(match (rgb, c) {
            (true, 2) => 2,
            (true, 3) => 0,
            (true, _) => 1,
            (false, c) => (c - 2) as usize,
        }),
        5 => CfenRole::Alpha,
        6 => {
            return Err(HeifError::unsupported(format!(
                "cfen input {i}: {what} 6 (depth) has no plane in the output picture"
            )));
        }
        7 => {
            return Err(HeifError::unsupported(format!(
                "cfen input {i}: {what} 7 (K) — no rule selects the CMYK column of Amd 2 Table 2 (the mandatory nclx colr has no four-colour code point; only an added 'prof' ICC profile could label the item CMYK, which the standard does not require) and the output picture has no fourth colour plane"
            )));
        }
        c => {
            return Err(HeifError::unsupported(format!(
                "cfen input {i}: {what} {c} (reserved)"
            )));
        }
    })
}

/// The partition of a packed input's luma plane (Amd 2:2026 §6.6.2.5.3):
/// `cols × rows` cells, each region the cell less a guard band of
/// `2 × *_guard_band_mul2` samples on every side. Returns the cell size
/// `(RegionWidthInLumaSamples, RegionHeightInLumaSamples)` and the
/// region size inside a cell.
///
/// The printed formula reads `image_width / num_cols_minus1`, which
/// divides by zero for one column and places every further region past
/// the picture; a partition of the picture "into (num_cols_minus1+1) ×
/// (num_rows_minus1+1) regions" (the sentence introducing the formula)
/// has cells of `image_width / (num_cols_minus1 + 1)`, the reading used
/// here (integer division: a remainder is outside every region and
/// ignored, as the clause's last sentence allows).
fn cfen_packed_cells(
    (iw, ih): (u32, u32),
    cols: u8,
    rows: u8,
    hor_guard_band_mul2: u8,
    ver_guard_band_mul2: u8,
    i: usize,
) -> Result<((u32, u32), (u32, u32))> {
    if cols == 0 || rows == 0 {
        return Err(HeifError::invalid(format!(
            "cfen input {i}: packed layout with zero columns or rows"
        )));
    }
    let cell_w = iw / cols as u32;
    let cell_h = ih / rows as u32;
    let hg = hor_guard_band_mul2 as u32 * 2;
    let vg = ver_guard_band_mul2 as u32 * 2;
    // OrigX = k·W + hg, EndX = (k+1)·W − (hg + 1): the region spans
    // W − 2·hg samples and must be at least one.
    let rw = cell_w.checked_sub(2 * hg).filter(|w| *w > 0);
    let rh = cell_h.checked_sub(2 * vg).filter(|h| *h > 0);
    match (rw, rh) {
        (Some(rw), Some(rh)) => Ok(((cell_w, cell_h), (rw, rh))),
        _ => Err(HeifError::invalid(format!(
            "cfen input {i}: {iw}x{ih} luma partitioned {cols}x{rows} with guard bands {hg}/{vg} leaves no region samples"
        ))),
    }
}

/// Plan a `cfen` composition (HEIF Amd 1:2025 §6.6.2.5, Amd 2:2026
/// region derivation) for inputs given as their luma plane `(width,
/// height)` and depth: the output layout and, per input, the regions of
/// its luma plane and the output plane each feeds.
///
/// Table 2 (as amended) maps a channel through the output `colr` (see
/// [`CfenRegion`]): Y / Cb / Cr, or R / G / B under an identity matrix;
/// alpha (5) must be at the output size. Depth (6) has no plane here
/// and reserved values are refused. K (7) is refused too: the Amd 2
/// table heads its three columns "depending on the 'colr' box" and no
/// text says which `colr` selects which — an `nclx` is mandatory on
/// the item (Amd 1 §6.6.2.5.1) and H.273 has no four-colour code
/// point, so a CMYK item can only be *labelled* by an additional
/// `prof` ICC profile (HEIF §6.5.5.1; `rICC` cannot carry one,
/// ISO/IEC 14496-12 §12.1.5.1), which the standard never requires;
/// polarity and rendering are undefined, and this crate's picture
/// model has no fourth colour plane to expose the samples in. That the
/// identity matrix selects R / G / B and every other value Y / Cb / Cr
/// is likewise this crate's reading, not a sentence of the clause. A `channel_id` of 0 is refused (Amd 2:
/// "shall not be equal to 0"); a `packed_channel_id` of 0 marks an
/// unused partition. Channels above 1 shall not repeat across the
/// inputs. The chroma layout follows the Cb / Cr region sizes against
/// the luma's (equal: 4:4:4, half width: 4:2:2, half both: 4:2:0);
/// without chroma the output is monochrome. Every input shall have one
/// depth. A packed input is cut per [`cfen_packed_cells`].
pub fn plan_colour_format_enhancement_regions(
    cfen: &crate::derived::ColourFormatEnhancement,
    inputs: &[((u32, u32), u8)],
    colr: Option<&Colr>,
) -> Result<CfenRegionPlan> {
    if inputs.is_empty() {
        return Err(HeifError::invalid(
            "cfen: a colour-format enhancement item needs at least one input image",
        ));
    }
    use crate::derived::CfenInput;
    if cfen.inputs.len() != inputs.len() {
        return Err(HeifError::invalid(format!(
            "cfen: {} channel entries for {} inputs",
            cfen.inputs.len(),
            inputs.len()
        )));
    }
    let rgb = matches!(colr, Some(Colr::Nclx { matrix: 0, .. }));
    // Every region with its role, flattened for the uniqueness and
    // geometry checks, plus the per-input layout.
    let mut roles: Vec<(CfenRole, (u32, u32))> = Vec::new();
    let mut per_input: Vec<Vec<RoleRect>> = Vec::with_capacity(inputs.len());
    for (i, (e, (size, _))) in cfen.inputs.iter().zip(inputs).enumerate() {
        let mut regions = Vec::new();
        match e {
            CfenInput::Channel(c) => {
                regions.push((cfen_role(*c, rgb, i, false)?, (0, 0, size.0, size.1)));
            }
            CfenInput::Packed {
                cols,
                rows,
                hor_guard_band_mul2,
                ver_guard_band_mul2,
                channels,
            } => {
                let n = *cols as usize * *rows as usize;
                if channels.len() != n {
                    return Err(HeifError::invalid(format!(
                        "cfen input {i}: {} packed_channel_id values for a {cols}x{rows} layout",
                        channels.len()
                    )));
                }
                let ((cw, ch), (rw, rh)) = cfen_packed_cells(
                    *size,
                    *cols,
                    *rows,
                    *hor_guard_band_mul2,
                    *ver_guard_band_mul2,
                    i,
                )?;
                let hg = *hor_guard_band_mul2 as u32 * 2;
                let vg = *ver_guard_band_mul2 as u32 * 2;
                for j in 0..*rows as u32 {
                    for k in 0..*cols as u32 {
                        let c = channels[(j * *cols as u32 + k) as usize];
                        regions.push((
                            cfen_role(c, rgb, i, true)?,
                            (k * cw + hg, j * ch + vg, rw, rh),
                        ));
                    }
                }
            }
        }
        for (role, (_, _, w, h)) in &regions {
            match role {
                CfenRole::Plane(p) => {
                    if roles.iter().any(|(r, _)| *r == CfenRole::Plane(*p)) {
                        return Err(HeifError::invalid(format!(
                            "cfen input {i}: duplicate channel (shall not repeat channel_id > 1)"
                        )));
                    }
                }
                CfenRole::Alpha => {
                    if roles.iter().any(|(r, _)| *r == CfenRole::Alpha) {
                        return Err(HeifError::invalid(format!(
                            "cfen input {i}: duplicate alpha"
                        )));
                    }
                }
                CfenRole::Ignored => {}
            }
            roles.push((*role, (*w, *h)));
        }
        per_input.push(regions);
    }
    let depth = inputs[0].1;
    if inputs.iter().any(|(_, d)| *d != depth) {
        return Err(HeifError::unsupported("cfen: inputs of different depths"));
    }
    let find = |p: usize| {
        roles
            .iter()
            .find(|(r, _)| *r == CfenRole::Plane(p))
            .map(|(_, s)| *s)
    };
    // Plane 0 is Y (or G), planes 1 / 2 Cb / Cr (or B / R).
    let (w, h) = find(0).ok_or_else(|| {
        HeifError::unsupported(if rgb {
            "cfen: no G channel"
        } else {
            "cfen: no luma channel"
        })
    })?;
    let chroma = match (find(1), find(2)) {
        (None, None) => Chroma::Mono,
        (Some(a), Some(b)) => {
            if a != b {
                return Err(HeifError::unsupported(
                    "cfen: chroma planes of different sizes",
                ));
            }
            let (aw, ah) = a;
            if (aw, ah) == (w, h) {
                Chroma::Yuv444
            } else if (aw, ah) == (w.div_ceil(2), h) && !rgb {
                Chroma::Yuv422
            } else if (aw, ah) == (w.div_ceil(2), h.div_ceil(2)) && !rgb {
                Chroma::Yuv420
            } else {
                return Err(HeifError::unsupported(format!(
                    "cfen: chroma planes {aw}x{ah} against a {w}x{h} luma"
                )));
            }
        }
        _ => {
            return Err(HeifError::unsupported(
                "cfen: only one of the two chroma channels",
            ));
        }
    };
    let alpha = roles.iter().find(|(r, _)| *r == CfenRole::Alpha);
    if let Some((_, size)) = alpha
        && *size != (w, h)
    {
        return Err(HeifError::unsupported(
            "cfen: alpha plane not at the output size",
        ));
    }
    let format = HeifPixelFormat::new(chroma, depth, alpha.is_some())?;
    let alpha_index = format.alpha_plane();
    let regions = per_input
        .into_iter()
        .map(|regions| {
            regions
                .into_iter()
                .map(|(role, (x, y, w, h))| CfenRegion {
                    x,
                    y,
                    width: w,
                    height: h,
                    plane: match role {
                        CfenRole::Plane(p) => Some(p),
                        CfenRole::Alpha => alpha_index,
                        CfenRole::Ignored => None,
                    },
                })
                .collect()
        })
        .collect();
    Ok(CfenRegionPlan {
        format,
        width: w,
        height: h,
        regions,
    })
}

/// [`plan_colour_format_enhancement_regions`] for unpacked inputs only:
/// per input, `Some(plane index)` (the alpha plane index for channel 5)
/// or `None` (unspecified, ignored). A packed input is refused here —
/// the regions planner carries its layout.
pub fn plan_colour_format_enhancement(
    cfen: &crate::derived::ColourFormatEnhancement,
    inputs: &[((u32, u32), u8)],
    colr: Option<&Colr>,
) -> Result<CfenPlan> {
    let plan = plan_colour_format_enhancement_regions(cfen, inputs, colr)?;
    let mut out = Vec::with_capacity(plan.regions.len());
    for (i, regions) in plan.regions.iter().enumerate() {
        match regions.as_slice() {
            [one] => out.push(one.plane),
            _ => {
                return Err(HeifError::unsupported(format!(
                    "cfen input {i}: packed channels (plan_colour_format_enhancement_regions carries the layout)"
                )));
            }
        }
    }
    Ok((plan.format, (plan.width, plan.height), out))
}

/// Compose a `cfen` derived image (HEIF Amd 1:2025 §6.6.2.5) from its
/// inputs' output images: every region of every input's luma plane
/// becomes the output plane [`plan_colour_format_enhancement_regions`]
/// assigns it (the inputs' chroma, guard bands, unused partitions and
/// any remainder of the partition are ignored, §6.6.2.5.3).
pub fn composite_colour_format_enhancement(
    cfen: &crate::derived::ColourFormatEnhancement,
    inputs: &[HeifFrame],
    colr: Option<&Colr>,
) -> Result<HeifFrame> {
    let geometry: Vec<((u32, u32), u8)> = inputs
        .iter()
        .map(|f| ((f.width, f.height), f.format.bit_depth))
        .collect();
    let plan = plan_colour_format_enhancement_regions(cfen, &geometry, colr)?;
    let mut out = HeifFrame::zeroed(plan.width, plan.height, plan.format)?;
    let bps = plan.format.bytes_per_sample();
    for (f, regions) in inputs.iter().zip(&plan.regions) {
        for r in regions {
            let Some(p) = r.plane else { continue };
            let (pw, ph) = out.plane_dims(p);
            if (pw, ph) != (r.width, r.height) {
                return Err(HeifError::invalid(format!(
                    "cfen: region {}x{} for a {pw}x{ph} output plane",
                    r.width, r.height
                )));
            }
            let src = &f.planes[0];
            let row_bytes = r.width as usize * bps;
            let dst_stride = out.planes[p].stride;
            for y in 0..r.height as usize {
                let s = (r.y as usize + y) * src.stride + r.x as usize * bps;
                let d = y * dst_stride;
                out.planes[p].data[d..d + row_bytes].copy_from_slice(&src.data[s..s + row_bytes]);
            }
        }
    }
    out.validate()?;
    Ok(out)
}

/// Pack channel pictures into one luma plane the way a packed `cfen`
/// input is cut (Amd 2:2026 §6.6.2.5.3, see
/// [`plan_colour_format_enhancement_regions`]): `cells` are the
/// `rows × cols` partitions in row-major order (`None`: an unused
/// partition, `packed_channel_id` 0), every present cell a picture
/// whose plane 0 is the channel — all of one size and depth. The result
/// is a monochrome picture of `cols × (width + 4·hor_guard_band_mul2)`
/// by `rows × (height + 4·ver_guard_band_mul2)` luma samples (a guard
/// band of `2 × *_guard_band_mul2` on every side of every cell), each
/// channel at its region origin, guard bands and unused partitions
/// filled with mid-grey.
pub fn pack_colour_format_channels(
    cells: &[Option<&HeifFrame>],
    cols: u8,
    rows: u8,
    hor_guard_band_mul2: u8,
    ver_guard_band_mul2: u8,
) -> Result<HeifFrame> {
    if cols == 0 || rows == 0 || cells.len() != cols as usize * rows as usize {
        return Err(HeifError::invalid(format!(
            "cfen packing: {} cells for a {cols}x{rows} layout",
            cells.len()
        )));
    }
    let first = cells
        .iter()
        .flatten()
        .next()
        .ok_or_else(|| HeifError::invalid("cfen packing: no channel to pack"))?;
    let (w, h, depth) = (first.width, first.height, first.format.bit_depth);
    if cells
        .iter()
        .flatten()
        .any(|f| (f.width, f.height, f.format.bit_depth) != (w, h, depth))
    {
        return Err(HeifError::invalid(
            "cfen packing: channels of different sizes or depths",
        ));
    }
    let hg = hor_guard_band_mul2 as u32 * 2;
    let vg = ver_guard_band_mul2 as u32 * 2;
    let cell_w = w
        .checked_add(2 * hg)
        .ok_or_else(|| HeifError::invalid("cfen packing: cell width overflow"))?;
    let cell_h = h
        .checked_add(2 * vg)
        .ok_or_else(|| HeifError::invalid("cfen packing: cell height overflow"))?;
    let pw = cell_w
        .checked_mul(cols as u32)
        .ok_or_else(|| HeifError::invalid("cfen packing: picture width overflow"))?;
    let ph = cell_h
        .checked_mul(rows as u32)
        .ok_or_else(|| HeifError::invalid("cfen packing: picture height overflow"))?;
    let format = HeifPixelFormat::new(Chroma::Mono, depth, false)?;
    let mut out = HeifFrame::filled(pw, ph, format, 1 << (depth - 1))?;
    let bps = format.bytes_per_sample();
    let row_bytes = w as usize * bps;
    for (n, cell) in cells.iter().enumerate() {
        let Some(f) = cell else { continue };
        let (j, k) = (n as u32 / cols as u32, n as u32 % cols as u32);
        let (ox, oy) = (k * cell_w + hg, j * cell_h + vg);
        let dst_stride = out.planes[0].stride;
        for y in 0..h {
            let d = (oy + y) as usize * dst_stride + ox as usize * bps;
            out.planes[0].data[d..d + row_bytes].copy_from_slice(f.row(0, y));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(chroma: Chroma, depth: u8, alpha: bool) -> HeifPixelFormat {
        HeifPixelFormat::new(chroma, depth, alpha).unwrap()
    }

    /// A 4×4 4:4:4 8-bit frame whose luma is `y * 16 + x`.
    fn ramp(w: u32, h: u32, chroma: Chroma) -> HeifFrame {
        let mut f = HeifFrame::zeroed(w, h, fmt(chroma, 8, false)).unwrap();
        for y in 0..h {
            for x in 0..w {
                f.set_sample(0, x, y, (y * 16 + x) as u16);
            }
        }
        if chroma != Chroma::Mono {
            let (cw, ch) = f.plane_dims(1);
            for y in 0..ch {
                for x in 0..cw {
                    f.set_sample(1, x, y, (100 + y * 16 + x) as u16);
                    f.set_sample(2, x, y, (200 + y * 16 + x) as u16);
                }
            }
        }
        f
    }

    #[test]
    fn crop_even_keeps_chroma_layout_odd_promotes() {
        let f = ramp(8, 8, Chroma::Yuv420);
        let c = crop(&f, 2, 4, 4, 2).unwrap();
        assert_eq!(c.format.chroma, Chroma::Yuv420);
        assert_eq!(c.sample(0, 0, 0), 4 * 16 + 2);
        assert_eq!(c.sample(1, 0, 0), 100 + 2 * 16 + 1);
        let o = crop(&f, 1, 0, 3, 3).unwrap();
        assert_eq!(o.format.chroma, Chroma::Yuv444);
        assert_eq!(o.sample(0, 0, 0), 1);
        assert_eq!(o.sample(1, 0, 0), 100, "chroma replicated from (0,0)");
        assert!(crop(&f, 7, 0, 2, 2).is_err());
    }

    #[test]
    fn clap_1x1_from_64x64() {
        let f = ramp(64, 64, Chroma::Yuv420);
        let c = Clap {
            width_n: 1,
            width_d: 1,
            height_n: 1,
            height_d: 1,
            horiz_off_n: -63,
            horiz_off_d: 2,
            vert_off_n: -63,
            vert_off_d: 2,
        };
        let out = apply_clap(&f, &c).unwrap();
        assert_eq!((out.width, out.height), (1, 1));
        assert_eq!(out.sample(0, 0, 0), 0);
    }

    #[test]
    fn rotation_and_mirroring() {
        let f = ramp(4, 2, Chroma::Yuv444);
        let r = apply_irot(&f, &Irot { angle: 1 }).unwrap();
        assert_eq!((r.width, r.height), (2, 4));
        // Anti-clockwise 90°: the top-right source pixel (3,0) lands at
        // the top-left (0,0); (0,0) lands at the bottom-left (0,3).
        assert_eq!(r.sample(0, 0, 0), 3);
        assert_eq!(r.sample(0, 0, 3), 0);
        assert_eq!(r.sample(0, 1, 0), 16 + 3);
        let r2 = apply_irot(&f, &Irot { angle: 2 }).unwrap();
        assert_eq!(r2.sample(0, 0, 0), 16 + 3);
        let r3 = apply_irot(&f, &Irot { angle: 3 }).unwrap();
        assert_eq!(r3.sample(0, 0, 0), 16);
        assert_eq!(r3.sample(0, 1, 3), 3);
        // Four quarter turns are the identity.
        let mut q = f.clone();
        for _ in 0..4 {
            q = apply_irot(&q, &Irot { angle: 1 }).unwrap();
        }
        assert_eq!(q, f);
        let v = apply_imir(&f, &Imir { axis: 0 }).unwrap();
        assert_eq!(v.sample(0, 0, 0), 16);
        let h = apply_imir(&f, &Imir { axis: 1 }).unwrap();
        assert_eq!(h.sample(0, 0, 0), 3);
        assert_eq!(h.sample(2, 0, 1), 200 + 16 + 3);
        // Odd 4:2:0 rotation promotes to 4:4:4.
        let odd = ramp(3, 2, Chroma::Yuv420);
        let ro = apply_irot(&odd, &Irot { angle: 1 }).unwrap();
        assert_eq!(ro.format.chroma, Chroma::Yuv444);
        assert_eq!((ro.width, ro.height), (2, 3));
        // A quarter turn of 4:2:2 (even extents) has no 4:2:2 result —
        // the subsampled axis would become vertical — so it promotes;
        // a half turn keeps the layout.
        let f422 = ramp(4, 2, Chroma::Yuv422);
        let q = apply_irot(&f422, &Irot { angle: 1 }).unwrap();
        assert_eq!(q.format.chroma, Chroma::Yuv444);
        assert_eq!((q.width, q.height), (2, 4));
        assert_eq!(q.sample(0, 0, 0), 3);
        assert_eq!(q.sample(1, 0, 0), f422.sample(1, 1, 0));
        q.validate().unwrap();
        let half = apply_irot(&f422, &Irot { angle: 2 }).unwrap();
        assert_eq!(half.format.chroma, Chroma::Yuv422);
        half.validate().unwrap();
        let q3 = apply_irot(&f422, &Irot { angle: 3 }).unwrap();
        assert_eq!(
            (q3.format.chroma, q3.width, q3.height),
            (Chroma::Yuv444, 2, 4)
        );
        // 16-bit horizontal mirror.
        let mut deep = HeifFrame::zeroed(3, 1, fmt(Chroma::Mono, 10, false)).unwrap();
        deep.set_sample(0, 0, 0, 1000);
        deep.set_sample(0, 2, 0, 7);
        let m = apply_imir(&deep, &Imir { axis: 1 }).unwrap();
        assert_eq!(m.sample(0, 0, 0), 7);
        assert_eq!(m.sample(0, 2, 0), 1000);
    }

    /// A mirror along an odd subsampled extent promotes to 4:4:4: the
    /// reversed chroma plane would pair every chroma sample with the
    /// wrong luma columns (the last source chroma column covers one
    /// luma column only). Each output pixel must keep the chroma
    /// sample its source pixel had.
    #[test]
    fn mirror_of_an_odd_subsampled_picture_keeps_each_pixel_s_chroma() {
        for chroma in [Chroma::Yuv420, Chroma::Yuv422] {
            let f = ramp(5, 3, chroma);
            let (sx, sy) = chroma.shift();
            let h = apply_imir(&f, &Imir { axis: 1 }).unwrap();
            assert_eq!(h.format.chroma, Chroma::Yuv444, "{chroma:?} odd width");
            let v = apply_imir(&f, &Imir { axis: 0 }).unwrap();
            assert_eq!(
                v.format.chroma,
                if sy == 1 { Chroma::Yuv444 } else { chroma },
                "{chroma:?} odd height"
            );
            for y in 0..3u32 {
                for x in 0..5u32 {
                    for p in 0..3 {
                        let src = |x: u32, y: u32| {
                            if p == 0 {
                                f.sample(0, x, y)
                            } else {
                                f.sample(p, x >> sx, y >> sy)
                            }
                        };
                        assert_eq!(h.sample(p, x, y), src(4 - x, y), "h {chroma:?} {p} {x},{y}");
                        let got = if p == 0 || v.format.chroma == Chroma::Yuv444 {
                            v.sample(p, x, y)
                        } else {
                            v.sample(p, x >> sx, y >> sy)
                        };
                        assert_eq!(got, src(x, 2 - y), "v {chroma:?} {p} {x},{y}");
                    }
                }
            }
            // Even extents keep the layout.
            let even = ramp(4, 2, chroma);
            for axis in 0..2 {
                assert_eq!(
                    apply_imir(&even, &Imir { axis }).unwrap().format.chroma,
                    chroma
                );
            }
        }
    }

    /// §6.5.10 sample by sample — the definition the band-wise
    /// rotation must reproduce byte for byte.
    fn rotate_by_definition(src: &HeifFrame, angle: u8) -> HeifFrame {
        let (ow, oh) = if angle % 2 == 1 {
            (src.height, src.width)
        } else {
            (src.width, src.height)
        };
        let mut out = HeifFrame::zeroed(ow, oh, src.format).unwrap();
        for p in 0..src.format.plane_count() {
            let (pw, ph) = src.plane_dims(p);
            for y in 0..ph {
                for x in 0..pw {
                    let (nx, ny) = match angle {
                        1 => (y, pw - 1 - x),
                        2 => (pw - 1 - x, ph - 1 - y),
                        _ => (ph - 1 - y, x),
                    };
                    out.set_sample(p, nx, ny, src.sample(p, x, y));
                }
            }
        }
        out
    }

    #[test]
    fn rotation_matches_the_definition_on_every_geometry() {
        // Sizes around the band height, 8- and 10-bit, with and without
        // alpha, 4:4:4 / 4:2:0 / mono, tight and padded strides.
        for (w, h) in [
            (1, 1),
            (2, 6),
            (31, 2),
            (32, 32),
            (34, 30),
            (66, 4),
            (4, 130),
            (97, 65),
        ] {
            for (chroma, depth, alpha) in [
                (Chroma::Yuv444, 8, false),
                (Chroma::Yuv444, 10, true),
                (Chroma::Yuv420, 8, true),
                (Chroma::Yuv420, 10, false),
                (Chroma::Mono, 8, false),
            ] {
                if chroma == Chroma::Yuv420 && (w % 2 == 1 || h % 2 == 1) {
                    continue; // promoted first: covered by the 4:4:4 rows
                }
                let format = fmt(chroma, depth, alpha);
                let mut f = HeifFrame::zeroed(w, h, format).unwrap();
                let mut v = 1u32;
                for p in 0..format.plane_count() {
                    let (pw, ph) = f.plane_dims(p);
                    for y in 0..ph {
                        for x in 0..pw {
                            v = v.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                            f.set_sample(p, x, y, ((v >> 16) & ((1 << depth) - 1)) as u16);
                        }
                    }
                }
                // The same picture with padded rows.
                let mut padded = f.clone();
                for pl in &mut padded.planes {
                    let rows = pl.data.len() / pl.stride;
                    let stride = pl.stride + 6;
                    let mut data = vec![0xEEu8; rows * stride];
                    for r in 0..rows {
                        data[r * stride..r * stride + pl.stride]
                            .copy_from_slice(&pl.data[r * pl.stride..(r + 1) * pl.stride]);
                    }
                    pl.data = data;
                    pl.stride = stride;
                }
                for angle in 1..=3u8 {
                    let want = rotate_by_definition(&f, angle);
                    let got = apply_irot(&f, &Irot { angle }).unwrap();
                    assert_eq!(
                        got, want,
                        "{w}x{h} {chroma:?} {depth} {alpha} angle {angle}"
                    );
                    let got = apply_irot(&padded, &Irot { angle }).unwrap();
                    assert_eq!(got, want, "padded {w}x{h} {chroma:?} angle {angle}");
                    for threads in [2, 3, 8] {
                        let got = apply_irot_threads(&padded, &Irot { angle }, threads).unwrap();
                        assert_eq!(got, want, "{threads} threads {w}x{h} angle {angle}");
                    }
                }
            }
        }
        // A picture large enough for the workers to split (uneven
        // band counts on both axes).
        let mut big = HeifFrame::zeroed(1100, 770, fmt(Chroma::Yuv420, 8, false)).unwrap();
        let mut v = 7u32;
        for pl in &mut big.planes {
            for b in &mut pl.data {
                v = v.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                *b = (v >> 16) as u8;
            }
        }
        for angle in 1..=3u8 {
            let want = rotate_by_definition(&big, angle);
            for threads in [1, 2, 3, 5, 8, 64] {
                let got = apply_irot_threads(&big, &Irot { angle }, threads).unwrap();
                assert!(got == want, "big picture, angle {angle}, {threads} threads");
            }
        }
        // A plane shorter than its geometry is refused, not read past.
        let mut short = HeifFrame::zeroed(8, 8, fmt(Chroma::Mono, 8, false)).unwrap();
        short.planes[0].data.truncate(40);
        assert!(apply_irot(&short, &Irot { angle: 1 }).is_err());
    }

    #[test]
    fn transform_chain_order_and_essential_filter() {
        let f = ramp(4, 2, Chroma::Yuv444);
        let chain = vec![
            PropertyEntry {
                index: 1,
                essential: true,
                property: Property::Irot(Irot { angle: 1 }),
            },
            PropertyEntry {
                index: 2,
                essential: false,
                property: Property::Imir(Imir { axis: 1 }),
            },
        ];
        let all = apply_transforms(&f, &chain, false).unwrap();
        assert_eq!((all.width, all.height), (2, 4));
        assert_eq!(all.sample(0, 0, 0), 16 + 3);
        let ess = apply_transforms(&f, &chain, true).unwrap();
        assert_eq!(ess.sample(0, 0, 0), 3);
        let iscl = vec![PropertyEntry {
            index: 1,
            essential: true,
            property: Property::Iscl(crate::props::Iscl {
                width_num: 1,
                width_den: 2,
                height_num: 1,
                height_den: 2,
            }),
        }];
        let half = apply_transforms(&f, &iscl, false).unwrap();
        assert_eq!(
            (half.width, half.height),
            (f.width.div_ceil(2), f.height.div_ceil(2))
        );
    }

    /// §6.3: a non-essential aperture that does not fit its input is
    /// left out of the chain (the rest applies); an essential one is
    /// an error; one that fits applies whatever its flag.
    #[test]
    fn non_essential_clap_that_does_not_fit_is_left_out() {
        use crate::props::Clap;
        let f = ramp(4, 2, Chroma::Yuv444);
        let chain = |essential: bool, w: u32, h: u32| {
            vec![
                PropertyEntry {
                    index: 1,
                    essential,
                    property: Property::Clap(Clap::integer(w, h, 0, 0)),
                },
                PropertyEntry {
                    index: 2,
                    essential: false,
                    property: Property::Irot(Irot { angle: 1 }),
                },
            ]
        };
        let turned = apply_irot(&f, &Irot { angle: 1 }).unwrap();
        let out = apply_transforms(&f, &chain(false, 40, 20), false).unwrap();
        assert_eq!(out, turned);
        let owned = apply_transforms_owned(f.clone(), &chain(false, 40, 20), false).unwrap();
        assert_eq!(owned, turned);
        assert!(apply_transforms(&f, &chain(true, 40, 20), false).is_err());
        assert!(apply_transforms_owned(f.clone(), &chain(true, 40, 20), false).is_err());
        for essential in [false, true] {
            let cut = apply_transforms(&f, &chain(essential, 2, 2), false).unwrap();
            assert_eq!((cut.width, cut.height), (2, 2));
        }
    }

    #[test]
    fn area_resize_averages_on_shrink_and_interpolates_on_grow() {
        // 4x2 mono: rows [0 10 20 30] / [40 50 60 70].
        let mut f = HeifFrame::zeroed(4, 2, fmt(Chroma::Mono, 8, false)).unwrap();
        for y in 0..2 {
            for x in 0..4 {
                f.set_sample(0, x, y, (x * 10 + y * 40) as u16);
            }
        }
        let half = resize_area(&f, 2, 1).unwrap();
        assert_eq!((half.width, half.height), (2, 1));
        assert_eq!(half.sample(0, 0, 0), 25, "mean of 0 10 40 50");
        assert_eq!(half.sample(0, 1, 0), 45, "mean of 20 30 60 70");
        // ceil(4 × 2 / 3) = 3 columns: box filter over 4/3-sample windows.
        let third = resize_area(&f, 3, 2).unwrap();
        assert_eq!(third.width, 3);
        assert_eq!(third.sample(0, 0, 0), 2, "(0×256 + 10×85) / 341 = 2.49");
        assert_eq!(third.sample(0, 2, 1), 67, "(60×86 + 70×256) / 342 = 67.5");
        // Upscale 2x: linear interpolation between neighbouring centres.
        let up = resize_area(&f, 8, 2).unwrap();
        assert_eq!(up.width, 8);
        assert_eq!(up.sample(0, 0, 0), 0, "edge replicates");
        assert_eq!(up.sample(0, 7, 0), 30, "edge replicates");
        assert_eq!(up.sample(0, 1, 0), 3, "¼ of the way to 10");
        assert_eq!(up.sample(0, 2, 0), 8, "¾ of the way to 10");
        // 4:2:0 chroma planes are resized at their own resolution and
        // stay consistent with the luma geometry.
        let g = HeifFrame::filled(6, 4, fmt(Chroma::Yuv420, 10, false), 700).unwrap();
        let s = apply_iscl(
            &g,
            &crate::props::Iscl {
                width_num: 1,
                width_den: 4,
                height_num: 3,
                height_den: 2,
            },
        )
        .unwrap();
        assert_eq!((s.width, s.height), (2, 6));
        s.validate().unwrap();
        assert_eq!(s.plane_dims(1), (1, 3));
        assert_eq!(s.sample(1, 0, 2), 700);
    }

    /// A grid canvas given the rotations and mirrors that follow it
    /// is, for every chain, layout, tile size and trim, the canvas
    /// composed and then taken through the chain one operation at a
    /// time — whether the tiles are placed as decoded or turned by
    /// the canvas's turner first, in any order.
    #[test]
    fn oriented_grid_is_the_grid_then_the_chain() {
        // A tile whose every sample names its tile, plane and position.
        let tile = |i: u32, w: u32, h: u32, chroma: Chroma, depth: u8, alpha: bool| {
            let mut f = HeifFrame::zeroed(w, h, fmt(chroma, depth, alpha)).unwrap();
            let max = u32::from(f.format.max_value());
            for p in 0..f.format.plane_count() {
                let (pw, ph) = f.plane_dims(p);
                for y in 0..ph {
                    for x in 0..pw {
                        let v = (i * 59 + p as u32 * 31 + y * 7 + x * 3 + 1) % (max + 1);
                        f.set_sample(p, x, y, v as u16);
                    }
                }
            }
            f
        };
        let single = [
            Reorient::Rotate(0),
            Reorient::Rotate(1),
            Reorient::Rotate(2),
            Reorient::Rotate(3),
            Reorient::Mirror(0),
            Reorient::Mirror(1),
        ];
        let mut chains: Vec<Vec<Reorient>> = vec![Vec::new()];
        for a in single {
            chains.push(vec![a]);
            for b in single {
                chains.push(vec![a, b]);
                chains.push(vec![a, b, Reorient::Rotate(1)]);
                chains.push(vec![a, b, Reorient::Mirror(0)]);
            }
        }
        // (chroma, depth, tile size, columns x rows, canvas, tiles with alpha)
        #[allow(clippy::type_complexity)]
        let cases: [(Chroma, u8, (u32, u32), (u16, u16), (u32, u32), &[usize]); 8] = [
            (Chroma::Yuv420, 8, (8, 6), (3, 2), (24, 12), &[]),
            (Chroma::Yuv420, 8, (8, 6), (3, 2), (22, 10), &[]),
            (Chroma::Yuv420, 10, (8, 6), (2, 3), (14, 16), &[1, 4]),
            (Chroma::Yuv420, 8, (8, 6), (3, 2), (21, 11), &[]),
            (Chroma::Yuv420, 8, (7, 5), (2, 2), (12, 9), &[0]),
            (Chroma::Yuv444, 8, (5, 3), (3, 3), (13, 8), &[]),
            (Chroma::Mono, 12, (40, 36), (2, 2), (71, 70), &[3]),
            (Chroma::Yuv422, 8, (8, 6), (2, 2), (16, 12), &[]),
        ];
        for (chroma, depth, (tw, th), (cols, rows), (ow, oh), with_alpha) in cases {
            let d = GridDescriptor {
                rows,
                columns: cols,
                output_width: ow,
                output_height: oh,
            };
            let n = d.tile_count();
            let tiles: Vec<HeifFrame> = (0..n)
                .map(|i| tile(i as u32, tw, th, chroma, depth, with_alpha.contains(&i)))
                .collect();
            let plain = composite_grid(&d, &tiles).unwrap();
            for chain in &chains {
                let mut want = plain.clone();
                for op in chain {
                    want = match *op {
                        Reorient::Rotate(a) => apply_irot(&want, &Irot::new(a)).unwrap(),
                        Reorient::Mirror(a) => apply_imir(&want, &Imir::new(a)).unwrap(),
                    };
                }
                let want = want.tight();
                let tag = format!("{chroma:?} {tw}x{th} tiles, {ow}x{oh} canvas, {chain:?}");
                // Placed as decoded, last tile first.
                let mut canvas = GridCanvas::with_reorientation(&d, chain);
                for i in (0..n).rev() {
                    canvas.place(i, &tiles[i]).unwrap();
                }
                let got = canvas.finish().unwrap();
                assert_eq!((got.width, got.height), (want.width, want.height), "{tag}");
                assert_eq!(got.format, want.format, "{tag}");
                assert_eq!(got.tight().planes, want.planes, "{tag}: placed");
                // Through the turner, odd tiles first.
                let mut canvas = GridCanvas::with_reorientation(&d, chain);
                let turner = canvas.turner();
                for i in (0..n).filter(|i| i % 2 == 1).chain((0..n).step_by(2)) {
                    let t = turner.turn(tiles[i].clone());
                    canvas.place_tile(i, &t).unwrap();
                }
                let got = canvas.finish_threads(3).unwrap();
                assert_eq!(got.format, want.format, "{tag}");
                assert_eq!(got.tight().planes, want.planes, "{tag}: turned");
            }
        }
        // The eight orientations are closed under the operations and
        // the chain's reduction agrees with the sample mapping.
        let o = Orientation::of(&[
            Reorient::Rotate(1),
            Reorient::Mirror(1),
            Reorient::Rotate(1),
        ]);
        assert_eq!(o, Orientation::of(&[Reorient::Mirror(1)]));
        assert!(
            Orientation::of(&[
                Reorient::Mirror(0),
                Reorient::Mirror(1),
                Reorient::Rotate(2)
            ])
            .is_identity()
        );
    }

    #[test]
    fn grid_assembles_row_major_and_trims() {
        let mk = |v: u16| HeifFrame::filled(2, 2, fmt(Chroma::Yuv420, 8, false), v).unwrap();
        let tiles = [mk(1), mk(2), mk(3), mk(4)];
        let d = GridDescriptor {
            rows: 2,
            columns: 2,
            output_width: 3,
            output_height: 4,
        };
        let g = composite_grid(&d, &tiles).unwrap();
        assert_eq!((g.width, g.height), (3, 4));
        assert_eq!(g.format.chroma, Chroma::Yuv444, "odd output width promotes");
        assert_eq!(g.sample(0, 0, 0), 1);
        assert_eq!(g.sample(0, 2, 0), 2);
        assert_eq!(g.sample(0, 0, 3), 3);
        assert_eq!(g.sample(0, 2, 3), 4);
        let d4 = GridDescriptor {
            output_width: 4,
            output_height: 4,
            ..d
        };
        let g4 = composite_grid(&d4, &tiles).unwrap();
        assert_eq!(g4.format.chroma, Chroma::Yuv420);
        assert_eq!(g4.sample(1, 1, 1), 4);
        assert!(composite_grid(&d, &tiles[..3]).is_err());
        let big = GridDescriptor {
            output_width: 5,
            ..d
        };
        assert!(composite_grid(&big, &tiles).is_err());
        // Alpha on one tile → output alpha, other tiles opaque.
        let mut with_a = mk(9)
            .with_alpha_plane(&HeifFrame::filled(2, 2, fmt(Chroma::Mono, 8, false), 10).unwrap())
            .unwrap();
        with_a.format.has_alpha = true;
        let tiles_a = [with_a, mk(2), mk(3), mk(4)];
        let ga = composite_grid(&d4, &tiles_a).unwrap();
        assert!(ga.format.has_alpha);
        assert_eq!(ga.sample(3, 0, 0), 10);
        assert_eq!(ga.sample(3, 3, 3), 255);
    }

    #[test]
    fn fill_colour_conversion() {
        // Neutral grey is depth-scaled luma with mid chroma for every matrix.
        assert_eq!(
            fill_to_ycbcr([16384, 16384, 16384], 8, None),
            [64, 128, 128]
        );
        assert_eq!(
            fill_to_ycbcr([65535, 65535, 65535], 10, None),
            [1023, 512, 512]
        );
        let limited = Colr::Nclx {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: false,
        };
        assert_eq!(
            fill_to_ycbcr([65535, 65535, 65535], 8, Some(&limited)),
            [235, 128, 128]
        );
        assert_eq!(fill_to_ycbcr([0, 0, 0], 8, Some(&limited)), [16, 128, 128]);
        // Identity matrix keeps GBR.
        let id = Colr::Nclx {
            primaries: 1,
            transfer: 13,
            matrix: 0,
            full_range: true,
        };
        assert_eq!(
            fill_to_ycbcr([65535, 0, 32768], 8, Some(&id)),
            [0, 128, 255]
        );
        // Pure red, BT.601 full range: Y ≈ 76, Cb ≈ 85, Cr = 255.
        assert_eq!(fill_to_ycbcr([65535, 0, 0], 8, None), [76, 85, 255]);
    }

    /// A monochrome overlay stays monochrome — alpha inputs and odd
    /// offsets only promote layouts that have chroma to promote.
    #[test]
    fn mono_overlay_with_alpha_stays_mono() {
        let base = HeifFrame::filled(5, 3, fmt(Chroma::Mono, 12, false), 500).unwrap();
        let mut stamp = HeifFrame::filled(2, 2, fmt(Chroma::Mono, 12, true), 4000).unwrap();
        stamp.set_sample(1, 0, 0, 4095);
        stamp.set_sample(1, 1, 0, 0);
        stamp.set_sample(1, 0, 1, 2048);
        stamp.set_sample(1, 1, 1, 4095);
        let d = OverlayDescriptor {
            canvas_fill: [0, 0, 0, 65535],
            output_width: 5,
            output_height: 3,
            offsets: vec![(0, 0), (3, 1)],
        };
        let out = composite_overlay(
            &d,
            &[
                OverlayInput {
                    frame: &base,
                    premultiplied: false,
                },
                OverlayInput {
                    frame: &stamp,
                    premultiplied: false,
                },
            ],
            None,
        )
        .unwrap();
        assert_eq!(out.format.chroma, Chroma::Mono);
        assert_eq!(out.planes.len(), 1);
        assert_eq!(out.sample(0, 3, 1), 4000);
        assert_eq!(out.sample(0, 4, 1), 500);
        assert_eq!(
            out.sample(0, 3, 2) as u32,
            (4000u32 * 2048 + 500 * 2047 + 2047) / 4095
        );
        assert_eq!(out.sample(0, 4, 2), 4000);
    }

    #[test]
    fn overlay_paints_offsets_and_alpha() {
        let base = HeifFrame::filled(4, 4, fmt(Chroma::Yuv444, 8, false), 10).unwrap();
        let mut stamp = HeifFrame::filled(2, 2, fmt(Chroma::Yuv444, 8, true), 200).unwrap();
        // Alpha: left column opaque, right column half.
        for y in 0..2 {
            stamp.set_sample(3, 0, y, 255);
            stamp.set_sample(3, 1, y, 128);
        }
        let d = OverlayDescriptor {
            canvas_fill: [0, 0, 0, 65535],
            output_width: 4,
            output_height: 4,
            offsets: vec![(0, 0), (1, 1)],
        };
        let out = composite_overlay(
            &d,
            &[
                OverlayInput {
                    frame: &base,
                    premultiplied: false,
                },
                OverlayInput {
                    frame: &stamp,
                    premultiplied: false,
                },
            ],
            None,
        )
        .unwrap();
        assert!(!out.format.has_alpha);
        assert_eq!(out.sample(0, 0, 0), 10);
        assert_eq!(out.sample(0, 1, 1), 200, "opaque stamp column");
        // half: 200*128/255 + 10*127/255 ≈ 100.4 + 4.98 = 105.
        assert_eq!(out.sample(0, 2, 1), 105);
        assert_eq!(out.sample(0, 3, 3), 10);
        // Pre-multiplied input: vu = m + vi(1-α).
        let out_p = composite_overlay(
            &d,
            &[
                OverlayInput {
                    frame: &base,
                    premultiplied: false,
                },
                OverlayInput {
                    frame: &stamp,
                    premultiplied: true,
                },
            ],
            None,
        )
        .unwrap();
        assert_eq!(out_p.sample(0, 2, 1), 205);
        // Negative offset clips; canvas outside inputs shows the fill.
        let d2 = OverlayDescriptor {
            canvas_fill: [65535, 65535, 65535, 65535],
            output_width: 3,
            output_height: 3,
            offsets: vec![(-2, -2)],
        };
        let o2 = composite_overlay(
            &d2,
            &[OverlayInput {
                frame: &base,
                premultiplied: false,
            }],
            None,
        )
        .unwrap();
        assert_eq!(o2.sample(0, 0, 0), 10);
        assert_eq!(o2.sample(0, 2, 2), 255);
        assert_eq!(o2.sample(1, 2, 2), 128);
        // Translucent canvas → output alpha; a transparent hole keeps
        // the fill colour with alpha 0.
        let d3 = OverlayDescriptor {
            canvas_fill: [0, 0, 0, 0],
            output_width: 4,
            output_height: 4,
            offsets: vec![(1, 1)],
        };
        let o3 = composite_overlay(
            &d3,
            &[OverlayInput {
                frame: &stamp,
                premultiplied: false,
            }],
            None,
        )
        .unwrap();
        assert!(o3.format.has_alpha);
        assert_eq!(o3.sample(3, 0, 0), 0);
        assert_eq!(o3.sample(3, 1, 1), 255);
        assert_eq!(o3.sample(3, 2, 1), 128);
        assert_eq!(o3.sample(0, 1, 1), 200);
        assert_eq!(o3.sample(0, 2, 1), 200, "un-premultiplied colour survives");
        // Odd offset in 4:2:0 promotes to 4:4:4.
        let b420 = HeifFrame::filled(4, 4, fmt(Chroma::Yuv420, 8, false), 10).unwrap();
        let s420 = HeifFrame::filled(2, 2, fmt(Chroma::Yuv420, 8, false), 99).unwrap();
        let d4 = OverlayDescriptor {
            canvas_fill: [0, 0, 0, 65535],
            output_width: 4,
            output_height: 4,
            offsets: vec![(0, 0), (1, 0)],
        };
        let o4 = composite_overlay(
            &d4,
            &[
                OverlayInput {
                    frame: &b420,
                    premultiplied: false,
                },
                OverlayInput {
                    frame: &s420,
                    premultiplied: false,
                },
            ],
            None,
        )
        .unwrap();
        assert_eq!(o4.format.chroma, Chroma::Yuv444);
        assert_eq!(o4.sample(0, 1, 0), 99);
        assert_eq!(o4.sample(0, 3, 0), 10);
        // Even offsets keep 4:2:0.
        let d5 = OverlayDescriptor {
            offsets: vec![(0, 0), (2, 2)],
            ..d4.clone()
        };
        let o5 = composite_overlay(
            &d5,
            &[
                OverlayInput {
                    frame: &b420,
                    premultiplied: false,
                },
                OverlayInput {
                    frame: &s420,
                    premultiplied: false,
                },
            ],
            None,
        )
        .unwrap();
        assert_eq!(o5.format.chroma, Chroma::Yuv420);
        assert_eq!(o5.sample(0, 3, 3), 99);
        assert_eq!(o5.sample(1, 1, 1), 99);
        assert_eq!(o5.sample(1, 0, 0), 10);
    }

    #[test]
    fn owned_alpha_attachment_is_the_borrowed_one() {
        let ramp_alpha = |w: u32, h: u32, chroma: Chroma, depth: u8| {
            let mut a = HeifFrame::filled(w, h, fmt(chroma, depth, false), 0).unwrap();
            for y in 0..h {
                for x in 0..w {
                    a.set_sample(0, x, y, ((x * 7 + y * 13) % (1 << depth)) as u16);
                }
            }
            a
        };
        for chroma in [Chroma::Yuv420, Chroma::Yuv444, Chroma::Mono] {
            let master = ramp(8, 6, chroma);
            // Same size and depth (moved), another size, another depth,
            // an auxiliary coded 4:2:0, a master that already has alpha.
            let cases = [
                (master.clone(), ramp_alpha(8, 6, Chroma::Mono, 8)),
                (master.clone(), ramp_alpha(8, 6, Chroma::Yuv420, 8)),
                (master.clone(), ramp_alpha(4, 2, Chroma::Mono, 8)),
                (master.clone(), ramp_alpha(8, 6, Chroma::Mono, 10)),
                (
                    attach_alpha(&master, &ramp_alpha(8, 6, Chroma::Mono, 8)).unwrap(),
                    ramp_alpha(8, 6, Chroma::Yuv444, 8),
                ),
            ];
            for (m, a) in cases {
                let borrowed = attach_alpha(&m, &a).unwrap();
                let owned = attach_alpha_owned(m, a).unwrap();
                assert_eq!(owned, borrowed, "{chroma:?}");
            }
        }
    }

    #[test]
    fn alpha_attachment_resizes_and_rescales() {
        let master = HeifFrame::filled(4, 4, fmt(Chroma::Yuv420, 8, false), 1).unwrap();
        let alpha = HeifFrame::filled(2, 2, fmt(Chroma::Yuv420, 10, false), 1023).unwrap();
        let out = attach_alpha(&master, &alpha).unwrap();
        assert!(out.format.has_alpha);
        assert_eq!(out.sample(3, 3, 3), 255);
        let small = rescale_depth(
            &HeifFrame::filled(1, 1, fmt(Chroma::Mono, 8, false), 255).unwrap(),
            10,
        )
        .unwrap();
        // §6.9.1: full opacity stays full opacity across depths.
        assert_eq!(small.sample(0, 0, 0), 1023);
        let mid = rescale_depth(
            &HeifFrame::filled(1, 1, fmt(Chroma::Mono, 8, false), 128).unwrap(),
            10,
        )
        .unwrap();
        assert_eq!(mid.sample(0, 0, 0), 514);
        let back = rescale_depth(&mid, 8).unwrap();
        assert_eq!(back.sample(0, 0, 0), 128);
    }

    #[test]
    fn cfen_plan_without_inputs_is_a_typed_refusal() {
        // Fuzz-found (heif_records): `inputs[0]` on an empty slice.
        let c = crate::derived::ColourFormatEnhancement::parse(&[0], 0).unwrap();
        assert!(c.inputs.is_empty());
        assert!(plan_colour_format_enhancement_regions(&c, &[], None).is_err());
    }
}
