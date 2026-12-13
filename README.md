# oxideav-heif

Pure-Rust HEIF / HEIC / MIAF image container (ISO/IEC 23008-12, ISO/IEC
23000-22) for the [oxideav](https://github.com/OxideAV) framework.

This crate owns the **container**: the ISOBMFF box tree, the `meta`
item model, derived images, auxiliaries, thumbnails, metadata, image
sequences, MIAF conformance and a writer. It never decodes an HEVC,
AV1, AVC or VVC bitstream itself — coded items are handed to
[`oxideav-h265`](https://github.com/OxideAV/oxideav-h265),
[`oxideav-av1`](https://github.com/OxideAV/oxideav-av1),
[`oxideav-h264`](https://github.com/OxideAV/oxideav-h264) and
[`oxideav-h266`](https://github.com/OxideAV/oxideav-h266) (the
default-on `registry` feature). With
`default-features = false` the crate is a dependency-free container
parser / composer / writer over its own planar frame type (see
*Standalone use*).

This crate follows the workspace **image-crate API contract**
(`IMAGE_CRATE_API.md` in the umbrella): the same root vocabulary every
`oxideav-<format>` crate exposes — `probe`, `info`, `decode` /
`decode_rgb8` / `decode_rgba8` / `decode_all`, `encode` / `encode_rgb8`
/ `encode_rgba8` / `encode_all`, `HeifImage` (its `new` / `from_rgb8` /
`from_rgba8` are `Result`s that refuse a zero dimension or planes that
do not fit the layout with `InvalidData`), `RgbImage` / `RgbaImage`, `PixelFormat`,
`ImageInfo`, `DecodeOptions` / `EncodeOptions`, `HeifError` (= `Error`).

[Engineering notes](ENGINEERING.md) cover metadata, codec compatibility, tiled decoding, conformance and measured performance.

The default features enable `registry` for pixel codecs and `deflate` for compressed metadata. Disable both to work with container structures and already decoded planes.

## Standalone use

```toml
oxideav-heif = { version = "0.0.15", default-features = false }
```

**Pixels need `registry`.** HEIF is a container: its pixels come from
the HEVC / AV1 / AVC / VVC codec crates, and those are framework-only by
rule, so `decode*` / `decode_all` / `encode*` exist only with the
default-on `registry` feature (below). With `default-features = false`
the crate still gives you the header, the whole container model and
composition over planes you decoded yourself — no framework, no codec
dependency:

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = std::fs::read("photo.heic")?;
    if oxideav_heif::probe(&bytes) {
        // Header only: no codec runs.
        let info = oxideav_heif::info(&bytes)?;
        println!("{}x{} {:?}, {} image(s), alpha {}, icc {} exif {} xmp {}",
            info.width, info.height, info.format, info.frames,
            info.has_alpha, info.has_icc, info.has_exif, info.has_xmp);

        // The container model.
        let file = oxideav_heif::HeifFile::parse_borrowed(&bytes)?;
        let node = oxideav_heif::derived::build_primary_graph(&file)?;
        for coded in node.coded_items() {
            let au = file.item_data(coded.item.id)?;        // the HEVC access unit / AV1 temporal unit
            let cfg = coded.properties.hvcc();              // its decoder configuration
            // … hand `au` + `cfg` to any HEVC decoder, build a HeifFrame from
            // its planes, then compose:
        }
        // oxideav_heif::compose::{GridCanvas, composite_overlay, attach_alpha,
        //   apply_transforms} over HeifFrame, and HeifImage::from_frame(frame,
        //   color, metadata).to_rgba8() for the bytes.
    }
    Ok(())
}
```

With the default features the one-screen path is the contract's:

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Cargo.toml: oxideav-heif = "0.0.15"            (registry on by default)
    let bytes = std::fs::read("photo.heic")?;
    if oxideav_heif::probe(&bytes) {
        let info = oxideav_heif::info(&bytes)?;             // header only
        let img  = oxideav_heif::decode(&bytes)?;           // HeifImage, native layout (Yuv420P, Yuv420P10Le, Gbrp8, …)
        let rgba: Vec<u8> = img.to_rgba8();                 // tightly packed RGBA, 4 * width bytes per row
        let (w, h) = (img.width(), img.height());
        // or in one call: oxideav_heif::decode_rgba8(&bytes)?.data

        let opts = oxideav_heif::EncodeOptions::default().with_qp(20);
        let out: Vec<u8> = oxideav_heif::encode_rgba8(w, h, &rgba, &opts)?;   // HEVC 4:2:0 + alpha item
        std::fs::write("out.heic", out)?;
    }
    Ok(())
}
```

`decode_all` yields every image of a burst (the primary first, then by
item id; `altr` groups collapse to their first decodable member) and
every sample of the image-sequence tracks, each `Frame` with its
`delay` from the track timing. `decode_all_partial` is the same for
a viewer that shows what it can: what does not decode is listed
(`PartialDecode::skipped`) instead of failing the file. `decode_with(&DecodeOptions)` adds
limits, `strict`, `item_id`, `tone_mapped`, `threads`; `decode_from` /
`encode_to` take a `Read` / `Write`. `encode_all(&[Frame],
&EncodeOptions)` is the mirror of `decode_all`: frames without a
`delay` become image items (the first is the primary, the rest a
burst), frames with a `delay` the samples of an image-sequence track
(timescale 1000, an alpha track when the pictures carry alpha, a MIAF
cover item aliasing sample 0 when there are no item frames); both may
be mixed as `decode_all` returns them, all sharing frame 0's geometry
and codec. With the lossless HEVC mode (`with_hevc_mode("pcm")`) planar
`Yuv420P` frames round-trip exactly. The deeper HEIF surface stays
under its own names: `HeifFile`, `decode_primary` / `decode_item` →
`DecodedImage` (depth map, thumbnails, gain map, layers, typed
properties), `HeifWriter` / `SequenceWriter`, `encode_still*`.

## Framework use

`oxideav_heif::register(&mut ctx)` installs the `"heif"` demuxer
(probe on the HEIF-family `ftyp` brands, `.heic` / `.heif` / `.heics`
/ `.heifs` / `.hif` / `.hmg` / `.avif` / `.avifs` hints), the `"heif"`
sequence muxer and the `"heif"` codec (decoder + encoder; direct
factories `make_decoder` / `make_encoder`). A `.heic` opens as stream 0
= the still images (one `"heif"` packet per displayable image item →
one composed `VideoFrame` each: the primary first, then the rest of a
burst in `decode_all`'s order; item packets are untimed — `pts` = item
index, duration 1, time base 1/1 — and `metadata` lists them under
`stream:<n>:item_ids`; items whose predicted output — layout, geometry,
colour description — differs from the primary's form further `"heif"`
still streams, one per distinct output; alpha / depth / gain-map
auxiliaries and thumbnails are never frames of their own) plus one
stream per image-sequence track (`"h265"` / `"av1"` / `"h264"` /
`"h266"` packets with `hvcC` / `av1C` / `avcC` / `vvcC` extradata, one
per sample, `pts` / `dts` / `duration` from the sample table in the
track's timescale, `stream:<n>:track_id`; a track with an alpha
auxiliary track is also offered composed, as `"heif"` packets,
`stream:<n>:composed_from_track`). The still streams come first
whatever the major brand — the composed primary still is video stream
0, what the gateway's `primary()` / `max_frames(1)` rely on — and the
track streams follow them. The `"heif"` decoder takes
`HeifDecoderOptions` (see *Limits*). Every still-stream frame and every sequence frame is
byte-identical to the corresponding `decode_all` frame (pinned over
the corpus and the real-world interop set). The framework decoder and encoder are thin adapters over the
contract functions — one implementation — and `HeifImage` converts
both ways: `into_video_frame()` / `From<HeifImage> for VideoFrame`,
`HeifImage::from_video_frame(&frame, &codec_parameters)` (also
`TryFrom<(&VideoFrame, &CodecParameters)>`; `from_video_frame_parts`
takes the geometry and label directly); the
`PixelFormat` enums map one to one by name (`From` / `TryFrom`), the
8-bit YCbCr layouts carrying the framework's full-range `YuvJ*` label
when `color.range` is full.

**Stream shape (r482, oxideav-core 0.1.43).** The `"heif"` decoder
answers `output_params()` — width / height, the frame label above and
the colour signal of the picture most recently returned (before the
first one: of the first decoded picture) — and, when a picture's shape
differs from the previous one's (files or items of different geometry,
layout or colour decoded in turn, output layers of different sizes),
returns one `Frame::StreamParams` event immediately before it, with
`output_params()` and `output_params_generation()` already moved. No
event for the first shape or a constant stream; `reset()` keeps the
last returned shape as the reference. Consumers that do not care skip
the event (`Frame::is_stream_params`). In the other direction every
codec this crate drives may return the event: item, tile, layer and
sequence decodes read the pictures after it at the announced size and
layout, and only a frame's image planes (`image_planes()`) — never its
layer-identity / colour-signal side channels — become pixels. The
`"heif"` encoder refuses the event (`Unsupported`).

## Supported layouts

Decode (the `HeifImage::format` a file yields; the item's `hvcC` /
`av1C` / `avcC` / `vvcC` layout after composition):

| Source | `PixelFormat` |
|---|---|
| HEVC / AV1 / AVC 4:0:0 at 8 / 10 / 12 / 16 bit; VVC 4:0:0 | `Gray8` `Gray10Le` `Gray12Le` `Gray16Le` |
| 4:2:0 at 8 / 10 / 12 / 16 bit, + alpha at 8 / 10 | `Yuv420P` `Yuv420P10Le` `Yuv420P12Le` `Yuv420P16Le` `Yuva420P` `Yuva420P10Le` |
| 4:2:2 at 8 / 10 / 12 / 16 bit, + alpha | `Yuv422P*` `Yuva422P*` |
| 4:4:4 at 8 / 10 / 12 / 16 bit, + alpha (also every derived image whose geometry forces promotion — odd crops, rotations, overlays) | `Yuv444P*` `Yuva444P*` |
| 4:4:4 with `matrix_coefficients = 0` (identity; the planes are G, B, R) | `Gbrp8` `Gbrap8` `Gbrp10Le` … `Gbrap16Le` |
| grey + alpha, 4:2:0 12/16-bit + alpha, 9/11/13/15-bit anything | promoted to the 4:4:4 variant with neutral chroma (no sample lost) |

`to_rgb8` / `to_rgba8` convert every layout above exactly (H.273 §8.3
at the signalled matrix and range, chroma replicated to its co-sited
luma, deeper samples rounded to 8 bits, alpha scaled; opaque when
absent). Gain maps are **not** applied by default — `decode` returns
the base (SDR) rendition; `DecodeOptions::with_tone_mapped(true)`
returns the HEIF Amd 1 §6.6.2.4.1 reconstruction instead.

Encode (`encode(&HeifImage, &EncodeOptions)`; nothing is converted
silently except what the codec's coding layout implies):

| `HeifImage::format` | HEVC (`codec: Hevc`, the default) | AV1 | VVC (`codec: Vvc`) |
|---|---|---|---|
| planar YCbCr / grey (`Yuv*`, `Gray*`) | the image's own chroma sampling (4:0:0 / 4:2:0 / 4:2:2 / 4:4:4) at the coded depth (`hevc_depth`: 8-bit sources at 8, 9–10 at 10, 11–12 at 12, deeper at 10), alpha as the `auxC` item (coded 4:2:0) | the image's own chroma layout and depth (≤ 12; deeper at the coded depth) | the image's own chroma sampling at the coded depth capped at 10 (the `oxideav-h266` encoder's 8 – 10-bit line), alpha as a VVC `auxC` item |
| `Gbrp*` / `Gbrap*` (planar RGB) | lossy (`intra`): RGB → YCbCr through `opts.colr`'s matrix into `EncodeOptions::chroma`'s sampling (4:2:0 by default), then as above; lossless (`pcm`, ≤ 12 bit): coded as-is, 4:4:4 with `matrix_coefficients = 0` | ≤ 12 bit: coded as-is, `matrix_coefficients = 0` (lossless stays lossless); 16-bit: converted to 4:4:4 | RGB → 8-bit 4:2:0 YCbCr through `opts.colr`'s matrix; no lossless mode (`pcm` is refused: the identity-4:4:4 lossless ruling needs a 4:4:4 encoder, which h266 0.0.9 does not have) |
| `Rgb24` / `Rgba` (packed) | lossy (`intra`): RGB → YCbCr through `opts.colr`'s matrix at `EncodeOptions::chroma` (4:2:0 by default — the production path of `oxideav convert` — or 4:4:4), alpha as the `auxC` item; lossless (`pcm`): the G, B, R planes as a 4:4:4 identity-matrix item (`decode` yields `Gbrp8` / `Gbrap8`, `to_rgba8` exact) | lossy: `EncodeOptions::chroma` (`None` = 4:2:0, `Some(Yuv444)` keeps full chroma); lossless (no quality / 100): identity-matrix 4:4:4 as HEVC | RGB → 8-bit 4:2:0 YCbCr through `opts.colr`'s matrix, alpha as the `auxC` item |

`encode_rgb8` / `encode_rgba8` are the packed rows above without the
`HeifImage` (the alpha channel becomes the alpha item): an RGB image
into this YCbCr container is converted to the natural layout exactly
as `encode_rgb8` would, never refused. `HeifImage::new` validates the
plane geometry (`HeifError::InvalidData`), so a malformed image is
refused before anything is coded; a layout the codec cannot take is
`HeifError::Unsupported`.

## Options

Gateway contract (r476): this crate registers the `heif` codec id
only (encoder default `codec=hevc`, a `heic` file; `codec=av1` writes
an `avif`-branded file) — the `avif` codec id belongs to oxideav-avif's
own still encoder, whose packets the `"heif"` muxer writes through
exactly like a `heif` still stream's, so a gateway writes `.avif`
through that encoder on this muxer and `.heic` through the `heif`
encoder; both decode here. The framework `quality`
(0..=100) steers every codec: AV1 codes `mode=intra` at it (an
explicit `quality` < 100 without a `mode` is lossy; 100 is the
lossless coding, the same bytes as `mode=pcm`; absent = 60), and on
HEVC / VVC / AVC
— when `qp` is not given — `qp = round((100 − quality) × 51 / 100)`
(90 → 5, 50 → 26, 0 → 51), with `quality` 100 the lossless `pcm` mode
unless `mode` is given; an explicit `qp` wins; neither given keeps
today's defaults (qp 18, AV1 quality 60).

`DecodeOptions` (`Default` + `with_*`): `max_width` / `max_height`
(`Some(2²⁰)`), `max_pixels` (`Some(2³⁰)`), `max_bytes` (`Some(4 GiB)`;
`None` = unlimited) — checked against the header before any decode or
allocation (`HeifError::LimitExceeded`);
`strict` (a HEIF-family brand is required and a `miaf`-branded file
must pass `miaf::check`; off, any ISOBMFF file with a `pict` item tree
decodes); `item_id` (decode that item instead of `pitm`),
`tone_mapped`, `base_layer_fallback` (layered `lhv1` items),
`irap_layers_only` (refuse an `lhv1` item whose enhancement picture is
not an IRAP picture instead of decoding it from its access unit —
`ItemDecoder::with_irap_layers_only`, the `"heif"` decoder's
`irap_layers_only` option), `threads`
(grid tiles decode in parallel; output identical for every budget),
`reference_white_nits`, `unsignalled_colour` (the colour description
of a picture without an `nclx`: see *Metadata and colour*),
`all_tracks` (`decode_all` yields every visual track; by default a
thumbnail image sequence track — HEIF §7.5.2 — is left out and one
track of an alternate group is played, the image sequence over a
video track). `decode_bands_with` takes the same options and delivers
the picture band by band (*Decoding in bands*).

`EncodeOptions` (`Default` + `with_*`; the defaults are the production
settings, see *Production defaults*): `codec` (`Hevc` / `Av1` /
`Vvc`), `hevc_mode` (`"intra"` at `qp` 18 / `"pcm"` lossless), `qp`
(HEVC and VVC), `grid_tile`, `thumbnail_max_dim`, `colr`,
`icc_profile` / `exif` / `xmp`, `transforms`, `av1_quality` /
`av1_speed`, `hevc_rd` / `hevc_tiles` / `hevc_ctb` / `hevc_depth` /
`hevc_filters` / `hevc_options`, `vvc_options` (the h266 encoder's
tool knobs: `tiles`, `wpp`, `dep_quant`, `sdh`, `palette`, `mtt_bt`,
`mtt_tt`, `alf_clip_rdo`, `chroma_sao_merge`, …), `gain_map`,
`threads`, `chroma`, `depth_map` (a depth auxiliary, §7.5.3),
`transform_carrier` (`CodedItem`: the chain as essential properties on
every displayed item, the default; `Identity`: on an `iden` derived
item over the un-rotated picture), `tile_carrier` (`Grid`: a `grid`
derived item over hidden coded tiles, the default; `Tiled`: one Amd 2
§6.11 `tili` item — the same tiles behind a `deti` offset table, one
`tilC` with the shared decoder configuration; applies whenever
`grid_tile`'s rule tiles the picture, the automatic grid above 4 MP
included). `encode_overlay` /
`encode_overlay_into` take an `OverlaySpec` (canvas size and
`canvas_fill_value`, `OverlayLayer`s with offsets) and write an `iovl`
over hidden per-layer coded items (alpha auxiliaries where the layers
have alpha), with the same options applying to the overlay.
`HeifWriter::import_item` / `from_files` re-mux items between files
without re-encoding (derivations, auxiliaries, thumbnails, metadata
items and `altr` alternates come along); the `"heif"` muxer merges a
still stream's packets (a burst) into one collection through it.
`import_items` (r489) imports several items of one file at once —
what they share (a tile of two grids, the alpha plane of several
masters, the picture behind a set of `hvt1` tile items, which now
brings its `tbas` / `dpnd` items along) is imported once, the entity
groups among them are kept, and the items keep the source's `iinf`
order — and `HeifWriter::from_collection(bytes)` is the whole
collection of a file: every displayable item and the primary. The
collection of a written collection writes the same bytes
(`tests/remux.rs`: 141 files / 229 stills, and every one of 385 image
items imported with all the others decodes to the picture it decodes
to in its source).
`SequenceWriter::with_exif` / `with_xmp` / `push_metadata_track` carry
sequence-level and per-picture metadata (see *Metadata and colour*). The
framework encoder declares `irot` (quarter turns), `imir`
(`vertical` / `horizontal`) and `tiling` (`grid` / `tili`) next to its
other options.

## Limits

`DecodeOptions` bounds above, plus the structural caps every path
enforces before allocating: `MAX_ITEMS` 2²⁰, `MAX_PROPERTIES` 2¹⁵,
`MAX_DERIVATION_DEPTH` 16, `MAX_DERIVATION_INPUTS` 2¹⁶,
`MAX_GRAPH_ITEMS` 2¹⁶, `MAX_CANVAS_PIXELS` 2³⁰, `MAX_ITEM_BYTES` 2³⁰,
`MAX_ILOC_DEPTH` 8, `MAX_SAMPLES` 2²⁴, `MAX_ITEM_DECODES` 4096,
demuxer input ≤ 4 GiB in memory. A sample table is sized by what
backs it (r489): a `stsz` size table or `stz2` longer than its box, or
a fixed-size `stsz` declaring more samples than the file has bytes, is
refused before its count sizes anything, and run-length `stts` /
`ctts` entries expand only as far as there are samples — a 100-byte
`stbl` used to reserve up to 640 MiB of sample records on the strength
of one count. Cycles in `dimg` / `auxl` / `thmb`
graphs and construction-method-2 self-references are rejected. Every
function returns `HeifError` on hostile input, never panics
(`HeifError::Io` wraps the `std::io::Error` of `decode_from` /
`encode_to`); the fuzz
targets cover `probe` / `info` (standalone) and `decode` / `decode_all`
(registry).

### Hostile and damaged files (r497)

`tests/robustness.rs` (no tool, runs on CI) damages every committed
fixture and four files written on the spot (HEVC and AV1: a grid with
alpha and a thumbnail, a low-overhead file with alpha) and puts each
damaged file through every reading surface — `probe`, `info`, the MIAF
checks, the movie parser, `decode_with` and `decode_all_with` under a
2²² pixel budget, the same at three workers, the registry probe /
demuxer / decoder of every stream:

| Damage | Files made |
|---|---|
| cut at **every box boundary** of the tree (box start, header end, box end, one byte to either side of each, inside every header) — `ftyp`, `meta` and everything under it, `moov` down to the sample tables | 10 552 from 60 files; 3 still decode (the cut fell after the primary's data) |
| every box's size field over-written: 0, 1, 7, 8, size ∓ 1, size + 4096, 2³¹ − 1, 2³² − 1 | 10 575 |
| reference loops: a grid that is its own tile (one tile, every tile), an auxiliary / thumbnail of itself, an auxiliary pointing back at its master | each named as a cycle error |
| every `ispe` declaring 65 535², 2³¹ × 2³¹, (2³² − 1)² over a few hundred bytes of data; grid descriptors of 256 × 256 tiles and a 65 535-wide canvas | the hostile sizes are refused (no picture over the pixel budget comes out), the descriptors are a clean error or a picture within it |
| the first 24 bytes of `iinf`, `iloc`, `ipma`, `pitm`, `iref`, `ipco` (versions, flags, entry counts, field widths) set to 0x00 / 0x7F / 0xFF | ≈ 1 500 |

The assertions are the same for every one of them: the call returns
(an image or a typed error, never a panic), in bounded time, what
comes out is within the pixel budget it was given and passes
`HeifImage::validate`, and a thread budget changes neither the verdict
nor the bytes.

---

The rest of this README is the HEIF-specific material: what the
container layer implements, how it scores against the staged corpus
and real-world producers, and the production defaults.

## License

MIT — see [LICENSE](./LICENSE).
