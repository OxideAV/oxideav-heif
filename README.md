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

## Standalone use

```toml
oxideav-heif = { version = "0.0", default-features = false }
```

**Pixels need `registry`.** HEIF is a container: its pixels come from
the HEVC / AV1 / AVC / VVC codec crates, and those are framework-only by
rule, so `decode*` / `decode_all` / `encode*` exist only with the
default-on `registry` feature (below). With `default-features = false`
the crate still gives you the header, the whole container model and
composition over planes you decoded yourself — no framework, no codec
dependency:

```rust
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
# Ok::<(), Box<dyn std::error::Error>>(())
```

With the default features the one-screen path is the contract's:

```rust
// Cargo.toml: oxideav-heif = "0.0"            (registry on by default)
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
# Ok::<(), Box<dyn std::error::Error>>(())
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

## Framework surface (r475)

The path `oxideav-image` / `oxideav-io` / `oxideav-cli-convert` take —
the registry `"heif"` encoder, the `"heif"` demuxer and decoder, the
`"heif"` sequence muxer — is measured cell by cell against the
contract functions; both tests print their tables and write them to
the scratch directory (`framework_matrix.txt`, `decode_matrix.txt`).

**Encoder matrix** (`tests/framework_matrix.rs`): every declared option
(`codec` hevc / av1 / avc / vvc × `mode` × `qp` / `quality` × `grid` ×
`thumbnail` × `range` × `rd` / `tiles` / `ctb` × `threads` × `depth` ×
`filters` × `chroma`) × every input `VideoFrame` layout the gateway can
hand it (47 layouts: planar 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 at 8 / 10 /
12 / 16 bits with and without alpha, `Gbrp*` / `Gbrap*` 8–16 bits,
packed RGB / RGBA / BGR / BGRA, `Rgb48Le` / `Rgba64Le`, `Ya8` /
`Ya16Le`) × the sizes that matter (1×1, 7×5, 65×33, 48×32, 160×96
explicit grids, 2056×2048 automatic grid): **724 cells, 723 coded, 1
typed refusal** (`depth=12` on VVC), 0 failures (r476: 150 AVC cells
joined — every High-family layout, lossless, `cabac`, the depth /
chroma / range knobs, `pcm` grids — and 21 VVC cells: `pcm` on every
layout family and size, `depth` / `chroma` / `range`). Per cell:
the file opens in the framework demuxer with the documented label,
geometry, `1/1` untimed stream and `stream:<n>:item_ids`; the `"heif"`
decoder and the contract `decode` return byte-identical planes and the
same colour signal; the bytes equal the contract-path encode of the
same picture under the same options (every cell whose layout the
contract has: 455 of 551; the other 96 — BGR(A) swizzles, 16-bit
packed, grey + alpha — equal the contract encode of the swizzled /
planar equivalent where one exists); lossless cells are exact (per
sample, through the 4:4:4 promotion of odd sizes); lossy cells land
≥ 30 dB RGBA8 (≥ 20 dB at `qp 40` / `quality 0`, ≥ 24 dB on VVC);
`heif-info` opens all 723 files with their geometry and Apple ImageIO
(`sips`) all 692 HEVC / AV1 / AVC files (it has no VVC decoder) —
the 10 / 12-bit 4:2:2 / 4:4:4 and lossless AVC items included; every
`avc1` item of the 230 AVC files decodes byte-identically in this
crate's AVC decoder and in the black-box reference decoder;
the thread budget (`threads`, `set_execution_context`) and the option
aliases (`pcm` = `quality=100` on AV1, `depth=8` on an 8-bit source,
`rd 0` on the quadtree layouts) never change a byte; 19 invalid
parameters (unknown codec / mode / option, `depth=9`, `ctb=48`,
`grid=abc`, `Nv12` / `Pal8` / `Yuyv422` / `Cmyk` / `MonoBlack` /
`Argb` / `Yuv411P` frames, missing geometry, short planes, audio) are
typed refusals.

**Decode matrix** (`tests/framework_decode_matrix.rs`): the demuxer +
registry decoders against `decode_all` / `info` over every HEIF-family
file the checkout sees — 57 vendored fixtures, the 14 staged corpus
bundles, the 2 device samples, the 66 MPEG / Nokia conformance files
and the 13 encrypted ones: **152 files — 137 decode whole on both
paths, the 13 encrypted ones decode on both paths under their test
keys, 2 decode in part, none is refused** (r488, on oxideav-h265
0.0.18; r486: 136 / 13 / 2 / 1 refused),
0 disagreements on any leg — every contract image item is a packet of a still
stream with byte-identical pixels, label, colour signal and metadata
(r476: the frame's ICC / Exif / XMP blobs refined over the stream's
equal the contract image's `metadata`; a still stream's own blobs are
its first item's, a track stream's the sample entry's ICC profile),
`pts` = index / duration 1 / `1/1`; every track frame comes from its
composed or raw track stream with the same pixels, metadata and
`duration × time_base` = the contract delay; `info()` describes the first still stream; the
framework decoders run under an 8-worker execution context against
the serial contract path (r476: the AV1 items decode tile- /
band-parallel under it, byte-identical). The 15
files `decode_all` refuses at the default options, one by one (r488),
and the one that left the list:

| Files | `decode_all` | Further leg | Gate |
|---|---|---|---|
| the 13 `cenc/image_*` (`cenc` / `cens` / `cbc1` / `cbcs`) | typed `encrypted_item` refusal — no cipher | with the `drm_cfg` test keys behind a black-box AES-128 (`DecodeOptions::with_decryptor`, the framework decoder as `HeifCodec::with_decode_options`; `CencReading::compat()`): 1 frame each on both paths, byte-identical | the crate ships no cipher: FIPS-197 is not among the staged documents |
| C046 (`brst` over a track) | the track's first sample is a P picture whose reference (POC 0) is in no sample — the black-box decoder outputs no frame of it either | `decode_all_partial`: the still (1 frame), the track listed as skipped; the framework still stream delivers the same frame | the file |
| `iff_hevc_tile_multiple_items_tbas` | the 3840×2160 base item — four IDR slices gathered through construction method 2 — decodes since oxideav-h265 0.0.18 (its `hvcC` VPS ends right after `vps_timing_info_present_flag`, without `vps_extension_flag` or RBSP trailing bits, which that release reads); the four `hvt1` tile items carry no `rloc`, the property B.2.5 makes mandatory ("shall be associated with … one RelativeLocationProperty") and the only place the texts put a tile item's position | `decode_all_partial`: the base item (1 frame), the 4 tile items skipped with a typed error; the same on the framework path | the file. Nothing in the staged HEIF / ISOBMFF texts places a tile item without `rloc`; its slice segments do say where they sit in the picture, which this crate could read only through an HEVC-crate API that does not exist (a sibling ask: the luma rectangle a set of slice segment NAL units covers under given parameter sets) |
| multilayer002 (**decodes whole since r488**) | 3 `lhv1` items hold non-IRAP layer-1 pictures, which H.265 F.8.1.6 withholds from output (the layer is not initialised) while HEIF B.2.2.1.1 makes every HEVC image item independently coded and B.2.2.1.3 one access unit | the enhancement pictures decode from their own access unit (oxideav-h265 0.0.18's `output_uninitialized_layers`) and equal the elementary stream's layer-1 pictures byte for byte; both grids decode: 10 frames on both paths | none; `irap_layers_only` (below) restores the refusal of B.2.2.1.3 NOTE 1's reading |

**Item sweep** (`tests/item_sweep.rs`, r488): every image item of the
same files decoded on its own with `decode_item` — each grid tile,
thumbnail, auxiliary and hidden item as the image item it is, not only
what a viewer shows. **402 image items in 152 files: 398 decode, 4 are
typed refusals** (r489; r488: 384 / 18). The 13 protected items are
decoded under their `drm_cfg` test keys behind the black-box AES-128
(without it they are the typed `encrypted_item` refusal, and the sweep
counts them so). The thumbnail of MIAF007 — a 128×72 item associated
with its 1280×720 master's *non-essential* `clap` (640×360), `irot`
and `imir` — decodes to 72×128: §6.3 forms the chain from every
essential transformative property and any set of the non-essential
ones, so a non-essential aperture that cannot be applied to its input
is left out and the rest of the chain applies (an essential one stays
an error). What is left is the 4 `hvt1` items of
`iff_hevc_tile_multiple_items_tbas`, each blocked twice over: no
`rloc` (above), and an `ispe` of 1920×1088 — the coded tile — where
the 3840×2160 picture they belong to is cropped from 3840×2176 by its
conformance window, so the bottom pair does not lie inside the
reconstructed image of the base item even once placed (sibling ask:
the luma rectangle a set of slice segments covers, and the picture
before conformance cropping). The test fails on a refusal outside the
known gates.

`decode_all_partial(bytes, &opts)` (r486) is `decode_all_with` for a
viewer that shows what it can: an entry that does not decode — a
displayable item none of whose `altr` alternatives decodes, a track
one of whose samples the codec refuses — is listed in
`PartialDecode::skipped` with its error instead of failing the file;
the frames returned are exactly `decode_all`'s for them. An `ipma`
whose rows are out of `item_ID` order (ISO/IEC 14496-12 §8.11.14.1) is
read — a repeated item stays an error — and reported by `miaf::check`
(`"ISOBMFF 8.11.14.1"`, `Meta::ipma_unordered`).

A
debug build skips the files whose header announces more than 4 M
samples of decode work (the 12 MP device samples, the 720p
conformance sequences) unless `OXIDEAV_HEIF_MATRIX_FULL=1`; a release
build takes everything (68 s).

What the two matrices changed (r475): planar sources keep their chroma
sampling on HEVC (a 4:0:0 / 4:2:2 / 4:4:4 source used to be coded
4:2:0 — the lossless mode was lossy on those layouts and `chroma=444`
was ignored); `depth` applies to AV1 items of ≤ 12-bit sources; `pcm`
on AVC is refused; the encoder's packets carry `dts` / duration 1;
displayable items whose output differs from the primary's form further
still streams instead of being dropped; the still streams follow
`decode_all`'s `altr` selection (a `tmap` before its base, the other
view of a `ster` pair on the pair's packet, a `pitm` thumbnail first);
a primary that cannot be decoded falls back to its `altr` alternatives
on both paths; the decoder declares `HeifDecoderOptions`.

### Still-image decode budgets (12 MP, this crate, r476)

`examples/heifbench` (release, `--no-encode --runs 5 --threads N`,
Apple M4 Max) over the 12 MP iPhone device sample re-encoded by this
crate (`--write`): a single-item AVIF (one `av01` item, the AV1
encoder's size-derived 4×2 tiles) and the 48-tile grid AVIF / HEIC.
oxideav-av1 0.1.21 decodes under an `ExecutionContext` — tile-,
band-, wave- and stripe-parallel, byte-identical at any budget — and
this crate hands it the item decoder's thread budget (`DecodeOptions::
threads`, `ItemDecoder::with_threads`, the `"heif"` decoder's
`set_execution_context`, the `threads` option); the output digest is
the same at every worker count.

| file | 1 worker | 2 | 4 | 8 |
|---|---|---|---|---|
| 12 MP AVIF, one `av01` item (720 KiB) | 0.456 s (= before r476 at any budget) | 0.246 s | 0.147 s | 0.102 s |
| 12 MP AVIF, 48-tile grid (740 KiB) | 0.446 s | 0.234 s | 0.135 s | 0.075 s (tiles in parallel, as before) |
| 12 MP HEIC, one `hvc1` item (2180 KiB) | 0.438 s | — | — | 0.415 s with the budget (measured, not granted: ≈5 % for eight threads) |
| 12 MP HEIC, 48-tile grid (the device file) | 0.445 s | — | — | 0.092 s (tiles in parallel, as before) |

The HEVC decoder keeps its budget for independent items (grid tiles):
a single-item still gains ≈5 % under it (r463 measured a loss), so it
is not granted. The AV1 grid file is faster than the single item at
8 workers because its tiles are independent decodes; the single item
is now within 35 % of it.

### CLI budgets (12 MP, `oxideav convert`, r475)

The umbrella CLI as a black box (`cargo build -p oxideav-cli --release`,
this machine: Apple M4 Max, macOS 26.6), `/usr/bin/time -l` wall and
peak RSS of the whole process, the 4032×3024 iPhone 13 Pro Max device
sample decoded to PNG / JPEG by Apple ImageIO as the source; no
options (the CLI's defaults: thread budget auto, the `.heic` / `.avif`
extension picking the codec). `--no-hwaccel` gives the same bytes and
the same budgets on every HEIF direction (this crate and the pure-Rust
codecs are the path either way); `heic→jpg` under `--no-hwaccel` is
refused by the pure-Rust MJPEG encoder (`expected 3 planes`: an
`oxideav-mjpeg` / gateway finding, not this crate's).

| direction | wall | peak RSS | output |
|---|---|---|---|
| PNG → HEIC (`png→heic`, 48-tile automatic grid) | 0.77 s | 253 MiB | 2 238 585 B |
| HEIC → PNG | 0.17 s | 192 MiB | 14 994 518 B |
| HEIC → AVIF | 0.87 s | 214 MiB | 730 000 B |
| AVIF → HEIC | 0.46 s (r475; the AV1 decode under the r476 budget is 0.35 s faster when the CLI grants it) | 199 MiB | 1 466 171 B |
| JPEG (4:2:0) → HEIC | 0.50 s | 175 MiB | 2 234 977 B |
| HEIC → JPEG | 0.19 s | 151 MiB | 2 708 883 B |
| device HEIC (Apple 48-tile grid, `irot`) → PNG | 0.19 s | 191 MiB | 14 618 082 B |

Small files (96×72 / 128×128 / a 96×80 `.heics`): `png→heic`,
`heic→png`, `heic→avif`, `avif→heic`, `jpg→heic` (4:2:0 JPEG),
`heic→jpg`, alpha HEIC → PNG / AVIF and `.heics` → GIF all open in
`heif-info` / ImageMagick / ffprobe with the right geometry; a
truncated HEIC or PNG input fails with a typed error and **no output
file is created** (checked both directions). Two directions fail
outside this crate (reported, not worked around): a 4:4:4 JPEG
through the hardware JPEG decoder arrives labelled 4:4:4 with 4:2:0
planes (`--no-hwaccel` converts it; a `videotoolbox` / cli finding),
and `.heics → .mp4` is refused by the MP4 muxer (`no sample entry for
codec heif`: the CLI hands it stream 0, the cover still, rather than
the first timed stream — a cli-convert fix in progress; the still
stays stream 0 here by the workspace convention).

### Limits (what each codec refuses or converts)

| Codec | Coded layouts | Converted silently | Refused (typed `Unsupported`) |
|---|---|---|---|
| HEVC (`hevc`, default) | the source's sampling — 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 — at 8 / 10 / 12 bits; packed RGB(A) / BGR(A) at `chroma` (4:2:0 default, 4:4:4) ; packed grey + alpha as 4:0:0; lossless RGB (`pcm`, full range, ≤ 12 bits) as identity-matrix 4:4:4 (`Gbrp*`) | 16-bit sources to 10 bits (`depth=12` for 12); 14-bit planar RGB to 10; planar RGB under a lossy mode through the matrix into `chroma`'s sampling; `pcm` at limited range converts RGB to YCbCr | `depth` other than 8 / 10 / 12; `ctb` other than 16 / 32 / 64 |
| AV1 (`av1`) | the source's sampling at 8 / 10 / 12 bits; packed RGB(A) at `chroma`; packed grey + alpha as 4:0:0; planar RGB ≤ 12 bits as identity 4:4:4 (lossy too); lossless RGB (`pcm` / `quality=100`) exact | 16-bit sources to 10 (`depth=12` for 12); 14 / 16-bit planar RGB to 4:4:4 YCbCr at the coded depth | as HEVC |
| AVC (`avc`) | as HEVC: the source's sampling at 8 / 10 / 12 bits (Baseline / Main for 8-bit 4:2:0, the §A.2 minimum High-family profile otherwise), packed RGB(A) at `chroma`, lossless RGB (`pcm`) as identity 4:4:4; `cabac` | 16-bit sources to 10; 4:0:0 sources (planar grey, packed grey + alpha) to 4:2:0 with neutral chroma — the registry encoder's grey line, so a grey source comes back as a 4:2:0 item (its luma exact under `pcm`) | `depth` other than 8 / 10 / 12 |
| VVC (`vvc`) | as HEVC at 8 / 10 bits: the source's sampling (4:0:0 / 4:2:0 / 4:2:2 / 4:4:4), packed RGB(A) at `chroma`, packed grey + alpha as 4:0:0, lossless RGB (`pcm`) as identity 4:4:4; any picture size (the encoder pads to 8 and writes the SPS conformance window; an odd edge goes through `clap`) | 12 / 16-bit sources to 10 | `depth=12` (the `oxideav-h266` encoder codes 8 – 10 bits) |

Every codec: alpha rides a separate auxiliary item at the coded depth
(HEVC: the 4:2:0 shape every producer writes; AV1: 4:0:0); odd sizes
compose as 4:4:4 (the `clap` crop of a subsampled item); 4:2:0 12-bit
+ alpha and grey + alpha come back promoted to the 4:4:4 alpha layout
(no framework label for them); `grid` tiles are ≥ 64 px and
block-aligned (the automatic grid tiles pictures above 4 MP at 512 px);
an `altr`-less file without a patchable `pitm` carries the primary
alone. `HeifDecoderOptions` (`max_width` / `max_height` / `max_pixels`
/ `max_bytes` / `strict` / `tone_mapped` / `item_id` /
`base_layer_fallback` / `reference_white` / `irap_layers_only`) bound a decode before any
allocation; `0` keeps the contract default.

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

## Metadata and colour

Framework carriage (r476, oxideav-core 0.1.40): the `"heif"` demuxer
announces a still stream's ICC profile / Exif / XMP (the first item's)
and a track stream's ICC profile as `CodecParameters::blobs`
(`BlobKind::ICC` / `EXIF` / `XMP`, the payload conventions being this
crate's own forms — a complete profile, the Exif block from the TIFF
header, the XMP packet); the `"heif"` decoder puts each frame's item
metadata on the `VideoFrame` as its blobs; the encoder embeds a
frame's blobs (refined over the stream's) as the file's items; the
sequence muxer writes the stream's ICC profile as the sample entry's
`colr` and its Exif / XMP as items on the cover image.
`HeifImage::into_video_frame` / `from_video_frame`
(`blobs_of_metadata` / `metadata_of_blobs`) carry `Metadata` both ways.

Core 0.1.41 (r479): the `"heif"` encoder declares
`CodecCapabilities::embedded_blob_kinds = [ICC, EXIF, XMP]` — the
three kinds the HEIF path embeds (a `colr` of type `prof`, an `Exif`
item, an XMP `mime` item) — so a gateway can say which blobs survive
a save before encoding; any other kind on the input is dropped. The
sequence muxer implements `Muxer::set_metadata` /
`carries_metadata_key` for the one string carriage the base format
defines at the presentation level, the copyright declaration (`cprt`
in the movie-level `udta`, ISO/IEC 14496-12 §8.10.2, one per
language): the keys `copyright` (language `und`) and
`copyright:<lang>` (an ISO 639-2/T three-letter code) are stored, in
order; every other key is dropped, because neither ISO/IEC 14496-12
nor 23008-12 defines a carriage for free-form string pairs (the
timed-metadata `keys` table of 14496-12 §12.8 describes samples, not
presentation text) — the muxer does not invent one. The demuxer
reports the same keys from `Movie::copyrights`, so
`mux.set_metadata(demux.metadata())` carries them through a re-mux,
and a track's own declarations (`trak/udta/cprt`, `Track::copyrights`,
written by `SequenceWriter::with_track_copyright`) as
`track:<id>:copyright[:<lang>]`;
`SequenceWriter::with_copyright` / `sequence::Copyright` /
`parse_cprt` are the standalone forms. A `"heif"` / `"avif"` still
stream is written through as the encoder's file and has no movie
box: `set_metadata` returns `Unsupported` and stores nothing.

**Sequence-level metadata** (r478; HEIF §8.3, Annex A.2.2 / A.3,
ISO/IEC 14496-12 §8.11.1 / §12.3): metadata true for a whole image
sequence lives in the master track's `MetaBox` — an `Exif` item
(`ExifDataBlock`) and / or an XMP `mime` item (`application/rdf+xml`),
bodies in that box's own `idat` — and per-picture metadata in timed
metadata tracks (`meta` handler, `nmhd`, a `cdsc` track reference to
the picture track): sample entry `Exif` with every sample an
`ExifDataBlock`, or `metx` naming the XMP namespace
(`writer::XMP_NAMESPACE`, the `x:xmpmeta` wrapper's — Annex A.3 asks
for "the XMP namespace" without spelling it) with every sample an XMP
packet. A metadata sample describes the picture samples its interval
covers (one sample over the whole duration describes them all).
`SequenceWriter::exif` / `xmp` / `metadata_tracks`
(`SequenceMetadataTrack`) write both; the reader parses the track
`meta` (`Track::meta`, `Track::sequence_metadata`, items resolved by
`HeifFile::item_data_in`) and the metadata tracks (`Track::is_metadata`
/ `metadata_kind`, `Movie::metadata_tracks_of`; `metx` / `mett` entry
fields on `SampleEntry`). The contract `decode_all` puts the sequence
metadata on every track frame refined by the time-parallel samples;
the `"heif"` demuxer puts it on the track's stream `blobs`, surfaces
each metadata track as a `MediaType::Data` stream (codec id `exif` —
packets are the Exif payload from the TIFF header on — or `xmp`) and,
for a master with metadata tracks, composes a `"heif"` stream (as it
does for an alpha track) whose synthesized stills carry the
time-parallel samples as items, so the decoded frames carry them as
per-frame blobs; the `"heif"` muxer writes the stream's Exif / XMP
blobs to the track `meta` and `exif` / `xmp` `Data` streams to
metadata tracks. The sequence file is laid out `ftyp`, `meta`, `moov`,
`mdat`: with the file-level `meta` after the `moov`, ffmpeg refuses any
file whose cover still carries `cdsc` metadata items *and* whose track
carries a `MetaBox` ("missing stream referenced by thmb item"); read
first, the file-level `meta` is complete before the track's, and every
reader on this machine opens both orders. Measured on the writer's
shapes (3-picture `hevc` / `avis` sequences with a cover still that
carries Exif + XMP items, 64×48; sips-316 / heif-info 1.23.4 / ImageMagick
7.1.2-29 / ffmpeg 9.0.1):

| Sequence shape | sips | heif-info | heif-convert | magick | ffprobe |
|---|---|---|---|---|---|
| cover with `cdsc` Exif + XMP (baseline) | opens (hevc); crashes on every `avis` (baseline included, pre-existing) | opens | opens | opens | 2 streams (cover + track) |
| + track-level `meta` (Exif + XMP) | opens | opens | opens | opens | 2 streams |
| + `Exif` metadata track | opens | opens | opens | opens | 3 streams, the track as `data` |
| + `metx` XMP metadata track | opens | opens | opens | opens | 3 streams, the track as `data` |
| + track `meta` + both tracks | opens | opens | opens | opens | 4 streams, both as `data` |

No reader on this machine reads the track-level `meta` or the metadata
tracks back (they open the file and ignore them), so the rows measure
acceptance; the round trip is proved through this crate's reader on
both paths (`tests/sequence.rs`, `tests/mux.rs`).


`HeifImage::color` is a `ColorInfo { range, primaries, transfer,
matrix }` (H.273 code points) filled from the item's `colr` `nclx`.
An item **without one** (an ICC-only `colr` included) is described by
`DecodeOptions::unsignalled_colour`, because two documents answer and
they differ. **The default is the bitstream's own description in every
file** (since r498; r497 introduced the option with `Standard` as its
default):

| `UnsignalledColour` | A MIAF file (`miaf` brand) | Any other file |
|---|---|---|
| `Bitstream` (**the default**) | what the bitstream says of itself (ISO/IEC 14496-12 §12.1.5.1: the box takes precedence over the bitstream, which therefore stands without one); code points it leaves unspecified from the MIAF §7.3.6.4 default; an HEVC / AVC bitstream that names no range is **limited range** (the flag is inferred as 0, H.265 E.3.1 / H.264 E.2.1) | the same |
| `Standard` (opt-in) | the MIAF §7.3.6.4 default — BT.709 primaries (1), sRGB transfer (13), BT.601 matrix (6), **full range**; the bitstream is ignored (its NOTE 1) | the bitstream's description, as under `Bitstream` |
| `MiafDefault` (opt-in) | the MIAF default | the MIAF default (what this crate did for every file before r497) |

The default is one reading for every file, and the picture every
black-box reader on this machine shows — they apply the bitstream's
range in MIAF files too (the live matrix holds every staged file to
them under the default, within its rounding bound). MIAF §7.3.6.4
reads otherwise for a `miaf`-branded file; a caller that wants that
document followed asks for it: `DecodeOptions::with_unsignalled_colour`
(`decode_with`, `decode_all_with`, `decode_bands_with`),
`ItemDecoder::with_unsignalled_colour`, and on the registry path the
`"heif"` decoder's `unsignalled_colour` option (`bitstream` /
`standard` / `miaf_default`; `HeifDecoderOptions::with_unsignalled_colour`).
The description is
read from the decoder configuration without decoding a picture; for an
`av1C` that does not carry its sequence header the codec is shown the
first 256 bytes of the item (the whole item, one decode, only when
that does not tell — r497 always decoded it: a 12 MP one-item AVIF
without an `nclx` took 0.40 s and 108 MiB where it now takes 0.20 s
and 87 MiB, see below);
every surface follows the option, and those that take none — `info`,
the registry demuxer's stream parameters — answer with the default.
(The standalone build, without the codec crates, cannot read a
bitstream: its `info` reports the MIAF default for such an item.)
Thumbnails and auxiliaries follow the same rule as any other item.
Tracks have no MIAF
default (§7.3.6.4 is about image items): a sample entry without a
`colr` is described by its bitstream under every setting — also in the
stream the registry demuxer composes from a master and its alpha
track. A re-mux (`HeifWriter::import_item` / `from_files` /
`from_collection`) writes no colour property for an item that had
none, so the picture is shown the same before and after; the `miaf`
brand, which decides under `Standard`, is left out of the written file
when an item came from a file without it. On encode the image's
colour is the `colr` written, with code points left unspecified (2)
filled from `EncodeOptions::colr`; for RGB sources (packed or `Gbrp*`)
the matrix always comes from `EncodeOptions::colr`, since the image's
describes RGB rather than the YCbCr the encoder derives; next to an
ICC profile the `nclx` carries primaries / transfer 2 (HEIF §6.5.5).
Images built with `HeifImage::new` / `From<HeifFrame>` start with
`ColorInfo::unspecified()`, so `EncodeOptions::colr` governs them as it
governs a bare frame.

`HeifImage::metadata` is a `Metadata { icc, exif, xmp, gamma }`: the
ICC profile (`prof` / `rICC`), the Exif payload from the TIFF header
on (the HEIF offset word resolved; `dExf` inflated with the `deflate`
feature), the XMP packet bytes; `gamma` is always `None` for HEIF. On
encode they are embedded unless `EncodeOptions` carries its own.
`ImageInfo::{has_icc, has_exif, has_xmp}` report their presence from
the header.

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

## Production status (r497)

Measured on this machine, both directions (the sections below carry
the method and the numbers): every foreign file of the live matrix is
read — the generated cells of four producers, the staged conformance /
fixture / device corpus, 418 of the platform's own pictures — with
coded planes bit-exact and the displayed picture within 2 codes of the
black-box image decoder; every file this crate's writer makes is read
back by the three command-line readers, opened by the platform reader
and treated by the system as an ordinary photo. Hostile and damaged
files are a clean error on every surface. 12 MP and 48 MP phone
pictures decode inside stated time and memory budgets, with a
band-by-band path that holds a 48 MP viewer to 32 MiB.

What still stands between this crate and unattended production use:

* **Three reader behaviours follow observation, not the letter of a
  staged document**, each isolated in its own commit: a decoder
  configuration / `auxC` associated after a transformative property
  (HEIF §6.5.1 says to ignore it; a fifth of the platform's own
  pictures need it), codec types inferred from a `heic` / `avif` brand
  in low-overhead files (no document spells the rule out), and the
  essential projection property (defined outside the staged
  documents). Each wants a ruling.
* **The colour of a picture without an `nclx` in a MIAF file**: MIAF
  §7.3.6.4 gives it a full-range default and has the bitstream
  ignored; this crate shows the bitstream's description by default
  (r498, as every black-box reader here does) and keeps the MIAF
  reading as the opt-in `UnsignalledColour::Standard` / `MiafDefault`.
  A re-mux that gathers an unsignalled item of a MIAF file and one of
  another file cannot keep both under `Standard` (one brand decides
  for the whole file); under the default both are kept.
* **Never compared with an outside rendering** (no reader on this
  machine shows them): the tone-mapped rendition of a gain map, depth
  and other non-alpha auxiliaries, `tili` tiled items, VVC / AVC /
  layered-HEVC items, protected items, and a phone's live-photo
  sequence (none is staged).
* **Under a thread budget the band-by-band decode is 7 – 35 % slower**
  than the whole-picture decode (one band of tiles in flight); a
  window of two bands would trade some of the memory back.
* **Serial decode time is the codec crates'**: a 12 MP HEIC takes
  0.3 – 0.45 s on one worker.
* A re-mux leaves an item that has an ICC profile and no `nclx` as it
  is; if the re-mux gains or loses the `miaf` brand its range may be
  read differently (the items without any `colr` are covered).

## Capability matrix

| Area | Status |
|------|--------|
| ISOBMFF boxes | size 0 / 1 / `largesize` / `uuid`, FullBox, bounded recursive walk |
| Brands | `mif1` `mif2` `mif3` `msf1` `heic` `heix` `hevc` `hevx` `heim` `heis` `hevm` `hevs` `miaf` `MiHB` `MiHA` `MiHE` `MiAB` `avif` `avis` `avio` `MA1B` `MA1A` `jpeg` `avci` `avcs` `vvic` `vvis` `vvi3` `tmap` `1pic` `pred`, `styp` |
| Low-overhead files | Amd 2:2026 Annex O `mini` box (O.3.2 in full: bit-packed header, chunk sizes, HDR block with gain map) expanded to the normative O.4 equivalent `meta` + `mdat` on parse (`HeifFile::minimized`; a `vvi3` file's `CompactVvcDecoderConfigurationRecord` becomes the equivalent `vvcC` and its header-less `IDR_N_LP` payload the `VVCItemData`, L.4.3.3.4); `encode_still_minimized` writes `mif3` files (HEVC / AV1 / VVC, alpha, ICC, Exif, XMP, gain map, Exif orientation) that the black-box image decoder renders identically to the regular file (r493 live matrix: 8 files, HEVC and AV1, with and without alpha); a foreign `mif3` file that leaves its item and configuration types to be inferred from a `heic` / `avif` `minor_version` (`explicit_codec_types_flag` = 0 — what the black-box encoder writes) is **refused**: Amd 2 defines that inference for `vvi3` only; `image/hif2`, `.hmg`; `dExf` / deflated XMP inflate (`deflate` feature); a box declaring alpha coded natively in the main item expands with O.4.6 entry 30 as the draft `alpx` property (r487 — see *Alpha information* below) |
| `meta` tree | `hdlr`, `pitm` v0/v1, `iinf` v0/v1 + `infe` v2/v3 (`mime` / `uri ` tails, hidden flag), `iloc` v0–v2 (all widths, construction methods 0 / 1 / 2, multi-extent, zero-length "to end"), `iref` v0/v1, `iprp` / `ipco` / `ipma` v0/v1 (7 / 15-bit indices, essential flag, index-0 placeholders), `idat`, `grpl`, `dinf` / `dref`, `ipro` |
| Properties | `ispe` `pixi` `colr` (nclx + `rICC` / `prof`) `pasp` `clap` `irot` `imir` `iscl` `auxC` `hvcC` `av1C` `lhvC` `oinf` `tols` `avcC` `vvcC` (14496-15 §11.2.4 FullBox, `VvcPtlRecord`, `ptl_present_flag = 0` records read the SPS head in their arrays) `clli` `mdcv` `cclv` `amve` (14496-12 8th ed. §12.1.6–9 plain-Box syntax, FullBox-prefixed writers tolerated) `rloc` `lsel` `a1op` `a1lx` `rref` `crtt` `mdft` `udes` `altt` `reve` `ndwt` `cexg` `dadj` `stag` (Amd 1:2025 §6.5.41–45) `tilC` + `tipa` and the per-channel `pixi` (`px_flags & 1`, Amd 2:2026), `alpx` (alpha information — **draft**, r487); §6.5.1 descriptive-before-transformative order, unrecognised-essential refusal, exact rational `clap` |
| Coded items | `hvc1` / `hev1` → oxideav-h265 (`hvcC` extradata, length-prefixed AU, layer 0 only — B.2.2.1.2; `pred` items through the bitstream their references form, §6.4.9); `hvt1` HEVC tile items (B.2.5, r486) as the region of their `tbas` image item's reconstructed image that `rloc` + `ispe` name (§6.5.7) — on their own, in a `grid`, in a burst, the picture decoded once per session; `av01` → oxideav-av1 (`av1C` extradata, temporal unit); `avc1` → oxideav-h264 (`avcC` extradata, length-prefixed AU; byte-exact against a black-box AVC decoder on Baseline / Main / High / 4:2:2 / 4:4:4 / 10-bit); `lhv1` → oxideav-h265's multi-layer decoder (`hvcC` ++ `lhvC` extradata, or the `lhvC` parameter sets in band without an `hvcC`; `layer=<lsel>` / `ols=<tols>`; an `exbl` item's picture as the external base layer — SHVC SNR / hybrid AVC base / MV-HEVC conformance files exact, below): the stereo shape (two `lhv1` items with `lsel` 0 / 1 in a `ster` group) yields each view, an item without `lsel` every output layer its `oinf` names (`DecodedImage::layers`; taken from a layer-set decode when the codec's output layer set yields others — r488), both views byte-exact against a black-box decoder's per-view output; an enhancement picture that is not an IRAP picture decodes from its own access unit (r488; `irap_layers_only` refuses it); an alpha layer rides as an `lhv1` auxiliary item with `lsel` over its master's access unit; `vvc1` → oxideav-h266's Annex B stream decoder through this crate's `vvcdec` wrapper (the h266 registry factory is a parser-only placeholder on 0.0.9): `vvcC` arrays + `VVCItemData` re-assembled per L.2.2.2 (AUD / OPI first, the L.2.2.1.2 `tols` OPI rule), conformance window applied, byte-exact against ffmpeg's VVC decoder on every item; `cexg` items decode extent by extent (an `ExtentDecoderConfigurationRecord` — defined by no coding-format binding — is kept opaque; the item's own configuration property decodes the tiles); 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 at 8–16 bit; via direct factories or a caller `CodecRegistry`; grid / `tili` / `cexg` tiles decode in parallel under `ItemDecoder::with_execution_context` (byte-identical for every budget) |
| Derived images | `grid` (row-major, trim, tile alpha), `iovl` (sRGB fill via the H.273 matrix of the output `colr`, offsets, clipping, §6.9.1 straight / pre-multiplied alpha, translucent canvas → output alpha), `iden`, `tmap` (23008-12:2025/Amd 1:2025 §6.6.2.4: base by default, normative tone-mapped reconstruction on request or as an input of another derived item; see Gain maps), `cfen` (Amd 1 §6.6.2.5: the inputs' luma planes become Y / Cb / Cr or R / G / B and alpha; packed inputs (`is_packed_flag`) cut into `rows × cols` regions with guard bands per the Amd 2 §6.6.2.5.3 derivation — see Packed `cfen` below; depth (6) and K (7, the Amd 2 CMYK column — no text says which `colr` selects it) refused typed), `tili` tiled items (Amd 2 §6.11: `deti` offset tables, empty tiles, `ispe` crop; external tiles — one HEIF file per tile, addressed by the `deti` URL template — through a caller-supplied `ExternalTileResolver`, a typed refusal naming the first URL without one), `sato` pixel transforms (4th edition WD §6.6.2.6: postfix integer expressions over the inputs' co-located samples at 8 / 16 / 32 / 64-bit saturating precision, clamped to the item's `pixi` depth and the `nclx` range — the Annex J.9 bit-depth extensions decode sample-exact) |
| Transforms | `clap` → `irot` → `imir` → `iscl` in `ipma` order; `iscl` (§6.5.13) resizes by the exact ceil-ratio with an area/bilinear resampler; sub-sample chroma positions promote to 4:4:4 (MIAF §7.3.6.7) |
| Auxiliaries | alpha (`urn:mpeg:mpegB:cicp:systems:auxiliary:alpha` and `urn:mpeg:hevc:2015:auxid:1`, resized / depth-matched, `prem`), depth (both URN families, surfaced as a frame); alpha *tracks* (§7.5.3 `auxv` + `auxl` + `auxi`, plain-Box `auxi` tolerated) composed into a `"heif"` stream of frames with alpha by the demuxer, written by `SequenceWriter::alpha` |
| Sequence metadata | the track-level `MetaBox` (§8.3: `Exif` / XMP `mime` items, `Track::meta` / `sequence_metadata`, `HeifFile::item_data_in`) and timed metadata tracks (`Exif` / `metx` sample entries, `cdsc`, `Movie::metadata_tracks_of`); on every contract track frame (refined by the time-parallel sample), on the demuxer's stream blobs, as `exif` / `xmp` `Data` streams and as per-frame blobs of the composed `"heif"` stream; written by `SequenceWriter::exif` / `xmp` / `metadata_tracks` and the muxer (r478) |
| Metadata | thumbnails (`thmb`), Exif (offset word resolved), XMP, ICC, effective `nclx` (MIAF default when absent), `pixi` / `clli` / `mdcv` / … via the typed property list |
| Entity groups | `altr` (display order), `ster` / `stem` (stereo, monoscopic fallback), `pymd` (pyramids), `rgpa` (region partitions), `brst` / `eqiv` surfaced; Amd 2:2026 §11.3.5 `unrg` (union of regions) / `corg` (compound region: main + the regions it logically includes) with `Meta::region_items_of` / `region_groups_of` (the `rgan` items with a `cdsc` to an image and the groups over them), writer helpers, `check` rules (`"HEIF-A2 11.3.5.x"`) |
| MIAF | `MiafProfile` + `check`: §7 general requirements, §8 shared constraints, Annex A HEVC / AV1 codec limits, HEIF Annex L (`"HEIF L.2.3.1"` essential `vvcC`, `"HEIF L.2.4.3"` `vvs1` + `vvnC`, `"HEIF L.4.1.1"` the `vvic` essential-property set on the brand-carrying item), the HEIF Amd 1 `tmap` / `cfen` shalls (`"HEIF-A1 …"`), MIAF Amd 1:2025 §7.3.11.5 (`tmap` in an `altr` with a master image, `"MIAF-A1 …"`), Amd 2 `pixi` / `mif3` / `tili` rules (`"HEIF-A2 …"`) — typed `MiafViolation`s with clause numbers, should-level rules as `advisories`; MIAF Amd 1 Annex A practices: `Meta::display_order` (`altr` collapse), `Track::loop_behaviour` (`elst` `RepeatEdits`) |
| Image sequences | `moov` / `trak` / `stbl` (`stts` `ctts` `stsc` `stsz` `stz2` `stco` `co64` `stss` `sbgp` `csgp` `sgpd` `tref` `elst`), top-level `prft` / `ssix`, visual sample entries (`hvcC` `av1C` `avcC` `lhvC` `vvcC` `ccst` `auxi` `colr` `clap` `pasp` `clli` `mdcv` `cclv` `amve`; QuickTime zero terminators tolerated), `elst` `RepeatEdits` + `tkhd` duration, §7.2.1 matrix → rotation / mirror; framework `Demuxer` with pts / dts / sync / seek; `udta` / `cprt` copyright declarations at movie and track level (`Movie::copyrights` / `Track::copyrights`, written by `SequenceWriter::with_copyright` and the muxer's `set_metadata`, r479) |
| Writer | `HeifWriter` (coded / grid / overlay / identity / `tmap` / `cfen` / `tili` / `cexg` items, protected items — `protect_item`: `ienc` / `ipro` / `auxi` + `iaux` under `cenc` / `cens` / `cbc1` / `cbcs` through the caller's cipher (r486), thumbnails, alpha / depth (tiled like their master, r487), Exif / XMP (raw bodies, any encoding) / arbitrary `cdsc` items, item names, entity groups with flags and payloads (`pymd` pyramids, `stem` stereo with fallback), the `ipco` as a pool — one entry per distinct property box, decoder configurations included, every item indexing it (r479); 15-bit `ipma` indices past 127 entries; no empty item body (r479), MIAF `mdat` order, `deti` data references, truthful brand selection — `miaf` only when the §7 / §8 checks pass on the header about to be written, the Annex A profile brands `MiHB` / `MiHA` / `MiHE` / `MA1B` / `MA1A` / `MiAB` only when the primary's coding family satisfies them (r477); `import_item` / `import_items` / `from_files` / `from_collection` re-mux items, whole primaries and whole collections between files byte for byte (shared inputs once, `hvt1` tile items with their `tbas` picture, source item order; a collection re-mux is a fixed point — r489), `tili` items with their offset table and tile properties (r478), protected items as they are — encrypted body, `ienc`, `sinf`, auxiliary information item, no cipher involved (r487) — every corpus file re-muxes to the same image (`tests/remux.rs`)); high-level `encode_still` (grid or `tili` tiling (`TileCarrier`, r478) / thumbnail / alpha / depth / gain map / Exif / XMP / ICC / transforms on the items or on an `iden`), `encode_overlay` (`iovl` over hidden layers with alpha, thumbnail of the composite); `SequenceWriter` (`msf1` / `hevc` / `avis` / `vvis`, brand override, `pict` track + `ccst`, HDR sample-entry boxes, `stco` / `co64` per §8.7.5, `stss` when not every sample is a sync sample, looping via `elst`, alpha track, sample entries at the cropped frame size — no `clap` for a size on the chroma grid, a unit §8.3.2 scale for every codec (r487), cover-image `meta` that can alias a track sample, sequence-level Exif / XMP in the track `MetaBox` and timed `Exif` / `metx` metadata tracks (§8.3, r478), the same truthful `miaf` / profile pass on the assembled file; opens in every black-box reader on this machine) |
| Gain maps | ISO 21496-1 + HEIF Amd 1:2025 §6.6.2.4 (the published text; "fully applied" = weight ±1.0): `ToneMapImage` body (`version` 0 + C.2 `GainMapMetadata`), `dimg` = [base, gain map] (count 2 enforced), the three `colr` placements and the `tmap` brand (§10.2.6) checked; `DecodedImage::gain_map` (decoded gain-map item + metadata + alternate `colr`), `apply_gain_map(h_target)` → linear RGB in the application space (Formulas 1–3, §6.2.2 resampling, Annex B primaries conversion, single↔multi-channel rules, limited-range clip); `ItemDecoder::tone_mapped()` → the reconstruction in the `tmap` item's `colr` at its `pixi` depth (alpha carried over); writer authors `tmap` items (`HeifWriter::add_tone_map`, `EncodeOptions::gain_map`) with the hidden map, the brand and the `altr` [tmap, base] fallback; matches a black-box tone-mapper within 1 code at every headroom (2 on the half-size map, 7 after a BT.2020→709 conversion of the 16-bit PQ reconstruction), and the tool tone-maps our authored file identically to its own |
| Colour | `HeifImage::to_rgb8` / `to_rgba8` and `rgb::to_rgb` (16-bit): YCbCr → RGB(A) with the item `colr` matrix / range (H.273), identity (GBR), monochrome, alpha carried; the renderer step over the composed frame. Framework: the effective `nclx` rides as the core `ColorSignal` on streams and frames; identity-matrix 4:4:4 items are planar RGB (`Gbrp*` / `Gbrap*`) end to end |
| Encoder (`registry`) | `encode_still` / `encode_still_owned` / `encode_still_into`: HEVC (lossless `pcm` or CABAC `intra` at a QP; 4:2:0 at 8 / 10 / 12 bits — deeper sources code Main 10 (`hevc_depth`), in-loop filters on by default (`hevc_filters`), VUI range + colour description, Main Still Picture, `rd` / `tiles` / `ctb` and the wavefront), AV1 stills (lossless or quality 0..=100, `speed`, native 8/10/12-bit 4:0:0–4:4:4, a size-derived tile layout, `av1C` from the codec configuration) or VVC items (oxideav-h266's IDR encoder at `qp` or lossless `pcm`, 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 at 8 / 10 bits, any size — the encoder pads to 8 and crops with the SPS conformance window, an odd edge via `clap` (`VVC_ALIGNMENT` = 2), `vvcC` from the VPS / SPS / PPS with the PTL from the VPS, `vvc_options` tool knobs; no VUI — colour rides `colr` only) items, padding + `clap`, grid tiling (automatic 512-px tiles above 4 MP, MIAF 64-px floor; tiles coded in parallel under `threads`, bytes identical to serial), thumbnails, alpha (per-codec `auxC` URN, single-channel `pixi`, own parameter-set ids; AV1 alpha as a monochrome still), Exif / XMP / ICC, transforms as essential properties on the coded item; `"heif"` framework `Encoder` (frame in — planar YCbCr / grey / planar RGB (`Gbrp*`, coded identity-matrix 4:4:4 by AV1) or packed RGB / RGBA / BGR(A) / 16-bit / grey+alpha converted straight into the coding layout — file out; `set_execution_context` or the `threads` option; declared options `codec` (`hevc` / `av1` / `vvc` / `avc`) / `mode` / `qp` / `grid` / `thumbnail` / `range` / `quality` / `speed` / `rd` / `tiles` / `ctb` / `threads` / `depth` / `filters` / `chroma`); the `"heif"` muxer passes its whole-file packets through, so `oxideav convert in.png out.heic` writes a HEIC (see Production defaults) |
| Fuzz | `fuzz/`: `heif_parse`, `heif_compose`, `heif_sequence`, `heif_records` (`mini`, `deti`, `cfen` body + region planner + pack / cut identity, `vvcC` / compact VVC record / VVC SPS head and every typed property with round-trip oracles), `heif_api` (`probe` / `info`), `heif_decode` (`decode_with` / `decode_rgba8` / `decode_all_with` under limits, through the codecs), `heif_framework` (demuxer / decoder / muxer), `heif_writer` (writer → reader: a corpus file re-muxed through `from_files` must decode to the same picture, colour and metadata with truthful brands; bytes driving the high-level encoder — geometry, layout, codec, transforms on the items or an `iden`, grid, thumbnail, alpha, depth, metadata, `iovl` — must give a file that re-parses, passes the MIAF checks, decodes and re-muxes to itself; r489: the whole collection of a seed re-muxed through `from_collection` must be a byte-for-byte fixed point), r486: `heif_records` walks Common Encryption on arbitrary `ienc` / auxiliary-data / item bytes — every scheme, `decrypt` ∘ `encrypt` = identity both ways, the auxiliary data and `nal_subsamples` round-trip and cover the item — and `heif_decode` decodes under a toy cipher (strict and compat readings), with the base-layer fallback, and holds `decode_all_partial` to `decode_all_with` (complete exactly when the whole decode succeeds); `heif_parse` holds every id lookup to the plain walk; seeds: 8 protected files, an `lhv1` stereo pair, a `pred` item chain, `hvt1` tile items, an 83-item tree; daily workflow |

`iscl` is applied at composition (§6.5.13); `tmap` gain maps are
applied on request (`DecodedImage::apply_gain_map` /
`ItemDecoder::tone_mapped()`), the default output stays the base.

## Codec matrix

What each coding format can do in this container, through the
workspace's own codec crates (published versions: h265 0.0.13, h264
0.1, av1 0.1.19, h266 0.0.9). "Derived" = the item as an input of
`grid` / `iovl` / `iden` / `tmap` and as an alpha / depth auxiliary.

| Codec | Still decode | Still encode | Sequence decode | Sequence encode | Derived | Black-box |
|---|---|---|---|---|---|---|
| HEVC (`hvc1` / `hev1`, `lhv1`) | 4:0:0–4:4:4, 8–16 bit, multi-layer | `pcm` lossless (identity-4:4:4 RGB) / `intra` at `qp`, 8 / 10 / 12 bit 4:2:0 | yes (+ alpha tracks) | yes | yes | reader + writer exact vs ffmpeg / libheif / ImageIO (tables below) |
| AVC (`avc1`) | Baseline–High, 4:2:2 / 4:4:4, 10-bit | `StillCodec::Avc`: one IDR at `qp` through oxideav-h264's registry encoder — 4:2:0 / 4:2:2 / 4:4:4 at 8 / 10 / 12 bits (grey coded 4:2:0), CAVLC Baseline / CABAC Main on 8-bit 4:2:0, High / High 10 / High 4:2:2 / High 4:4:4 Predictive otherwise, lossless `pcm` (transform bypass), `avc_options` (`cabac`, `profile`, `transform_8x8`, `deblock`, `intra_4x4`, `gop`), the encoder's own `avcC` (`format=avcc`), 16-aligned + `clap` | yes | yes (`encode_all`: one IDR + P session per track, `avcs`; the `"heif"` muxer takes `"h264"` Annex B or length-prefixed streams) | yes (grid, alpha, thumbnail, mini) | every coded item and every sequence sample byte-exact in ffmpeg's AVC decoder; `heif-info` and `sips` open the `avci` files, ffmpeg's HEIF demuxer and `magick` do not (no third-party `avc1` item support here); ffmpeg plays the `avcs` track as an ordinary `avc1` track |
| AV1 (`av01`) | 4:0:0–4:4:4, 8 / 10 / 12 bit | lossless / quality 0..=100, native layouts | yes | yes | yes | reader + writer exact (tables below) |
| VVC (`vvc1`) | 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 at the SPS depth | `intra` at `qp` or lossless `pcm` (transform-skip coding), 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 at 8 / 10 bits, any size (the encoder's own conformance window; an odd edge via `clap`), `vvc_options` tool knobs | yes (`vvis`, `vvc1` entries; the demuxer announces `"h266"` + `vvcC`) | yes (`encode_all`, the `"heif"` muxer) | yes (grid, overlay, alpha, gain map, mini) | every coded item byte-exact in ffmpeg's VVC decoder; `heif-info` opens the files; `heif-convert` / `magick` (libheif, no vvdec plugin), `sips` and ffmpeg's HEIF demuxer do not decode `vvc1` items here |

VVC specifics (HEIF Annex L, ISO/IEC 14496-15:2024 §11.2.4): the
contract path, the direct item decoder and the `"heif"` framework
codec are byte-identical on VVC stills (`tests/vvc.rs`); `vvs1`
subpicture items and VVC base items (`subp` / `spor`) are parsed and
checked but not reconstructed (an essential `spor` refuses the item,
§6.5.1). No staged conformance or device-sample file carries a VVC
item, so the workspace encoder's output is the corpus. At one QP on
the same pictures (`tests/vvc.rs`, debug build): gentle 128×128 QP 18
— HEVC 2233 B / 47.8 dB, VVC 951 B / 43.9 dB; QP 30 — HEVC 758 B /
39.5 dB, VVC 606 B / 42.4 dB; smooth 512×512 QP 18 — HEVC 2690 B /
52.5 dB, VVC 3109 B / 55.6 dB. The published h266 encoder's intra
prediction is DC-only, so hard-edged synthetic content (the corpus'
mod-256 sawtooth) lands at ~23 dB at every QP; it also codes only
64-sample-multiple pictures (or a single CTU) conformantly, hence the
padding. Those are oxideav-h266 items, not this crate's.

## Corpus scorecard (`docs/image/heif/fixtures/`, 14 bundles)

Container traces (BOX / PITM / ITEM_INFO / IREF / IPRP_PROP /
IPRP_ASSOC / HVCC / HEVC_FRAME_FOR_ITEM) match byte-for-byte on every
bundle; every bundle is MIAF-conformant under `check`.

| Bundle | Pixels vs `expected.png` | Black-box video decoder |
|--------|--------------------------|-------------------------|
| single-image-512x512-q60 | mean 0.03 / max 1 (8-bit) | byte-exact |
| single-image-1x1 (`clap` 64→1) | exact | — |
| single-image-with-thumbnail | mean 0.03 / max 1 | byte-exact |
| still-image-with-alpha | exact (RGBA) | byte-exact (colour item) |
| still-image-grid-2x2 | exact | byte-exact (composed 256×256) |
| still-image-overlay | mean 0.005 / max 2 | — |
| still-image-with-icc / -exif / -xmp | mean 0.03 / max 1 | byte-exact |
| multi-image-burst-3 | mean 0.03 / max 1 (all three items) | byte-exact |
| still-monochrome | exact | byte-exact |
| still-10bit-main10 | mean 0.13 / max 0.4 (8-bit units) | byte-exact (16-bit LE) |
| still-yuv444 | exact | byte-exact |
| image-sequence-3frame | track frames: max 10 vs per-frame oracles | byte-exact (all three samples) |

"Exact" = sample-exact after this crate's YCbCr→RGB conversion; the
non-exact rows differ from the oracle only by its own chroma
upsampling / rounding. The oracle for the sequence bundle's still is a
different encode than the meta primary (mean 1.1 / max 10).

## Real-world interop (`tests/fixtures/`, runs on CI)

A compact fixture set is vendored so the pixel / structure tests run
everywhere, not only where `docs/` is checked out. `corpus/` holds 13
of the staged bundles; `interop/` holds 39 files from three
independent black-box producers — Apple ImageIO (`sips`), libheif
(`heif-enc`, x265 / aom) and ImageMagick — across sizes 1×1 … 4032×3024
(odd sizes included), 8 / 10 / 12-bit, 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4,
alpha, lossless, thumbnails and Apple's 512-px `grid` tiling.

**Reader** (`tests/interop.rs`): every producer file decodes — directly
and through the framework demuxer + `"heif"` codec — to the manifest
geometry / layout; where the layouts coincide the composed planes are
**byte-exact** against the black-box video decoder's raw output
(fingerprinted in `manifest.tsv`, 25+ files across all three
producers); every `expected.png` matches within the reader's own
rounding with exact alpha; every file is MIAF-conformant.

**Writer** (`tests/writer_interop.rs`): every shape `encode_still`
writes re-parses, is MIAF-conformant, round-trips, and — when the
binary is present — is opened by `sips`, `heif-convert`, `magick`,
`ffmpeg` and `heif-info`, alpha files included. ImageMagick (its own
libheif decode) reproduces our decode within 1 code, transforms
included. Apple ImageIO refuses a file whose two items carry
byte-identical HEVC parameter sets, so the alpha auxiliary carries its
own parameter-set ids. The item's range and colour description are
signalled in the HEVC VUI, so `sips` — which takes the sample range
from the bitstream — renders our alpha exactly and our colour within
its own colour management. Lossy AV1 (quality 60 / 30, with alpha)
opens in all four readers and magick reproduces our decode within 1
code.

**Property pool** (r479): ISO/IEC 14496-12 §8.11.14 defines the
`ipco` as an implicitly indexed list that every `ipma` row indexes
into, so the writer interns each distinct property box once — by its
serialized bytes, decoder configurations included — and every item
carrying it (the tiles of a grid, a master and its thumbnail, the
layers of an overlay, the cover of a sequence) references the same
entry; a master and an alpha auxiliary keep separate `hvcC`s because
their parameter-set ids differ (above), and two AV1 items coded
alike — a grey master and its alpha — share one `av1C`. Until r478 a
decoder configuration was written per coded item, so a grid's `ipco`
grew with its tile count. Measured on this machine (`heifenc`,
`sips` 316 / `heif-info` + `heif-convert` 1.23.4 / ImageMagick
7.1.2-29 / ffmpeg 9.0.1; lossless HEVC and AV1):

| layout | tiles | `ipco` entries r478 → r479 | `ipma` form | `sips` | `heif-info` / `heif-convert` | `magick` | `ffmpeg` |
|---|---|---|---|---|---|---|---|
| 4032 × 3024, 512-px grid (HEVC / AV1) | 48 | 52 → **5** | 7-bit both | opens | opens | opens | opens |
| 4032 × 3024, 256-px grid (HEVC / AV1) | 192 | 196 → **5** | 15-bit → 7-bit | opens | refused ("maximum number of child boxes (100) in `ipco`") → **opens** | refused (same limit) → **opens** | opens |
| 4096 × 4096, 128-px grid (HEVC / AV1) | 1 024 | 1 028 → **5** | 15-bit → 7-bit | opens | refused: `iloc` holds 1 025 items (limit 1 000) — before and after | refused: same | refused: 1 025 streams (limit 1 000) — before and after |
| 640 × 480 HEVC + alpha + thumbnail | 1 + 2 | 9 (3 `hvcC`: master, alpha with SPS id 1, thumbnail at its own size) | 7-bit | opens | opens | opens | opens |
| 320 × 240 grey AV1 + alpha (one `av1C`) | 1 + 1 | 6 → **5** | 7-bit | opens | opens | opens | opens |

The 5 entries of a shared-configuration grid are the `hvcC` / `av1C`,
the tile `ispe`, `pixi`, `colr` and the grid's `ispe`. The 100-box
`ipco` ceiling of two readers is a property-count limit the pool
clears at any tile count; the 1 000-item ceiling of three readers is
an item-count limit the pool cannot move (a 1 024-tile grid opens in
`sips` and in this crate only). The writer's own ceilings are 32 767
`ipco` entries, 255 associations per item (both typed refusals) and
the `ipma` form switches at 128 entries (verified on both sides of
the boundary, `tests/writer.rs`). Every written file is checked by
the `heif_writer` fuzz target for a duplicate-free pool, the right
index form and no zero-length extent.

**Degenerate items** (r479): an `iloc` extent of length 0 means "to
the end of the source" (ISO/IEC 14496-12 §8.11.3.2.4.3), so an item
written with an empty body would silently claim every byte after its
offset. `HeifWriter` refuses — at write time, by body kind — an empty
coded body, an empty constrained-extent tile, an empty metadata body
(an empty XMP packet or raw Exif block), an empty `tmap` body and an
empty `tili` payload; the only empty body that is ever laid out is
the cover still's placeholder in a sequence file, whose extent is
re-targeted at the aliased sample before the file is written. The
derived items are bounded the same way: a `grid` outside 1..=256
rows / columns or over a zero canvas and an `iovl` with no input
image are refused (§6.6.2.2 / §6.6.2.3 — a zero-row grid used to
underflow the `rows_minus_one` byte). The reader resolves a foreign
file's zero-length extent per the clause on all three construction
methods (to the end of the file, the `idat`, or the source item).

**Gain maps** (`tests/gainmap.rs`, `tests/fixtures/gainmap/`): four
AVIF files from a black-box gain-map tool (monochrome, RGB, half-size
and BT.2020-application-space gain maps, base headroom 0 → alternate
4) decode with the `tmap` metadata matching the tool's own report, and
`apply_gain_map` at headrooms 0 / 2 / 4 matches the tool's tone-mapped
renditions within 1 code (2 on the half-size resample).

**Layered items** (`tests/layered.rs`, `tests/fixtures/layered/`): a
three-frame MV-HEVC stereo movie from a black-box producer (Apple
VideoToolbox through `AVAssetWriter`; the producer source is vendored)
has its first access unit wrapped by `HeifWriter` as the HEIF stereo
shape — two `lhv1` items over the same access unit with `lsel` 0 / 1
in a `ster` group — and as a bare two-output-layer item. Each view
decodes **byte-exact** against the black-box decoder's per-view output
(`ffmpeg -view_ids 0` / `1`); the framework still stream announces the
two views (`CodecParameters::layers`) and the `"heif"` decoder emits
both frames tagged with the core `LayerIdentity`. No third-party reader
on the machine opens `lhv1` items (reported, not asserted).

**L-HEVC conformance** (`tests/multilayer_conformance.rs`, r485): the
five MPEG multi-layer files (`docs/image/heif/conformance/heic/multilayer00*`)
against their producer's elementary streams (`nokia/bitstreams/`):

| File | Shape | Result |
|---|---|---|
| multilayer001 | `hvc1` base + SHVC SNR `lhv1` (`tols` 1) over one access unit, `altr` | base **byte-exact** vs the black-box decoder (B020 base layer); enhancement layer = B020 layer 1 through the HEVC sequence decoder, 43.7 dB over the base |
| multilayer002 | two 2x2 grids: 4 `hvc1` items (1 IDR + 3 `TRAIL_R`) and 4 `lhv1` items over the same data | 4 base items **byte-exact** (B021 pictures 0–3), base grid exact; the 4 `lhv1` items = B021 layer 1 pictures 0–3 **byte-exact** against the HEVC sequence decoder over the stream (44.7 / 43.6 / 43.2 / 43.2 dB over the base) — the 3 `TRAIL_R` ones since r488, decoded from their own access unit (an image item is independently coded, HEIF B.2.2.1.1; the HEVC decoder outputs the picture of the layer F.8.1.6 would withhold); enhanced grid exact; under `irap_layers_only` they refuse typed (B.2.2.1.3 NOTE 1) and `base_layer_fallback` gives their base layer |
| multilayer003 | `ster` pair of single-layer `hvc1` items | both **byte-exact** (B022) |
| multilayer004 | `avc1` base + SHVC `lhv1` with `exbl` (VPS without an internal base layer) | AVC base **byte-exact** (B024); enhancement decoded against the AVC item's picture (H.265 F.8.1.8) = B023 layer 1 over the black-box B024 picture, 40.5 dB over the base |
| multilayer005 | MV-HEVC: `hvc1` view + `lhv1` `lsel` 1, `ster` | both views **byte-exact** vs `ffmpeg -view_ids` (layer 0 carries ViewId 1) |

`hvc1` items drop the `nuh_layer_id` > 0 NAL units they share with the
`lhv1` item (B.2.2.1.2) and decode layer 0; `lhv1` items without an
`hvcC` take every layer's parameter sets from the `lhvC` (VPS / SPS /
PPS order, Annex B); an `exbl` base is decoded first and handed to the
HEVC sequence decoder as the external base layer. No black-box decoder
here decodes SHVC, so the enhancement-layer oracle is the HEVC crate's
sequence decoder over the producer's stream (its SHVC decode is pinned
to the official SHVC conformance MD5s). `import_item` carries every
item of the five files with its `lhvC` / `oinf` / `tols` / `lsel` byte
for byte and its `exbl` base along (the `lhvC` writer now sets the
`'11'b` reserved bits of 14496-15 §9.5 it dropped).

**Auxiliary layers** (`tests/aux_layers.rs`, r488): an HEVC access
unit that carries an alpha layer next to its picture
(`tests/fixtures/layered/hevc_alpha_128x96.mov`, a black-box
producer's two independent layers) in the shape B.2.2.1.2 / B.2.4 give
it — an `hvc1` master, whose readers ignore the NAL units above the
base layer, and an `lhv1` auxiliary item (`auxC`
`urn:mpeg:hevc:2015:auxid:1`, `lsel` 1) over the same bytes. The
master is the black-box decoder's picture **byte-exact**, its alpha
plane the source ramp within 1 code (mean 0.49). An `lhv1` item
without `lsel` yields the output layers its `oinf` lists for its
`tols` set; when the codec's own derivation of that output layer set
gives other layers — a VPS that outputs only its highest layer, with
an auxiliary layer on top of the primary one — the layer set is
decoded in full (oxideav-h265 0.0.18's layer-set target, `layerset`)
and the listed layers are taken from it, on the registry path and
against an `exbl` base alike (pinned with a scripted codec: no staged
bitstream under this crate's documents has that VPS; the fixture's
layer set 1 holds the alpha layer alone, so there the typed refusal
stays). Which `oinf` `dimension_identifier` marks a layer auxiliary is
not in the staged HEIF / 14496-15 texts (they defer to the VPS
extension of ISO/IEC 23008-2), so no layer is treated as alpha or
depth unless an `auxC` on an item says so.

**Encrypted items** (`tests/encrypted_items.rs`, ISO/IEC 23001-7
Amd 1 §8.3 / §8.4, r485): `ipro` / `sinf` / `schm` schemes, the `ienc`
and `iaux` properties and the `CencSampleAuxiliaryDataFormat` of the
`auxr`-referenced `auxi` item are parsed; `cenc` (CTR, one byte stream
per key), `cens` (CTR with the pattern), `cbc1` (CBC chained per item)
and `cbcs` (CBC with the pattern, chained per subsample), per-item and
constant IVs, several keys per item, decrypt through the caller's
AES-128 (`cenc::BlockCipher`, keyed by KID — the crate holds no key
material and ships no cipher): `ItemDecoder::with_decryptor` /
`DecodeOptions::with_decryptor`. Without one an encrypted item is the
typed `HeifError::encrypted_item` refusal. Over the 13 staged files
with the `drm_cfg` test keys and `openssl` as the black-box cipher:
4 decrypt under the Amd 1 syntax as written (`cbc1`, `cenc` 64 / 128-bit
IV, key roll); the other 9 depart from it (the `ienc` pattern byte holds
skip before crypt — the files' own parameters show the swap; a 16-bit
`multi_subindex_IV`; a `cbcs` item with per-sample IVs chained across
its subsamples) and decrypt under the opt-in `CencReading::compat()`.
All 13 reconstruct one picture, byte-exact against the black-box
decoder on the decrypted item.

The writer protects items too (r486): `HeifWriter::protect_item(id,
scheme, ienc, &aux, aux_info_type_parameter, &cipher)` encrypts a coded
item's body through the caller's cipher (`cenc::encrypt`, the exact
inverse of `decrypt` under the Amd 1 syntax), adds the essential `ienc`,
the `ipro` / `sinf` / `schm` entry and the item's
`item_protection_index`, and writes the auxiliary data
(`CencAuxData::to_bytes`: the single- or the multiple-key
`CencSampleAuxiliaryDataFormat`) as an `auxi` item with an essential
`iaux` behind an `auxr` reference — none when it is empty (one
constant-IV key over the whole item). `cenc::nal_subsamples` lays the
subsamples over length-prefixed NAL units (length fields, non-VCL
units and a caller-chosen lead of each VCL unit clear; optional
16-byte alignment, §9.5.2.2). A constant IV under `cenc` / `cens`
(§8.3.1) and a pattern under `cenc` / `cbc1` are refused.
`tests/protected_items.rs` runs everywhere (no staged file, a toy
block cipher): 3 vendored pictures × 8 protections (all four schemes;
per-item and constant IVs; one and two keys; NAL subsamples and
whole-item) = 24 files that decode to the unprotected picture with the
cipher on the contract and the framework path, refuse typed without
it and never yield the picture under another key. The same test file
writes the vendored inter-coded sequence as `hvc1` items with `pred`
references and decodes each to its track picture (§6.4.9 without the
conformance files).

**Predictively coded items** (`tests/predictive_items.rs`, HEIF §6.4.9,
r485): an `hvc1` item with `pred` references decodes the bitstream its
references' item data (in reference order) and its own form, and is the
picture of its own access unit — C043's two `TRAIL_N` items and C044's
predicted primary are **byte-exact** against the black-box decoder's
pictures 1 / 2 of B010. A predictively coded item of another coding
format is a typed refusal.

**AVC items written by this crate** (`tests/avc_lhevc.rs`
`avc1_items_written_by_this_crate_decode_in_both_decoders`):
`StillCodec::Avc` codes `avc1` items through oxideav-h264's registry
encoder (one IDR picture, `rc=cqp` at `qp`; CAVLC Baseline, or CABAC
Main with `avc_options` `cabac=1`, on 8-bit 4:2:0; since r476 every
High-family layout the registry encoder takes — 4:2:2 / 4:4:4, 10 /
12 bits — under the §A.2 minimum profile, and lossless under `pcm`
(High 4:4:4 Predictive transform bypass); a 4:0:0 source is coded
4:2:0 with neutral chroma, the encoder's grey line; pictures padded to
16 with `clap`), the encoder's own `avcC` record (`format=avcc`), the
`avci` brand (E.4.1.2, with `mif1` + `miaf`), alpha as an `avc1`
auxiliary under the CICP alpha URN (E.2.4), grid tiles, thumbnails,
the `mif3` low-overhead form with explicit `avc1` / `avcC` types, and
the `"heif"` framework encoder's `codec=avc`. Measured: 96×80 CAVLC
QP 20 → 3.4 KB at 46.8 dB luma PSNR; 62×50 CABAC QP 16 → 2.5 KB at
49.3 dB; every item's stream decodes byte-exact in ffmpeg's AVC
decoder (the raw stream — ffmpeg's HEIF demuxer does not read `avc1`
items, nor does ImageMagick; `heif-info` and Apple ImageIO (`sips`)
open the files). Image sequences (`encode_all`, the `"heif"` muxer)
code each track as one encoder session — an IDR followed by P
pictures, `gop` = the frame count unless `avc_options` says otherwise;
an all-IDR `gop=1` sequence is fine since oxideav-h264 0.1.9 rotates
`idr_pic_id` per session itself (H.264 §7.4.3; this crate's own
rotation of the slice headers is gone). The three-sample `avcs` files
(IDR + P, and three IDR access units through `encode_all` and through
the muxer) decode as three distinct pictures, byte-exact in the
black-box reference decoder against this crate's `decode_all`.

**Low-overhead files** (`tests/mini.rs`): `encode_still_minimized`'s
`mif3` files (HEVC / AV1, alpha, ICC, Exif, XMP, gain map, orientation)
decode byte-identically to the regular writer's file of the same
picture, and `heif-convert` renders both identically; it keys its codec
choice on the equivalent brand this writer puts in `minor_version`.

**Tiled / enhanced items** (`tests/tiled.rs`): `tili` items with a
padded last row / column and an empty tile, `cexg` items with one
extent per tile and `cfen` items (Y + Cb + Cr at full or half
resolution, R + G + B under an identity matrix) round-trip through the
writer and the reader (serial and parallel) to the expected
composition; no third-party producer of these exists here. The
high-level encoder writes `tili` under `EncodeOptions::tile_carrier =
TileCarrier::Tiled` (framework `tiling=tili`): the tiles of the grid
rule (explicit `grid_tile` or the automatic 512-px grid above 4 MP)
coded as before — in parallel under the budget, bytes identical — and
packed behind a `deti` offset table with one `tilC` (`tile_item_type`
+ the shared `hvcC` / `av1C` / `avcC` / `vvcC` and the tile `ispe`
through `tipa`), the item carrying `ispe` (the true size) / `pixi` /
`colr` / ICC and the transforms; alpha, depth, thumbnail, Exif / XMP
and the gain map attach to it as to a grid. The picture decodes to
exactly the grid carrier's output on both paths, passes the MIAF /
Amd 2 checks, and `import_item` re-muxes a `tili` byte for byte
(tiles, offset table, `deti` entry, tile properties). No black-box
reader on this machine implements the 2026 item type: they refuse
the primary (an unknown item type is dropped from their item list, so
the `pitm` dangles) and ffmpeg renders the thumbnail instead (see the
writer-direction table); the carrier stays opt-in.

**External tiles** (Amd 2:2026 §6.11.2 / §6.11.5, `external_tiles_urls
= 1`; `tests/external_tiles.rs`): every tile is a HEIF file of its own,
addressed by the `deti` URL template — `baseurl` + `urlextension` + `/`
(+ the directory ID + `/` when `directory_ID_flag`) + the
`tileitemrequesttemplate` with `$tileID$` replaced by `tileIDstart +
index` (row-major), the shape of Table 12; directories hold
`NumTiles / (directoryIDend − directoryIDstart)` tiles each, the last
the remainder. The reader never fetches anything itself:
`ItemDecoder::with_tile_resolver` / `DecodeOptions::with_tile_resolver`
take an `ExternalTileResolver` (any `Fn(&ExternalTileRequest) ->
Result<Vec<u8>>`) that receives the item, index, row / column, tile ID,
directory ID and URL and returns the tile file; without one the decode
is `HeifError::external_tile_unresolved` (`external_tile_info()` reads
back the item and the first URL). Each tile file is checked against the
§6.11.2 shalls (a HEIF-family file, its tile the only image item, no
entity groups, the tiled item's `handler_type`), every tile must share
the first tile's item type and be `tile_width × tile_height` after its
own properties; plain coded tiles decode as parallel jobs under the
thread budget (byte-identical to serial), a tile with transformative
properties through its file's graph, and the canvas is cropped to the
`ispe`. `HeifWriter::add_external_tiled_item` authors the item: the
`deti` with the URL fields, a `tilC` without `tile_item_type` / `tipa`
(§6.11.3.2), an `iloc` entry naming the `deti` with one zero-length
extent (no data in this file; ISO/IEC 14496-12 requires
`extent_count >= 1`); a directory split that leaves a directory empty
is refused (the text gives it no assignment). `import_item` /
`from_files` carry the item and its `deti` across verbatim. `miaf::check`
reports the §6.11 shalls from the `meta` tree (`"HEIF-A2 6.11.2"` an
`iloc` naming no `deti`, `"6.11.5.3"` `no_of_input_items` ≠ `NumTiles`,
`"6.11.3.2"` a `tilC` tail that contradicts the storage form,
`"6.11.3.3"` a `tipa` index past the `ipco` or an essential index 0).

**Pixel transforms** (`sato`, ISO/IEC 23008-12 4th edition working
draft §6.6.2.6; `tests/pixel_transform.rs`): `pixel_transform::PixelTransform`
parses the body (an unrecognised `version` or a reserved token makes
the item ignorable — `Unsupported`, so an `altr` alternative decodes —
and an expression breaking the §6.6.2.6.4 stack rules is `InvalidData`)
and evaluates it per sample at the signalled intermediate precision,
every result saturating to the signed range (Table 6: quotient by 0 is
L, `pow` with L = 0 is 0, negative exponents truncate). The output is
clamped to the item's `pixi` depth (8..=16 composed) and, under a
limited-range `nclx`, to 16..=235 / 16..=240 (times `2^(depth − 8)`;
every channel luma-like under the identity matrix); no colour
conversion touches the inputs. `HeifWriter::add_pixel_transform`
writes the body to `idat` with the `dimg` inputs, `import_item` re-muxes
it, `layout::predict_output` announces the depth, and `miaf::check`
reports the §6.6.2.6.1 shalls (`"HEIF-WD 6.6.2.6.1"`: pixi + ispe on the
item and every input, equal dimensions and colour information). The
Annex J.9.1 (16-bit as two 8-bit lossless HEVC items, `256 × in₁ + in₂`)
and J.9.2 (12-bit base + 8-bit residual, `16 × in₁ + in₂ − 128`) files
decode to their 16-bit source sample for sample, and
`encode::encode_pixel_transform_still` is the producer: a 9..=16-bit
picture coded losslessly as two hidden 8-bit items (HEVC `pcm` in
4:2:0, or lossless AV1 in the source's chroma; `clap` on unaligned
sizes) plus the J.9.1 `sato` primary, the colour and ICC on all three
items — an exact 16-bit HEIF for readers of the new text (alpha is
refused). No black-box reader on
this machine implements the item type: `heif-info` / `heif-convert` /
`magick` refuse the primary (the `pitm` dangles once the unknown item
is dropped), `ffmpeg` reports "Derived Image item of type sato is not
implemented" and lists the hidden inputs as streams, `sips` reads no
size; the same holds for an external-tile `tili` (the tile files
themselves open everywhere).

**Packed `cfen`** (`is_packed_flag = 1`, Amd 1 §6.6.2.5.2 with the Amd
2:2026 §6.6.2.5.3 region derivation): one coded item's luma plane
carries `(num_cols_minus1 + 1) × (num_rows_minus1 + 1)` channel
partitions, each region the partition cell less a guard band of
`2 × hor_guard_band_mul2` / `2 × ver_guard_band_mul2` samples on every
side (`OrigX = k·W + 2·hg`, `EndX = (k+1)·W − (2·hg + 1)`); a
`packed_channel_id` of 0 marks an unused partition, 1 an unspecified
one, both ignored. The printed cell formula reads `image_width /
num_cols_minus1` — a division by zero for one column and regions past
the picture otherwise — while the sentence introducing it partitions
the picture "into (num_cols_minus1+1) × (num_rows_minus1+1) regions";
this crate cuts cells of `image_width / (num_cols_minus1 + 1)` (the
only self-consistent reading; a remainder column / row is outside every
region and ignored, as the clause's last sentence allows) and the
writer emits the same geometry, so files round-trip and the reading is
stated here rather than hidden. `compose::plan_colour_format_enhancement_regions`
returns every region with its output plane (`CfenRegionPlan`),
`compose::pack_colour_format_channels` builds a packed picture from
channel pictures (guard bands and unused partitions mid-grey), and
`HeifWriter::add_colour_format_enhancement_inputs` takes `CfenInput`
entries (unpacked or packed) per input. `tests/tiled.rs` round-trips
Y + packed [Cb Cr] (4:2:0 and 4:2:2, with guard bands, odd sizes with a
remainder column), one packed [Y Cb Cr] 4:4:4 item, RGB 2×2 with an
unused partition, RGBA 2×2 with guard bands, and a packed alpha next to
an unpacked luma; `check` reports a repeated channel (`HEIF-A1
6.6.2.5.1`) and an unpacked `channel_id` 0 (`HEIF-A2 6.6.2.5.3`). The
Amd 2 Table 2 CMYK column (channel 7 = K) parses and writes, but
composes to nothing. The table heads its three columns "depending on
the 'colr' box" and no sentence says which `colr` selects which: an
`nclx` `colr` is mandatory on the item (Amd 1 §6.6.2.5.1) and H.273
has no four-colour code point, so the only way the texts *allow* a
CMYK label is that `nclx` (primaries = transfer = 2) plus a second,
`prof` ICC profile whose data colour space is CMYK (HEIF §6.5.5.1;
`rICC` cannot carry one, ISO/IEC 14496-12 §12.1.5.1) — which the
standard never requires, with polarity and rendering left to the
profile. `K` therefore stays a typed refusal, and that the identity
matrix selects the R / G / B column is this crate's reading, not the
clause's. The divisor reading above is confirmed against the clause's
own partition count, field semantics and loop bounds; no corrigendum
exists, and three points stay this crate's documented choices:
truncating division for a size that is not a multiple of the
partition count, the packed input's own `ispe` as `image_width`, and
the formulas' guard band (`2 × mul2` on each side of every region,
picture edges included) over the semantics' wording.

**Alpha information (`alpx`) — draft status** (r487). HEIF Amd 2:2026
names an `AlphaInformationProperty` once (O.4.6 entry 30) and defines
neither its type nor its syntax; it is the item-property use of the
ISOBMFF `AlphaInformationBox`, which no published text contains. This
crate implements the box as the latest public draft of ISO/IEC
14496-12 §12.11.5.2 gives it — a version-0 FullBox `alpx`,
`premultiplication_mode` in flag bits 0–1 (1: in the non-linear RGB
signal space, 2: in linear display light), `is_float` = flag 4
selecting `float(32)` over `unsigned int(16)` `opaque_value` /
`transparent_value`, in an `ipco` or a visual sample entry
(`props::AlphaInformation`, `Property::Alpx`,
`SampleEntry::alpha_information`). **The four-character code is not
settled** (an earlier ballot text and the 4th-edition working draft
print `alpi`) and the syntax may still change; nothing here should be
relied on as final. On decode, an alpha auxiliary item or alpha track
carrying the box has its plane mapped through the two values to the
§6.9.1 convention (0 transparent, maximum opaque), and modes 1 / 2
report pre-multiplied colour. A `mini` box with `alpha_flag` = 1 and
no alpha item data expands with entry 30 as this property; Amd 2
prints its `opaque_value` as the channel's *bit depth* (the
`bits_per_channel` expression), which the expansion reproduces and
which is not a usable sample value — the alpha of such an item is
read over its full range (`MinimizedImage::native_alpha_information`).
`tmap`: only colour is tone-mapped; the base's alpha — a channel of
the base or its alpha auxiliary — is applied to the reconstruction
(interpretation: the working draft's "carried over" sentence for
in-item channels, the `mini` expansion O.4.4 for auxiliaries; no
published text has a rule), a depth auxiliary is exposed for the item
it references only.

`tmap` carriage is ISO/IEC 23008-12:2025/Amd 1:2025 §6.6.2.4 (the
published amendment, reconciled in r463 against the MPEG draft it was
built from — the one normative addition is the "fully applied"
definition, a weight of +1.0 / −1.0, which the reconstruction already
met): `dimg` = [base, gain map] with `reference_count` 2, the
item body is a `ToneMapImage` (`version` 0, then the C.2 metadata — any
other version is refused), the base carries the baseline `colr`, the
gain map an `nclx` with primaries = transfer = 2 (its matrix / range
decode the stored map; limited range clips to 0..1), the `tmap` item
the alternate `colr`; `ispe` on all three (the output is the base's
size), `pixi` on the `tmap` as the applied colour-resolution hint, the
gain map hidden, the `tmap` compatible brand (§10.2.6), and an `altr`
[tmap, base] group for readers without tone-map support — under MIAF
Amd 1:2025 §7.3.11.5 that grouping with a valid master image is
mandatory (`check` reports `"MIAF-A1 7.3.11.5"`). Decoding the
`tmap` item yields the base by default (an SDR pipeline's choice) and
the normative reconstruction — the map fully applied, re-encoded in
the `tmap` item's `colr` at the `pixi` depth — with
`ItemDecoder::tone_mapped()`; a `tmap` feeding another derived item is
always the applied image (§6.6.2.4.1). The published Amd 1 says
nothing about the other channels; the base's alpha is carried over to
the reconstruction as this crate's reading of §6.9.1 (the 4th-edition
working draft proposes the same). ISO 21496-1 anchors
the application space at HDR reference white = 1.0 but names no
absolute luminance for a PQ alternate; the reconstruction uses
203 cd/m² (the example in its 3.6) unless `with_reference_white`
overrides it, and relative transfers put the peak signal at
2^H_alternate × reference white (3.6 / 3.10).

## Live black-box matrix (r493, widened r497; this machine: macOS 26.6 / Apple M4 Max)

`tests/live_matrix.rs` writes its files on the spot — nothing is
committed; the staged corpus and any other existing files join through
a list (below) — and holds every one of them against two black-box
decoders. It runs wherever `heif-dec` and
`ffmpeg` are installed (both references are needed for a verdict) and
skips otherwise; a producer that is absent contributes no cells.
`cargo test --release --test live_matrix -- --nocapture` prints one
line per file; `OXIDEAV_HEIF_LIVE_BIG=1` adds the large cells,
`OXIDEAV_HEIF_LIVE_FILES=<list>` every file a list names (one path per
line: a staged corpus, a camera roll) as a foreign cell whose shape —
still, collection, sequence — is read from the file, and
`OXIDEAV_HEIF_LIVE_ONLY=<words>` runs the cells whose tag contains
one of the words.

**Reader direction — foreign files read here.** Producers: `heif-enc`
(libheif 1.23.4 with x265 4.3 and aom 3.15), the platform tool `sips`
(HEIC and AVIF), `magick` 7, `ffmpeg` 8 (libsvtav1). The sweep is every
option the tool exposes that changes the file:

| Producer | Cells | What is swept |
|---|---|---|
| `heif-enc`, HEVC and AV1 | 350 | quality 0 … 100 and lossless (RGB and the codec's own); 4:2:0 / 4:2:2 / 4:4:4 × 8 / 10 / 12 bits × even / odd size; monochrome 8 / 10 / 12; alpha (8 / 10 / 12 bits, grey + alpha, pre-multiplied, dropped); thumbnails with and without alpha; 1×1, 2×2, 7×5, 1×33, 65×1, 97×81, 513×385, 1280×720; three rotations, two mirrors and three combinations on odd 4:2:0, even 4:2:0, odd 4:2:2 and odd 4:4:4 pictures, on alpha and on grids; `clli`, `pasp`; five colour presets, matrices 0 / 1 / 2 / 5 / 6 / 9, PQ, limited range (colour, 10-bit, 4:4:4, monochrome); grids of 64 / 128 / 256 (alpha, thumbnail, 10-bit, 4:4:4, monochrome); unified ids, an extra brand, a description, the low-overhead form; PNG / JPEG / TIFF sources carrying Exif, XMP and an ICC profile, both colour boxes at once, the omnidirectional projection property; three chroma downsamplers; a three-image collection; image sequences (frame rate, time base, repetitions 3 / infinite, three GOP structures, key-frame distance, frame cap, alpha, 10-bit, 4:4:4, lossless) and a video track; x265 CTU 16 / 32 / 64, presets, tunes, WPP + slices, loop filters off, AMP / rect / TU depth, transform skip, scaling lists, constrained intra; aom speeds, tiles, CDEF / restoration off, screen content, film grain, 128-pixel superblocks, intra block copy off, real-time, tunes, a quantiser window, alpha quality |
| `sips`, HEIC and AVIF | 71 | its quality scale (numbers and names); the eight sizes; grey, 16-bit, alpha, grey + alpha; JPEG / TIFF / PNG sources carrying Exif, XMP and an ICC profile; three rotations, two mirrors, crop, pad, resample; an image sequence |
| `magick`, HEIC and AVIF | 33 | quality 1 / 50 / 100, lossless, three chroma formats, 10 and 12 bits, alpha, grey, Exif, ICC, an Exif orientation, 1×1, 513×385, a collection |
| `ffmpeg`, AV1 | 19 | 8 and 10 bits, odd size, tiles, two rate points, a slow preset, limited-range BT.709, image sequences (plain, looped, 10-bit), the track header's matrix (three rotations, two mirrors, two mirror-and-turn combinations) |
| large (`OXIDEAV_HEIF_LIVE_BIG=1`) | 11 | 12 MP by three producers, 48 MP (8064×6048) and 16 384×2048 from the platform tool, five of the platform's own pictures (up to 6016×6016, 144 tiles) |
| size sweep (r497), `heif-enc` / `sips` / `magick` | 324 | 22 sizes around the codecs' block sizes — 1×2, 2×1, 3×3, 4×6, 5×4, 8×8, 9×7, 15×17, 16×16, 17×15, 31×33, 32×34, 33×31, 63×66, 64×64, 65×63, 127×130, 129×127, 255×258, 257×255, 640×1, 2×479 — each as 4:2:0, 4:4:4, with alpha and lossless (HEVC and AV1) from the black-box encoder, colour and alpha as HEIC and AVIF from the platform tool, HEIC and AVIF + alpha from `magick`; grids of 64 / 72 / 128 cut at every parity (130×66, 129×65, 257×191, 200×136), with and without alpha |
| staged corpus (r497, `OXIDEAV_HEIF_LIVE_FILES`) | 95 | every file under `docs/image/heif/`: the 66 MPEG / vendor conformance files (items, grids, overlays, `iden`, thumbnails, `altr` / burst / stereo groups, hidden items, Exif, sequences with edit lists, thumbnail and alternate tracks, multi-layer `lhv1`, predictively coded items), the 13 protected ones, the 14 fixture bundles, the two phone pictures |
| the platform's own pictures (r497, the same list) | 418 | every `.heic` under the system's desktop-picture, wallpaper, template and framework folders, one in eight of the 1 512 avatar textures: 8-bit and 10-bit, monochrome, alpha, grids up to 6016×6016, `irot`, ICC, `clli`, Exif, XMP |

Every file is checked four ways:

* **coded planes** — every stream the black-box video decoder exposes
  (items, grid tiles, alpha and thumbnail items, every track sample,
  taken before the container's clean aperture and display matrix, in
  the stream's own sample format) must equal one of this crate's
  reconstructed pictures **sample for sample**;
* **rendered picture** — the primary image, every image of a
  collection and every frame of a sequence, converted to RGB(A), must
  equal the black-box image decoder's PNG within 2 codes in 8-bit
  units, alpha exactly. The tolerance is for the YCbCr → RGB step: the
  equations of H.273 8.3 are real-valued and each implementation
  rounds them once; the largest difference measured in the whole
  matrix is 1 (2 on one 10-bit sequence frame). A transformed picture
  is held against the black-box render of the same coded picture
  written without the property, turned in RGB by the definition of
  the property — the black-box decoder resamples chroma differently
  once it turns a picture, so its own render of the transformed file
  is not a sample-exact reference;
* **metadata** — Exif, XMP and ICC bytes, the `nclx` triple and range,
  bit depth, alpha and pre-multiplication, thumbnails, `clli`, `pasp`,
  frame durations and repetitions must equal the black-box reports;
* **surfaces** — `decode_primary`, the contract `decode` / `info` /
  `decode_all` and the registry demuxer + `"heif"` decoder must agree.

Result of the r497 run (`OXIDEAV_HEIF_LIVE_BIG=1` and the list of
513 files): **1 321 foreign cells, 3 refused by their producer (`sips`
on two AVIF quality settings and a 16-bit grey AVIF), 1 318 files,
1 318 pass** — no file is refused or rendered out of tolerance. In
r493 the same generated cells stood at 462 of 470 (473 of 481 with the
large ones); the staged corpus, put through the matrix for the first
time, at 22 of 95; the platform's pictures at 337 of 418.

**The r498 run, under the new default** (`UnsignalledColour::Bitstream`
for every file; the same generated cells, the large ones, and a list
of 505 files — the 95 staged files and 410 of the platform's
pictures): 1 819 cells, 3 refused by their producer, **1 310 of 1 310
foreign files and 506 of 506 written files pass** — the same counts
as r497's head on the same list, run the same day. What moved is how 15 staged cells pass: the MIAF-branded
conformance files without an `nclx` (C045 – C047, C049 – C053,
MIAF001 – MIAF007) were held to the black box under the opt-in
`Bitstream` reading and marked as shown otherwise by default; they are
now held to it as decoded, and the matrix has no colour-policy
exception left. The staged corpus stands at 95 of 95 either way. The
re-muxes of foreign MIAF files in the matrix are 1 – 20 bytes smaller
(no colour property is written for an item that had none) and render
as before.

Decode time under the new default (`heifbench --no-encode --runs 5
--threads 1`, the same machine and binaries built from r497's head and
this round's, run alternately; median of 5, peak resident set of a
fresh process):

| 12 MP file | r497 head | r498 |
|---|---|---|
| phone HEIC (the staged device sample, 48 tiles, `nclx` present) | 0.249 – 0.256 s, 28 MiB | 0.249 – 0.253 s, 28 MiB |
| one `hvc1` item, no `colr`, `miaf` brand | 0.232 s, 75 MiB | 0.231 s, 75 MiB |
| one `av01` item, ICC `colr` only (as a black-box encoder writes it), `miaf` brand | 0.203 s, 87 MiB | 0.203 s, 87 MiB |
| one `av01` item, no `colr`, `miaf` brand | 0.204 s, 87 MiB | 0.204 s, 87 MiB |
| one `av01` item, no `colr`, no `miaf` brand | 0.404 s, 108 MiB | 0.203 s, 87 MiB |

The last row is what the two AV1 rows above it would have become under
the new default with r497's way of asking an AV1 bitstream for its
description (a decode of the item: measured 0.40 s and 108 MiB on
both before the prefix probe went in). The budgets below are
unchanged.

A cell passes when every comparison that applies to it holds. The
comparisons that do **not** apply are stated on the cell, and are, over
the 513 listed files: 13 protected items (no reader here has a key;
`tests/protected_items.rs` decodes them under their test keys), 3
`lhv1` and 2 predictively coded files and 4 others the black-box
image decoder refuses (the coded planes are still held to the
black-box video decoder), one file whose primary item is a thumbnail
(the black box shows its master), one sequence track both independent
video decoders refuse (its pictures reference one that is not among
its samples).

What the r497 run found in this crate, fixed in the same round:

* **A picture without an `nclx` colour property was always shown full
  range.** 51 of the 95 staged files came out up to 21 codes from every
  black-box reader: outside MIAF files the bitstream's own description
  stands, and an HEVC bitstream without the range flag is limited
  range (see *Metadata and colour*, `UnsignalledColour`). In a MIAF
  file r497 kept the MIAF default where the black boxes apply the
  bitstream, and held those cells to the black box under
  `UnsignalledColour::Bitstream`; since r498 that is the default and
  the cells are held to it as they are.
* **81 of 418 of the platform's own pictures were wrong**: 46 could not
  be decoded ("item without an hvcC property") and 35 lost their alpha
  plane, because the files associate `irot` ahead of `hvcC` / `auxC`
  and HEIF §6.5.1 has readers ignore a descriptive property that
  follows a transformative one. The decoder configuration and `auxC`
  are now honoured wherever they stand (observed behaviour: every
  black-box reader does).
* **A sequence with a thumbnail track or a video alternate came out as
  16 frames for 8** (3 conformance files): thumbnail tracks and all
  but one track of an alternate group are no longer played.
* **The four low-overhead files** (`heic` / `avif` in
  `ftyp.minor_version`, no explicit codec types) **and the four files
  with an essential projection property**, refused until r497, decode
  (observed behaviour; see the CHANGELOG).
* **A re-mux could change the colour of a picture without an `nclx`**
  by gaining or losing the `miaf` brand.

Where this crate and the black-box image decoder differ **by reading
of the documents**, each stated on its cell: an overlay on a
translucent canvas (`canvas_fill_value` A below 65 535 — this crate's
output carries the canvas's alpha, HEIF §6.6.2.2; the black box shows
the fill opaque; the colour samples agree within 1 code on the two
conformance files); an overlay layer at a negative offset (shown here
— "pixel locations with a negative offset value are not included",
the rest is — and left out there: one conformance file); an `altr`
group (one entry here, its first decodable member; every member
written out there); an edit list repeated a non-integer number of
times (`Times(2)` here by MIAF Amd 1:2025 A.2's rounding up, 1 there).

Where the references themselves stop (each measured, none a defect of
a file): the black-box video decoder cuts a clean aperture to even
sizes and refuses a 1-sample one, shows a grid as its tiles, and does
not read low-overhead files or `iden` derivations; the black-box image
decoder shows a track's coded pictures (neither a sample entry's clean
aperture nor the track matrix is applied — the frames are cut and
turned by definition before comparing); every
reader on the machine shows **limited-range monochrome unscaled**,
where this crate scales luma by the range flag whatever the chroma
format (and the black-box encoder flags limited range on full-range
grey samples) — there is no reference rendering for those 2 + 2 cells,
their coded planes are exact; the black-box report calls a track
without an edit list "played once" where MIAF Amd 1:2025 A.2 says
indefinitely, which is what `Track::loop_behaviour` answers.

**Writer direction — files written here.** 506 files from every
path of the writer, each put through the same four checks (the
black-box decoders must reconstruct, sample for sample, what this
crate decodes from its own file) plus two more: `heif-info`, `heif-dec`
and `ffmpeg` must take the file with **nothing on their error
streams** and the platform reader must open it; and (r497) **the
system must treat it as an ordinary photo** — `qlmanage -t` makes a
thumbnail of the picture's shape whose mean colour is the picture's
(alpha-weighted, within 24 codes: the thumbnail is resampled and
colour-managed; the largest difference measured is 9.8), and the
metadata importer behind `mdls` (`mdimport -t -d3`, run on the file
without indexing it) reports the picture's pixel size and whether it
has alpha.

| Writer path | Cells | Shapes |
|---|---|---|
| `encode_still`, × HEVC lossy, HEVC lossless, AV1 lossy, AV1 lossless | 242 | 4:2:0 / 4:2:2 / 4:4:4 / monochrome × 8 / 10 / 12 bits, odd sizes, alpha on each layout, 10-bit alpha, pre-multiplied alpha; 1×1, 2×2, 7×5, 1×33, 65×1, 513×385; grids (alpha + thumbnail, 4:4:4 10-bit); thumbnail; Exif + XMP + ICC; limited range (colour and monochrome), BT.709, BT.2020 PQ 10-bit, the identity matrix; `irot` 1 / 2 / 3, `imir` 0 / 1 and two combinations on odd 4:4:4, even 4:2:0 and odd 4:2:0; `clap` on 4:4:4 and 4:2:0; transforms on an `iden`; a depth auxiliary |
| other writers, × the same four | 32 | `encode_overlay`; `encode_still_minimized` with and without alpha; contract `encode_rgb8` / `encode_rgba8`; `encode_all` as a three-image collection, a five-frame sequence and one with an alpha track |
| rate and structure | 13 | HEVC QP 1 / 51, CTB 16 / 32 / 64, tiles, RD, loop filters off, a threaded grid; AV1 quality 1 / 100, both speeds |
| re-mux (`HeifWriter::from_collection`) of foreign files | 9 | thumbnail + alpha, grids, pre-multiplied alpha, `clli`, a collection, Exif / XMP / ICC from the platform tool and from `magick` |
| size sweep (r497), × the same four | 208 | the 22 sizes of the reader sweep as 4:2:0 and as 4:4:4 with alpha; grids of 64 / 128 over 130×66, 129×65 and 257×191 with and without alpha; a gain map (`tmap`, rebuilt from the committed gain-map fixture); a burst of eight pictures |
| 12 MP (`OXIDEAV_HEIF_LIVE_BIG=1`) | 2 | 4032×3024, HEVC and AV1, the automatic 96-tile grid on 8 workers |

Result: **506 written, 506 pass** — every written file is
reconstructed by the black-box decoders to the samples this crate
decodes, rendered within tolerance, reported with the metadata that
was written, taken silently by the three command-line readers, opened
by the platform reader, thumbnailed (486 thumbnails compared) and
indexed (494 files) by the system — except where a reader has no
support for the shape from any producer, which is noted per cell and
was measured on a foreign file each time: the
black-box video decoder on 1-sample-wide pictures, low-overhead files,
`iden` and `tmap` derivations (it shows the base image), and grid
files over 5 MB (its probe budget ends before the last tile); the
platform reader on low-overhead files and on 12-bit 4:2:2 / 4:4:4
HEVC; the system's thumbnailer on pictures one or two samples thin
(it does not return — on the platform tool's own 640×1 and 640×2 HEIC
files either; the test runs it against a clock); the system on
pre-multiplied alpha (reported and shown opaque, the black-box
encoder's files the same) and on a sequence with an alpha track (it
divides the colour by the alpha once more: the black-box encoder's
flat (100, 120, 90) under alpha 0.59 is thumbnailed as (167, 204, 150);
stills are right). The largest rendering difference from the black-box
image decoder over the 506 files is 1 code (3 on three lossy overlays,
4 on one). Overlays are held to 4 codes instead of 2:
the canvas is composed in 8-bit YCbCr here and in RGB there, so the
sRGB fill passes through one more quantisation.

What the r497 writer direction found, fixed in the same round:

* **The cover of a sequence with an alpha track had no alpha.** The
  system thumbnails the track's first frame (translucent) where an
  item reader showed the cover (opaque); the cover now carries an
  alpha auxiliary holding the first alpha sample.

What the r493 writer direction found:

* **The still encoder could not declare pre-multiplied alpha.**
  `EncodeOptions::with_premultiplied_alpha` adds the `prem` reference.
* **The platform reader refuses a `prem` master whose alpha auxiliary
  is a hidden item** (it opens the same bytes with the hidden flag
  cleared, and hidden straight alpha): the alpha auxiliary of a
  pre-multiplied master is written visible.

The platform reader's own rendering is recorded per cell and not
asserted: on this matrix's noisy 4:2:0 pictures it differs from every
other reader by up to ~80 codes at single pixels (mean ≈ 4.5; 4:4:4
and monochrome pictures are within 2) — its chroma reconstruction is
its own — and it reports `irot` / `imir` as an orientation instead of
applying them.

**Verified against outside files since r497** (the staged conformance
set through the black-box image decoder's render, not only its coded
planes): `iovl` overlays, `iden` derivations and grids of them, grids
with an output crop, hidden items, thumbnails, `altr` / burst groups,
Exif, sequences with edit lists. **Still never verified against an
outside rendering** (no reader on this machine shows them; coded
planes against the black-box video decoder where it reads them, this
crate's own round trips otherwise): depth and other non-alpha
auxiliaries, `clap` away from the origin from a foreign writer, the
tone-mapped rendition of a gain map (`tmap`; the base rendition is
verified), `tili` tiled items, AVC / VVC / L-HEVC items, predictively
coded items, protected items, metadata tracks, `pixi`-described
unusual channel layouts, 16-bit coded samples, the live-photo style
sequence of a phone (none is staged: see `device-samples/README.md`).

## Decoding in bands: a bounded-memory path for large pictures (r497)

`decode_bands_with(bytes, &DecodeOptions, |first_row, band| …)` (and
`decode::decode_item_bands` / `decode_primary_bands` over a parsed
file) hands the output image to a sink **band by band**, top to
bottom, each band the full width of the image. The bands' planes, one
after another, are byte for byte the planes `decode_with` returns.

A picture stored as a `grid` of plain coded tiles — what a phone
writes for a 12 MP or a 48 MP still — is decoded one band of tiles at
a time: a tile row, or a tile **column** when the picture is shown
turned a quarter (`irot`, a portrait shot; mirrors and half turns are
taken the same way, the first band being whichever row or column the
shown picture starts with). Each band is composed, oriented and handed
over before the next is decoded, so the reader holds one band of tiles
(plus the tiles in flight under `DecodeOptions::threads`, which
decodes the tiles of a band in parallel) instead of the picture. A
caller that scales, converts or stores each band and drops it keeps
its peak near one band whatever the picture's size.

Everything else is decoded whole and delivered as one band
(`BandedDecode::is_banded()` tells): a single coded item, a grid under
a clean aperture, with an alpha plane, of odd size or of odd tile
size, a grid of one band, a 4:2:2 grid that is turned (the turn
promotes it to 4:4:4 over the whole canvas), overlays and the other
derivations. A file that fails in a later band has delivered the bands
before it; the error is the one `decode_with` gives. The limits of
`DecodeOptions` are checked before the first tile is decoded.

`tests/bands.rs` holds the bands to the whole-picture decode for both
codecs, every layout, cut last rows and columns, every `irot` / `imir`
chain the writer takes, and 1, 2 and 5 workers; the `heif_decode` fuzz
target holds them on arbitrary files.

**Measured** (`heifbench --bands --runs 5 --threads N`, release build,
Apple M4 Max; the machine was shared with other builds, so the times
are medians and the two decode columns are taken back to back in one
process; peak resident set of a fresh process per column — "+ RGBA"
converts the picture, or each band, to packed RGBA and drops it):

| File | Whole decode | Band decode | Peak RSS, whole | Peak RSS, bands | Peak RSS, whole + RGBA | Peak RSS, bands + RGBA |
|---|---|---|---|---|---|---|
| 12 MP phone HEIC (the staged device sample: 48 tiles, `irot` 3 — 8 bands of tile columns), 1 worker | 305 ms | 308 ms | 32 MiB | 18 MiB | 76 MiB | **24 MiB** |
| 48 MP HEIC (the platform tool's 8064×6048 re-size of it: 192 tiles, 16 bands), 1 worker | 712 ms | 717 ms | 86 MiB | 22 MiB | 269 MiB | **32 MiB** |
| 12 MP AVIF (the platform tool, 48 tiles, 6 bands), 1 worker | 373 ms | 374 ms | 35 MiB | 24 MiB | 79 MiB | **28 MiB** |
| 12 MP phone HEIC, 4 workers | 84 ms | 113 ms | 42 MiB | 22 MiB | 85 MiB | 27 MiB |
| 48 MP HEIC, 4 workers | 197 ms | 212 ms | 102 MiB | 30 MiB | 283 MiB | 51 MiB |
| 12 MP AVIF, 4 workers | 124 ms | 132 ms | 48 MiB | 35 MiB | 89 MiB | 44 MiB |

The bytes are the whole decode's (the benchmark asserts the plane
digests and the RGBA digest on every run). Serial, the band decode
costs nothing; under a thread budget it is 7 – 35 % slower than the
whole-picture decode, because only the tiles of one band are in
flight at a time — the path buys memory, not speed. A viewer's whole
path on a 48 MP phone picture falls from 269 MiB to 32 MiB.

**Budgets** (release build, this machine class; what the figures above
and the encode table below are held to):

| | Time | Peak RSS |
|---|---|---|
| 12 MP phone HEIC, decode to planes, 1 worker / 4 workers | ≤ 0.5 s / ≤ 0.15 s | ≤ 48 MiB |
| 12 MP, decode + packed RGBA, whole picture | + ≤ 0.05 s | ≤ 96 MiB |
| 12 MP, decode + RGBA band by band | as the whole decode at 1 worker | ≤ 32 MiB |
| 48 MP HEIC, decode to planes, 1 worker / 4 workers | ≤ 1.6 s / ≤ 0.45 s | ≤ 110 MiB |
| 48 MP, decode + packed RGBA, whole picture | + ≤ 0.2 s | ≤ 320 MiB |
| 48 MP, decode + RGBA band by band | as the whole decode at 1 worker | ≤ 64 MiB |
| 12 MP HEVC encode (QP 18, automatic grid), 1 worker / 8 workers | ≤ 4 s / ≤ 0.7 s (r497: 3.87 s / 0.63 s) | ≤ 80 MiB / ≤ 128 MiB (71 / 117) |
| 12 MP AV1 encode (quality 60), 8 workers | ≤ 0.6 s (0.48 s) | ≤ 136 MiB (124) |
| 48 MP HEVC encode, 8 workers | ≤ 2.8 s (2.47 s) | ≤ 300 MiB (279; 141 of it held before the encode starts — the source picture) |

The decode-time ceilings are those of the r493 table below (measured
on other 12 MP / 48 MP pictures: 421 ms and 1 464 ms serial); the
encode side did not change this round and its figures are a
re-measurement of the r487 / r488 tables.

## A viewer's path: open, decode, RGBA (r493)

`heifbench --rgba [--runs N] [--threads N] <file>...` times what a
viewer does with a still — parse and `info`, decode the primary, turn
it into packed RGBA (`HeifImage::to_rgba8`) — and measures the peak
resident set of a fresh process doing all three. The files are the
live matrix's large cells: a 12 MP (4032×3024) and a 48 MP (8064×6048)
picture converted from JPEG by the platform tool (grids of 512-pixel
tiles, as a phone writes them) and one of the platform's own 6016×6016
pictures. Nine other builds shared the machine during the run: each
figure is the median of 7, and the two RGBA columns are measured in
the same process, back to back, so their ratio holds whatever the
load.

| File | Open | Decode | RGBA, r493 | RGBA, the per-sample kernel it replaces | Total | Peak RSS |
|---|---|---|---|---|---|---|
| 12 MP HEIC, 1 worker | 0.13 ms | 421 ms | 47 ms | 101 ms | 471 ms | 75 MiB |
| 12 MP AVIF, 1 worker | 0.07 ms | 315 ms | 35 ms | 67 ms | 350 ms | 76 MiB |
| 48 MP HEIC, 1 worker | 0.20 ms | 1464 ms | 178 ms | 333 ms | 1643 ms | 282 MiB |
| 6016×6016 HEIC, 1 worker | 0.22 ms | 1232 ms | 103 ms | 205 ms | 1337 ms | 234 MiB |
| 12 MP HEIC, 4 workers | 0.11 ms | 101 ms | 12 ms | 73 ms | 114 ms | 88 MiB |
| 48 MP HEIC, 4 workers | 0.22 ms | 406 ms | 41 ms | 299 ms | 446 ms | 318 MiB |
| 6016×6016 HEIC, 4 workers | 0.25 ms | 366 ms | 30 ms | 222 ms | 397 ms | 273 MiB |

Opening a file is a tenth of a millisecond at any size and decode is
the codec crates' time (the profile of the 12 MP HEIC is HEVC residual
decoding and transforms; the container's own copies and clears are 3 %
of it). What the container side was wasting was the last step: the
conversion called a closure per pixel that located every sample by
offset arithmetic, re-evaluated every term of the H.273 equations in
floating point and grew the output one pixel at a time. It now
computes each term that depends on a single sample once per sample
*value* (tables of 2^depth entries; for 8-bit pictures the quantised
red and blue of every (luma, chroma) pair as well), walks rows through
slices, and evaluates only green — the one channel that depends on
all three samples — per pixel, with the very operations the kernel
used: **the bytes are identical** (`rgb::tests`: every layout, depth,
matrix, range and alpha combination against the kernel, which stays
public as `rgb::for_each_pixel`; the digest column of `heifbench`; the
benchmark asserts it on every run). In a quieter run the 12 MP figure
was 28 – 29 ms against 84 ms. `HeifImage::to_rgba8_with_threads` /
`to_rgb8_with_threads` (`rgb::planes_to_rgb8_threads`) convert bands
of rows on a caller-granted budget — same bytes — which is the
4-worker column: 6 – 7× the old conversion, and the RGBA step falls
from two fifths of the 4-worker total to a tenth. `to_rgba8` / `to_rgb8`
stay serial. The peak is the decoded planes plus the RGBA buffer
(48 MP: 70 + 186 MiB); the conversion's tables add at most 0.2 MiB.

## Conformance matrix (r474, this machine: macOS 26.6 / Apple M4 Max)

Generated by `tests/conformance_matrix.rs` (every cell is a
measurement from that run; rerun it with `OXIDEAV_HEIF_MATRIX_12MP=1`
in a release build to refresh — it prints the three tables and writes
`matrix.md` to its scratch directory; CI runs it without the 12 MP
rows, which take a 12 MP encode per codec; `OXIDEAV_CLI=/path/to/oxideav`
routes the round-trip table through the real binary). Producers: Apple
ImageIO `sips`, libheif 1.23.4 `heif-enc` with x265 4.3 and with aom
3.15, ImageMagick 7 (libheif 1.23.1), ffmpeg 8 with libsvtav1 4.2
(AVIF only — it has no HEIF muxer). The black-box reference for the
reader direction is ffmpeg's own HEIF / AVIF demux + decode
(libdav1d / native hevc), compared plane by plane on the region it
emits; readers for the writer direction are `sips`, `heif-convert`,
`magick`, `ffmpeg` and `heif-info`.

Verdicts: **exact** = byte-exact planes (alpha included where the
black box exposes it); **Δ** = measured difference in code units;
**no producer** = the tool has no such option; **dropped** = the
producer wrote the file without the feature (measured, e.g. `sips` and
`magick` code a grey PNG as 4:2:0; `sips` bakes mirrors / crops into
pixels); **decodes; no black-box reference** = ffmpeg refuses the
file (every producer's 1×1 file) while this crate decodes it.

Reader-side behaviours the run measured (they explain every non-exact
cell below and are not this crate's defects): ffmpeg's HEIF demuxer
refuses every 1×1 file, emits the *coded* picture for files whose
`clap` it does not apply (heif-enc / magick odd sizes: the overlap is
compared), crops odd Apple / sips sizes to even, and exposes Apple's
4032×3024 grid as its first 512×512 tile only; Apple ImageIO (`sips`)
applies neither `irot` nor `imir` when rendering — third-party files
included (libheif's rotated AVIF renders 1024×722 there, 722×1024
everywhere else) — and runs its own colour pipeline (a few hundred
saturated pixels differ by up to ~100 codes, mean ≈ 1.5, on files
every other reader renders within 1 code; its 10-bit renders differ
by up to 5). `heif-enc -L` writes RGB (matrix 0) items, compared as
`gbrp`. The r474 run added this crate's AVC and VVC items to the
writer direction: no third-party decoder on the machine renders
`avc1` or `vvc1` items (libheif without plugins, ImageMagick, ffmpeg's
HEIF demuxer refuse them — their streams are byte-exact in ffmpeg's
raw decoders, see the codec matrix), `heif-info` opens every file,
and Apple ImageIO renders the AVC items (within 1 code at 63×61; its
usual saturated-pixel deltas at 96×80). Every r464 cell is unchanged
in r474 (no regressions).

#### Reader direction (producer → this crate; verdict vs the black-box video decoder)

| Feature | sips (Apple ImageIO) | heif-enc x265 | heif-enc aom | magick | ffmpeg (libsvtav1) |
|---|---|---|---|---|---|
| 1×1 | decodes; no black-box reference (the black-box decoder refuses the file) · 4:4:4 8b | decodes; no black-box reference (the black-box decoder refuses the file) · 4:4:4 8b | exact · 4:2:0 8b | decodes; no black-box reference (the black-box decoder refuses the file) · 4:4:4 8b | producer refused ([vost#0:0/libsvtav1 @ 0x93302c000] Terminating thread with return code -12 (Cann) |
| 7×5 | exact (black-box emits 6×4: even-cropped; overlap compared) · 4:4:4 8b | exact (black-box emits 6×4: even-cropped; overlap compared) · 4:4:4 8b | exact · 4:2:0 8b | exact (black-box emits 6×4: even-cropped; overlap compared) · 4:4:4 8b | exact · 4:2:0 8b |
| 63×61 | Δ max 50 mean 0.86 (black-box emits 62×60: even-cropped; overlap compared) · 4:4:4 8b | Δ max 41 mean 0.80 (black-box emits 62×60: even-cropped; overlap compared) · 4:4:4 8b | exact · 4:2:0 8b | Δ max 41 mean 0.79 (black-box emits 62×60: even-cropped; overlap compared) · 4:4:4 8b | exact · 4:2:0 8b |
| 96×80 | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b |
| 4032×3024 (12 MP) | exact (black-box emits the first 512×512 grid tile; that region compared) · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b |
| 8-bit | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b |
| 10-bit | exact · 4:2:0 10b | exact · 4:2:0 10b | exact · 4:2:0 10b | exact · 4:2:0 10b | exact · 4:2:0 10b |
| 12-bit | no producer (no such option) | exact · 4:2:0 12b | exact · 4:2:0 12b | exact · 4:2:0 12b | no producer (no such option) |
| 4:0:0 | dropped (wrote 4:2:0 8b) · 4:2:0 8b | exact · 4:0:0 8b | exact · 4:0:0 8b | dropped (wrote 4:2:0 8b) · 4:2:0 8b | no producer (no such option) |
| 4:2:0 | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b | exact · 4:2:0 8b |
| 4:2:2 | no producer (no such option) | exact · 4:2:2 8b | exact · 4:2:2 8b | exact · 4:2:2 8b | no producer (no such option) |
| 4:4:4 | exact · 4:4:4 8b | exact · 4:4:4 8b | exact · 4:4:4 8b | exact · 4:4:4 8b | no producer (no such option) |
| alpha | exact (alpha exact) · 4:2:0 8b +α | exact (alpha exact) · 4:2:0 8b +α | exact (alpha exact) · 4:2:0 8b +α | exact (alpha exact) · 4:2:0 8b +α | no producer (no such option) |
| lossless | no producer (no such option) | exact · 4:4:4 8b | exact · 4:4:4 8b | exact · 4:4:4 8b | no producer (no such option) |
| thumbnail | no producer (no such option) | exact · 4:2:0 8b | exact · 4:2:0 8b | no producer (no such option) | no producer (no such option) |
| Exif | exact · 4:2:0 8b | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) |
| XMP | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) |
| ICC | exact · 4:2:0 8b | no producer (no such option) | no producer (no such option) | exact · 4:2:0 8b | no producer (no such option) |
| irot | exact · 4:2:0 8b | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) |
| imir | dropped (no imir property (pixels mirrored)) · 4:2:0 8b | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) |
| clap | dropped (no clap property (pixels cropped)) · 4:2:0 8b | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) |
| sequence | exact · track yuv420p | no producer (no such option) | no producer (no such option) | no producer (no such option) | exact · track yuv420p |
| gain map | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) | no producer (no such option) |

#### Writer direction (this crate → readers; render vs our decode, 8-bit units; refreshed r478)

| Written shape | sips | heif-convert | magick | ffmpeg | heif-info |
|---|---|---|---|---|---|
| hevc 1×1 | exact | exact | exact | exact | opens |
| av1 1×1 | exact | exact | exact | exact | opens |
| hevc 7×5 | exact | exact | exact | exact | opens |
| av1 7×5 | exact | exact | exact | exact | opens |
| hevc 63×61 | Δ max 2 mean 0.60 | exact | exact | exact | opens |
| av1 63×61 | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| hevc 96×80 | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| av1 96×80 | Δ max 2 mean 0.60 | exact | exact | exact | opens |
| avc 63×61 | REFUSED (Try 'sips --help' for help using this tool) | REFUSED (Could not decode image: Error while loading plugin: No decoding plugin installed) | REFUSED (magick: no decode delegate for this image format `/var/folders/8b/pm870yn91m90z2) | REFUSED (Error opening output files: Invalid argument) | opens |
| vvc 63×61 | REFUSED (Try 'sips --help' for help using this tool) | REFUSED (Could not decode image: Error while loading plugin: No decoding plugin installed) | REFUSED (magick: Error while loading plugin: No decoding plugin installed for this compre) | REFUSED (Error opening output files: Invalid argument) | opens |
| avc 96×80 | REFUSED (Try 'sips --help' for help using this tool) | REFUSED (Could not decode image: Error while loading plugin: No decoding plugin installed) | REFUSED (magick: no decode delegate for this image format `/var/folders/8b/pm870yn91m90z2) | REFUSED (Error opening output files: Invalid argument) | opens |
| vvc 96×80 | REFUSED (Try 'sips --help' for help using this tool) | REFUSED (Could not decode image: Error while loading plugin: No decoding plugin installed) | REFUSED (magick: Error while loading plugin: No decoding plugin installed for this compre) | REFUSED (Error opening output files: Invalid argument) | opens |
| hevc lossless (pcm) | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| av1 lossless | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| hevc 1200×900 grid 64 (285 tiles, 5-entry ipco) | Δ max 2 mean 0.62 | exact | exact | exact | opens |
| av1 1200×900 grid 64 (285 tiles, 5-entry ipco) | Δ max 2 mean 0.62 | exact | exact | exact | opens |
| hevc 2048×2048 grid 64 (1 024 tiles) | Δ max 2 mean 0.62 | refused: `iloc` holds 1 025 items (limit 1 000) | refused: same | refused: 1 025 streams | refused: same limit |
| hevc 4:0:0 (grey) | exact | exact | exact | exact | opens |
| av1 4:0:0 (grey) | exact | exact | exact | exact | opens |
| av1 4:4:4 10-bit | Δ max 0 mean 0.00 | Δ max 0 mean 0.12 | Δ max 1 mean 0.27 | Δ max 1 mean 0.45 | opens |
| hevc alpha | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| av1 alpha | Δ max 2 mean 0.60 | exact | exact | exact | opens |
| hevc thumbnail | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| hevc Exif+XMP+ICC | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| hevc irot | Δ max 2 mean 0.61 (ImageIO orientation 8 applied) | exact | exact | exact | opens |
| hevc imir | Δ max 2 mean 0.61 (ImageIO orientation 2 applied) | exact | exact | exact | opens |
| hevc clap | Δ max 1 mean 0.57 | exact | exact | exact | opens |
| hevc irot+imir | Δ max 2 mean 0.61 (ImageIO orientation 7 applied) | exact | exact | exact | opens |
| hevc iden (irot+imir on an iden) | Δ max 2 mean 0.61 (ImageIO orientation 7 applied) | exact | exact | opens; renders 96×80: rotation not applied | opens |
| av1 iden (irot+imir on an iden) | Δ max 2 mean 0.61 (ImageIO orientation 7 applied) | exact | exact | opens; renders 96×80: rotation not applied | opens |
| hevc depth auxiliary | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| av1 depth auxiliary | Δ max 2 mean 0.61 | exact | exact | exact | opens |
| hevc overlay (2 layers, alpha) | Δ max 3 mean 0.48 | Δ max 3 mean 0.41 | Δ max 3 mean 0.41 | Δ max 201 mean 47.22 (renders 88×72; overlap compared) | opens |
| av1 overlay (2 layers, alpha) | Δ max 3 mean 0.48 | Δ max 3 mean 0.41 | Δ max 3 mean 0.41 | Δ max 201 mean 47.22 (renders 88×72; overlap compared) | opens |
| hevc grid 64 + thumbnail | Δ max 2 mean 0.62 | exact | exact | exact | opens |
| hevc tili 64 + thumbnail (r478) | REFUSED (Try 'sips --help' for help using this tool) | REFUSED (Could not read HEIF/AVIF file: Invalid input: Non-existing item ID referenced: ') | REFUSED (magick: Invalid input: Non-existing item ID referenced: 'pitm' box references an) | Δ max 231 mean 98.32 (renders 48×36: the thumbnail, not the tiled item) | REFUSED (Could not read HEIF/AVIF file: Invalid input: Non-existing item ID referenced: ') |
| av1 tili 64 (r478) | REFUSED (Try 'sips --help' for help using this tool) | REFUSED (Could not read HEIF/AVIF file: Invalid input: Non-existing item ID referenced: ') | REFUSED (magick: Invalid input: Non-existing item ID referenced: 'pitm' box references an) | REFUSED (Error opening output files: Invalid argument) | REFUSED (Could not read HEIF/AVIF file: Invalid input: Non-existing item ID referenced: ') |
| hevc collection (3 pictures, per-item Exif) | Δ max 2 mean 0.61 | opens | opens | exact | opens |

#### Round trip at the production defaults (PNG → file → PNG; PSNR vs the source, 8-bit RGB)

`oxideav convert src.png out.heic` / `out.avif` with no options (the
real binary, `OXIDEAV_CLI`), the file decoded back by this crate and
rendered by every reader; the 96×80 rows are bounded by the
picture's own 4:2:0 chroma (its lossless 4:2:0 coding is ~35 dB). The
AVIF rows moved with the AV1 crate between r464 (0.1.19) and r474
(0.1.20): 96×80 763 → 817 bytes at 33.01 → 32.91 dB, 12 MP 28066 →
28862 bytes at 47.35 → 47.31 dB — the codec's rate point, not this
container's doing; the HEIC rows are byte-identical.

| File | bytes | this crate | sips | heif-convert | magick | ffmpeg | heif-info |
|---|---|---|---|---|---|---|---|
| HEIC 96×80 | 1517 | 33.82 dB | 32.83 dB | 33.82 dB | 33.82 dB | 33.81 dB | opens |
| AVIF 96×80 | 817 | 32.91 dB | 32.13 dB | 32.92 dB | 32.92 dB | 32.91 dB | opens |
| HEIC 4032×3024 (12 MP) | 90131 | 47.69 dB | 46.84 dB | 47.69 dB | 47.69 dB | 47.57 dB | opens |
| AVIF 4032×3024 (12 MP) | 28862 | 47.31 dB | 46.65 dB | 47.30 dB | 47.30 dB | 47.19 dB | opens |

The `av1 4:4:4 10-bit` row is a real 10-bit 4:4:4 item since r464 (a
16-bit source used to drop to 8-bit 4:2:0 on the AV1 path; Apple
ImageIO renders the 4:4:4 item exactly). Every reader-direction cell
that is not `exact` is explained by the
producer (`no producer`, `dropped`) or by the reference decoder (the
1×1 refusals; the 63×61 4:4:4 HEIC files, where ffmpeg's even-cropped
output differs from ours by up to 50 codes at scattered pixels while
the producers' own PNG renders of the same files match this crate
within 1 code — `tests/interop.rs`, vendored oracles). Every writer
direction cell opens. The `sips` cells are Apple ImageIO's own colour
pipeline on 4:2:0 (within 2 codes, mean ≈ 0.6; 4:0:0 and 4:4:4 exact);
ImageIO maps `irot` / `imir` — on the coded item or on an `iden` —
onto the Exif orientation it reports (probed through ImageIO itself,
`tests/common/imageio.swift`; 8 for a 90° `irot`, 2 for a horizontal
`imir`, 7 for both) and hands out the un-rotated pixels, so the
`irot` / `imir` / `iden` cells apply the reported orientation to its
render before comparing (a viewer honouring the orientation shows the
intended picture). ffmpeg's HEIF demuxer does not apply an `iden`'s
transforms and does not compose an `iovl` (it renders one of the
inputs); the other readers do. An overlay's sRGB canvas fill is
composed in the item's 8-bit YCbCr here and in RGB by the readers, so
the fill and the pixels blended over it differ by that colour's YCbCr
quantisation (≤ 3 codes); the layers match exactly. A collection's
images come out of `heif-convert` / `magick` as several files
("opens"); the primary renders exactly in ffmpeg. Features no
tool here produces — XMP items, gain maps (`avifgainmaputil` is a
converter, not a still-image encoder), 12-bit / 4:2:2 / lossless from
Apple ImageIO, AVC / L-HEVC items — are covered by this crate's own
writer round-trips (`tests/gainmap.rs`, `tests/avc_lhevc.rs`,
`tests/writer.rs`) and, for gain maps, the vendored oracle files.


## Production soak (r478; this machine: macOS 26.6 / Apple M4 Max, release build)

`examples/heifsoak` decodes and re-encodes every file it is given under
an `ExecutionContext` budget and records wall time (median of 3) and
peak RSS (a fresh child process per file) — `heifsoak --threads 1,4,8
--all-encodes docs/image/heif/device-samples docs/image/heif/conformance`
is the run below: the 81 files of the device-sample and conformance
sets (`docs/image/avif/` stages no files). A file without a decodable
primary (an image sequence) falls back to the contract `decode_all`;
a refusal is a row, never a panic.

| Budget | Decode, all 81 files | HEVC re-encode (defaults) | AV1 re-encode (q60 `fast`) | Peak RSS, max over files | Refused |
|---|---|---|---|---|---|
| 1 worker | 10.22 s | 38.44 s | 39.01 s | 59 MiB | 20 |
| 4 workers | 9.75 s | 21.06 s | 13.26 s | 66 MiB | 20 |
| 8 workers | 9.76 s | 17.73 s | 8.85 s | 76 MiB | 20 |

r488, the same run at 1 worker (`heifsoak --threads 1`, HEVC and
≤ 4 MP AV1 re-encodes): decode of all 81 files 7.16 s, peak RSS max
70 MiB (C041, a 50 KiB sequence whose every decoded frame `decode_all`
returns; 48 MiB for the largest still, a 3840×2160 single item), **13 refused** — the encrypted
files, which the soak gives no cipher. The table below is the r478
run.

The 20 refusals of that run are the documented ones: the 13 `cenc` / `cbcs` /
`cens` / `cbc1` encrypted files (r478: `ienc` was an unrecognised essential
property; since r485 they decrypt through a caller cipher), C044 (a `pred` item
whose base is inter-coded), `iff_hevc_single_item` /
`_main10` (the h265 crate's SPS parser refuses their VUI
`max_bytes_per_pic_denom` — a sibling ask), `iff_hevc_tile_multiple_items_tbas`
(`hvt1` tile items), `multilayer001` / `002` / `005` (L-HEVC
enhancement layers and a PPS the base decoder never activates; all
three decode since r485; multilayer002's non-IRAP `lhv1` items and the
`tbas` base item since r488). C034
was the 21st before this round: its `Exif` item has no `exif_tiff_header_offset`
word (the item is exactly the staged Exif blob, TIFF header first), and
the magic read as an offset refused the whole decode; `exif_payload`
now takes a body that starts at its TIFF header as the payload
(`tests/decode.rs` pins the blob against `C034.exf`).

Slowest ten decodes (1 worker, after; before → after where a number
moved; the sequences decode through `decode_all`, serially — every
sample depends on the previous one):

| File | Layout / frames | Decode 1 w | 4 w | 8 w | Peak RSS 1 → 8 w | Encode HEVC 1 / 4 / 8 w | Encode AV1 1 / 8 w |
|---|---|---|---|---|---|---|---|
| C027.heic | sequence, 16 inter frames | 2.145 s | 2.200 s | 2.210 s | 42 MiB | — | — |
| C028.heic | sequence, 16 inter frames | 2.079 s | 2.125 s | 2.141 s | 41 MiB | — | — |
| C041.heic | sequence, 9 frames (first non-displayed) | 1.021 s | 1.035 s | 1.032 s | 59 MiB | — | — |
| C031.heic | sequence + video track, 16 frames | 0.551 s | 0.559 s | 0.570 s | 34 MiB | — | — |
| iphone_13_pro_max.HEIC | 3024×4032 4:2:0, 48-tile grid + gain map | 0.439 s | 0.147 s | 0.097 s (0.067 s at 16) | 46 → 65 MiB | 3.63 / 1.07 / 0.60 s | 7.11 / 1.23 s |
| C032.heic | sequence + thumbnail track, 16 frames | 0.281 s | 0.282 s | 0.285 s | 22 MiB | — | — |
| C038.heic | sequence, 8 frames, infinite `elst` | 0.277 s | 0.279 s | 0.286 s | 21 MiB | — | — |
| C029.heic | sequence, 8 frames, edit list | 0.276 s | 0.280 s | 0.282 s | 21 MiB | — | — |
| C030.heic | sequence, 8 frames, edit list | 0.276 s | 0.280 s | 0.280 s | 21 MiB | — | — |
| C037.heic | sequence, 8 frames, `elst` repeat | 0.275 s | 0.280 s | 0.282 s | 21 MiB | — | — |

Slowest ten encodes (HEVC defaults; AV1 q60; AVC where the source is
`avc1` — `multilayer004` is the only one, 0.062 s):

| File | Layout | Encode HEVC 1 / 4 / 8 w (bytes) | Encode AV1 1 / 4 / 8 w (bytes) |
|---|---|---|---|
| IMG_5195.HEIC | 2566×3313 4:4:4 | 13.91 / 4.42 / 2.46 s (893 KiB) | 7.66 / 2.24 / 1.32 s (214 KiB) |
| MIAF003.heic | 2048×2048 4:4:4 | 5.18 / 1.95 / 1.38 s (60 KiB) | 1.53 / 0.55 / 0.36 s (10 KiB) |
| MIAF002.heic | 2048×2048 4:2:0 10-bit | 3.71 / 1.29 / 0.90 s (16 KiB) | 0.87 / 0.31 / 0.21 s (4 KiB) |
| iphone_13_pro_max.HEIC | 3024×4032 4:2:0 | 3.63 / 1.07 / 0.60 s (2198 KiB) | 7.11 / 2.09 / 1.23 s (740 KiB) |
| C007.heic | 2560×1440 4:2:0 | 1.07 / 1.11 / 1.12 s (590 KiB) | 1.73 / 0.63 / 0.43 s (172 KiB) |
| MIAF006.heic | 1920×1440 4:2:0 | 0.80 / 0.81 / 0.81 s (381 KiB) | 1.39 / 0.54 / 0.39 s (155 KiB) |
| C049.heic | 1920×1080 4:2:0 | 0.65 / 0.66 / 0.67 s (533 KiB) | 1.18 / 0.49 / 0.35 s (164 KiB) |
| C052.heic | 1280×720 4:2:0 + alpha | 0.48 / 0.49 / 0.49 s (150 KiB) | 0.60 / 0.22 / 0.15 s (44 KiB) |
| C006.heic | 1280×720 4:2:0 + alpha | 0.48 / 0.50 / 0.50 s (150 KiB) | 0.59 / 0.21 / 0.15 s (44 KiB) |
| C050.heic | 1280×960 4:2:0 | 0.41 / 0.43 / 0.41 s (525 KiB) | 0.72 / 0.31 / 0.20 s (156 KiB) |

What the numbers say about this crate: every path it owns honours the
budget — the 12 MP grid decodes 4.5× faster on 8 workers and keeps
scaling to 16 (the tiles are the parallel unit, the composition a
memcpy), the automatic grid spends the encode budget the same way
(3.6 → 0.6 s), the 4:4:4 / 10-bit pictures go to the HEVC quadtree
coder's wavefront (13.9 → 2.5 s), and AV1 items hand the budget to the
AV1 crate (7.1 → 1.2 s). Peak RSS is bounded by the output picture
plus one tile per worker (46 → 76 MiB over the whole set). The rows
that do not move are codec-internal: an inter-coded sequence decodes
sample after sample (C027: 134 ms per 1280×720 inter frame in the
h265 crate), and a single 8-bit 4:2:0 picture below 4 MP codes on the
historical HEVC coder, whose bytes are budget-independent by design
(C007: 1.07 s at any budget; `rd` / `tiles` / `ctb` select the
wavefront coder). No allocation churn, redundant copy or serial
section attributable to this crate was found in the profile of the
twenty slowest rows; the C034 refusal was the one defect.

## Production defaults (r464)

`oxideav convert in.png out.heic` with no flags — equally
`EncodeOptions::default()` / the `"heif"` encoder with no options —
writes:

* **HEVC Main / Main Still Picture, 4:2:0 8-bit, `qp` 18, CABAC intra
  with deblocking + SAO** (`DEFAULT_QP`, `HEVC_FILTERS_DEFAULT`) —
  the historical one-CU-per-CTB coder for 8-bit 4:2:0 (the fast one);
  a source deeper than 8 bits codes **Main 10** (16-bit PNG → 10-bit
  4:2:0; `depth=8|10|12` overrides, `coded_depth` is the rule) on the
  quadtree coder at its level-0 search (`rd=1|2` buys bytes for CPU,
  see below).
* **Full-range `nclx`** (BT.709 primaries, sRGB transfer, BT.601
  matrix — the MIAF default) in the `colr` and in the VUI
  (`range=limited` flips both), refined by the source's colour
  signal when it carries one (a frame `ColorSignal` record, else the
  stream's: BT.2020 / PQ / limited-range YCbCr sources are labelled
  as such; an RGB source's matrix is not taken — the encoder derives
  the YCbCr itself).
* **Automatic 512-px `grid` above 4 MP** (`GRID_AUTO_TILE` /
  `GRID_AUTO_MIN_PIXELS`; the tile the OS producer uses for a 12 MP
  picture): the codec's working set scales with a tile, not the
  picture (501 → 95 MiB for 12 MP), and the tiles are the parallel
  unit. `grid=none` forces a single item, `grid=N` a tile size.
* **Thumbnail off**, **4:2:0 for packed RGB sources** (`chroma=444`
  keeps 4:4:4 on AV1; lossy HEVC items are always 4:2:0; the lossless
  mode — `mode=pcm`, AV1 at quality 100 — keeps a full-range RGB
  source as an identity-matrix 4:4:4 item so `decode(encode(rgb)) ==
  rgb`; `range=limited` asks for the YCbCr conversion), **Exif / ICC
  carried when the caller supplies them** (`EncodeOptions::exif` /
  `icc_profile` — the framework frame has no side-channel for either:
  core carries palette / significant-bits / colour-signal / layer
  records only, so the PNG decoder's `iCCP` / `eXIf` cannot reach
  this encoder through `oxideav convert` today; a core ask).
* `.avif` → **AV1 quality 60, `fast`**, the same grid rule (reported
  as measured; the AV1 encoder is its own crate's work).

**Measured against the OS encoder** (Apple ImageIO through `sips -s
format heic`, default quality) on a 3024×4032 iPhone photograph (PNG
source, PSNR in 8-bit RGB / luma against it, rendered through
`heif-convert`):

| Encoder | bytes | RGB PSNR | Y PSNR | wall (8 threads) | CPU |
|---|---|---|---|---|---|
| sips (default) | 1 251 803 | 44.98 dB | 47.40 dB | 0.17 s | — |
| this crate, defaults (`qp` 18, filters, 512 grid) | 1 429 494 (+14 %) | 45.07 dB | 47.66 dB | 0.71 s | 5.1 s |
| `qp=19` | 1 319 243 (+5 %) | 44.61 dB | 47.12 dB | 0.9 s | 5 s |
| `qp=20` | 1 178 719 (−6 %) | 43.90 dB | 46.33 dB | 0.9 s | 5 s |
| `qp=19 rd=1` (quadtree + wavefront) | 1 191 453 (−5 %) | 45.07 dB | 47.35 dB | 4.7 s | 26 s |
| `qp=19 rd=2` | 1 183 626 (−5 %) | 45.12 dB | 47.42 dB | 6.7 s | 42 s |
| `qp=18 filters=off` | 1 414 377 (+13 %) | 44.91 dB | 47.58 dB | 0.7 s | 3.4 s |

`qp` 18 is the lowest QP of the fast coder that is at or above the
OS encoder's PSNR (RGB and luma); it costs +14 % bytes, one QP step
more lands −6 % bytes at −1.1 dB. The quadtree coder's mode decision
(`rd=1`) reaches the OS encoder's size at its PSNR for 5× the CPU —
it is one option away, not the default. On a smooth 4032×3024
wallpaper the same defaults write 117 KB where the OS encoder writes
361 KB (−0.4 dB): its default is a quality factor, not a QP. AV1 at
the `quality` dial on the same photograph (8 threads): 60 → 512 KB /
39.25 dB in 5.9 s, 70 → 693 KB / 40.67 dB, 80 → 936 KB / 42.36 dB,
88 → 1 282 KB / 44.28 dB (~13 s each).

## Encode budget (r464; r463 baseline)

`examples/heifencbench` (`cargo run --release --example heifencbench
-- --raw in.rgb --size WxH [--fmt rgb24|rgb48le] [--threads N|auto]
[--framework] …`), same machine as the decode table (Apple M4 Max, 16
cores, macOS 26.6, rustc 1.98.1, release). Source: the 3024×4032
iPhone photograph as packed RGB (8-bit) and RGB48 (the 10-bit rows:
a 16-bit source coded Main 10). **library** = `packed_to_planar_for`
+ `encode_still` (the conversion is 0.07 s / 54 MiB of every row);
**framework** = the registry `"heif"` encoder's `send_frame` (what
the CLI runs). Wall and CPU are the process's (`getrusage`), peak RSS
its `ru_maxrss`. Every row's FNV-1a moved with the thread budget for
no configuration.

| configuration | wall | CPU | peak RSS | bytes |
|---|---|---|---|---|
| 8-bit hevc intra (defaults) library t1 | 4.58 s | 4.58 s | 95 MiB | 1 429 494 |
| 8-bit hevc intra (defaults) library t4 | 1.27 s | 4.86 s | 135 MiB | = |
| 8-bit hevc intra (defaults) library t8 | 0.71 s | 5.08 s | 159 MiB | = |
| 8-bit hevc intra (defaults) framework t1 | 4.56 s | 4.56 s | 77 MiB | = |
| 8-bit hevc intra (defaults) framework t4 | 1.25 s | 4.79 s | 127 MiB | = |
| 8-bit hevc intra (defaults) framework t8 | 0.68 s | 4.92 s | 148 MiB | = |
| 8-bit hevc intra grid=none t1 (library / framework) | 4.45 / 4.39 s | 4.45 / 4.38 s | 501 / 504 MiB | 1 414 606 |
| 8-bit hevc intra grid=1024 t8 (library / framework) | 0.86 / 0.87 s | 4.90 / 4.96 s | 351 / 335 MiB | 1 422 653 |
| 8-bit hevc pcm t1 (library / framework) | 0.47 / 0.47 s | 0.47 / 0.47 s | 95 / 95 MiB | 18 981 202 |
| 8-bit hevc pcm t8 (library / framework) | 0.12 / 0.12 s | 0.49 / 0.49 s | 116 / 114 MiB | = |
| 10-bit hevc intra (defaults) library t1 | 16.2 s | 16.2 s | 173 MiB | 1 308 705 |
| 10-bit hevc intra (defaults) library t4 | 4.36 s | 17.1 s | 231 MiB | = |
| 10-bit hevc intra (defaults) library t8 | 2.32 s | 17.7 s | 272 MiB | = |
| 10-bit hevc intra (defaults) framework t1 / t4 / t8 | 16.7 / 4.41 / 2.33 s | 16.6 / 17.4 / 18.0 s | 140 / 185 / 222 MiB | 1 307 995 |
| 10-bit hevc intra grid=none t1 (library / framework) | 15.9 / 16.0 s | 15.9 / 16.0 s | 602 / 613 MiB | 1 290 413 / 1 290 172 |
| 10-bit hevc intra grid=1024 t8 (library / framework) | 2.99 / 2.96 s | 17.6 / 17.5 s | 477 / 448 MiB | 1 299 052 / 1 298 228 |
| 10-bit hevc pcm t1 / t8 (library) | 0.61 / 0.17 s | 0.61 / 0.63 s | 169 / 185 MiB | 23 699 842 |
| 8-bit av1 quality 60 (defaults) library t1 / t4 / t8 | 86.5 / 21.7 / 11.4 s | 86.5 / 86.4 / 89.7 s | 137 / 208 / 263 MiB | 512 724 |
| 8-bit av1 quality 60 (defaults) framework t8 | 11.6 s | 91.5 s | 227 MiB | = |
| 8-bit av1 grid=none t8 (library) | 62.3 s | 91.8 s | 1 576 MiB | 484 692 |
| 10-bit av1 quality 60 (defaults) t8 (library / framework) | 11.6 / 11.6 s | 90.5 / 90.8 s | 364 / 303 MiB | 523 554 / 523 527 |

The AV1 rows run the published oxideav-av1 0.1.19 (the standalone
build); the CLI below is the umbrella build on the av1 sibling's
current master, which is 3–8× faster on the same picture (37.6 then
10.7 s serial during the round) — the still encoder is that crate's
work this round. A
single-item 12 MP AV1 still is 1.6 GB of the codec's state and 62 s
on 8 threads; the automatic grid is what makes the AVIF default
usable (263 MiB, 11 s).

(The 10-bit framework bytes differ from the library's by design: the
direct packed → 10-bit conversion rounds the 10-bit result of the
H.273 matrix, the bench's library path rounds a 16-bit result to 10
bits — one code apart on a few samples, pinned within 1 in
`tests/encode_budget.rs`.)

**Through the CLI** (`oxideav convert photo.png out.heic`, built
from the umbrella root in release; `/usr/bin/time -l`, the PNG
decode included):

| command | r463 | r464 serial (`--opt threads=1`) | r464 default (the executor's budget) | r464 `--opt threads=8` |
|---|---|---|---|---|
| PNG → HEIC (12 MP) | 3.4 s / 627 MiB | 4.30 s / 148 MiB | 1.63 s / 239 MiB | 0.92 s / 199 MiB |
| HEIC → PNG | — | — | 0.17 s / 162 MiB | — |
| PNG → AVIF (12 MP, quality 60) | ≈90 s | 10.7 s / 157 MiB | 10.7 s / 157 MiB (serial: see below) | 1.85 s / 222 MiB |
| AVIF → PNG | — | — | 0.21 s / 219 MiB | — |

The r463 wall was the unfiltered `qp` 26 single-item encode; the
r464 serial number is the production default (filters on, `qp` 18,
48 tiles) and the memory is the point: **627 → 148 MiB serial, 239
MiB at the executor's default budget** (the 16-thread auto budget
holds more tiles in flight; 8 threads 199 MiB), against the ≤ 250
MiB target. (The AVIF wall is the av1 sibling's master on the day —
it moved twice during this round, 37.6 → 10.7 s serial; the bytes
are identical for every budget on each build.) The `.heic` job goes through the pipeline executor,
which hands the encoder `ExecutionContext::auto`; the `.avif` job
carries an implied `codec=av1` option and runs through
`oxideav-cli-convert`'s frame tap, which builds the encoder without
an execution context — so AVIF is serial unless `--opt threads=N`
is given (a cli-convert ask; the encoder side is ready: the `--opt
threads=8` file is byte-identical to the serial one).

**Where the time and memory go** (12 MP 8-bit HEVC, defaults,
serial, library path): packed RGB → 4:2:0 conversion 0.07 s, +18
MiB (the coding picture; the packed source is 35 MiB); grid cut +
pad: one 512×512 tile at a time, cut straight from the picture with
edge replication (0.4 MiB; no padded canvas); the HEVC encoder 4.4 s
of the 4.6 s and ~40 MiB of working set per instance (the historical
coder's per-picture state; one instance per worker, which is the
t1 → t8 RSS growth: 95 → 159 MiB); the writer: the coded tiles
(1.4 MB) + the `ftyp` / `meta` bytes, streamed into one output
buffer — no assembled `mdat` copy. Single-item (`grid=none`) is the
same encoder over the whole 12 MP picture: 501 MiB, all of it the
codec's state. 10-bit sources run the quadtree coder (3.6× the CPU
at level 0; ~150 MiB per instance), AV1 its tile search (the
sibling crate's cost; the rows above).

What changed on this side (r464): coding pictures are moved into
the codecs instead of cloned (`encode_still_owned`, the alpha plane
split off without a copy), padding / thumbnail / alpha cuts
allocate only when they change something, packed RGB(A) converts
straight into the coding layout row pair by row pair
(`packed_to_planar_for` — the r463 path built a full-resolution
4:4:4 16-bit intermediate then converted again: 36 + 108 + 18 MiB
for 12 MP), the writer streams `mdat` from the item bodies
(`HeifWriter::write_to`), the muxer validates a still packet with
the borrowing parser, and the thread budget reaches the grid tiles
(independent jobs, handed to the writer in order as they complete —
the side buffer holds only out-of-order completions), the HEVC
wavefront / tile fan-out (`wpp` is always on when the quadtree coder
runs without tiles, so the bytes never depend on the budget) and the
AV1 tile search (over a layout derived from the picture size for
`AV1_TILE_LAYOUT_THREADS` workers — likewise budget-independent).

## Encode side on the thread budget (r487)

`examples/heifencbench` (`--alpha`, `--tiling tili`, `--frames N` are
new), Apple M4 Max, release build, median of 5 (3 for the sequences),
other builds running on the machine. Source: the 3024×4032 device
photograph as packed RGB (the alpha plane of `--alpha` is a ramp with
a transparent disc), production defaults (HEVC `intra` QP 18, the
automatic 48-tile grid); **library** = planar conversion, then
`encode_still(&frame)`; **framework** = the registry `"heif"`
encoder's `send_frame` over the packed frame. Wall / peak RSS; every
row's bytes are the same at 1 and 8 workers.

| 12 MP still | before | after |
|---|---|---|
| RGB, library, 1 worker | 3.75 s / 83 MiB | 3.67 s / 68 MiB |
| RGB, library, 8 workers | 0.638 s / 145 MiB | 0.635 s / 117 MiB |
| RGB, framework, 1 / 8 workers | 3.73 s / 101 MiB, 0.628 s / 151 MiB | 3.76 s / 101 MiB, 0.607 s / 154 MiB |
| RGB, `tili` carrier, library, 8 workers | 0.633 s / 142 MiB | 0.638 s / 115 MiB |
| RGBA, library, 1 worker | 6.57 s / 347 MiB | 6.57 s / 119 MiB |
| RGBA, library, 8 workers | 3.47 s / 373 MiB | 1.12 s / 159 MiB |
| RGBA, framework, 8 workers | 3.46 s / 495 MiB | 1.06 s / 249 MiB |
| RGB lossless (`pcm`), library, 1 / 8 workers | 0.357 / 0.102 s, 95 / 114 MiB | 0.269 / 0.092 s, 77 / 97 MiB |
| RGB lossless, framework (identity 4:4:4), 8 workers | 0.132 s / 262 MiB | 0.075 s / 254 MiB |

| sequence (`encode_all`) | before | after |
|---|---|---|
| 16 × 1920×1080 HEVC, 1 worker | 8.40 s / 197 MiB | 8.33 s / 149 MiB |
| 16 × 1920×1080 HEVC, 4 workers | 8.39 s | 2.34 s / 324 MiB |
| 16 × 1920×1080 HEVC, 8 workers | 8.39 s / 195 MiB | 1.39 s / 514 MiB |
| 8 × 1280×720 HEVC + alpha track, 8 workers | 3.70 s / 81 MiB | 0.62 s / 224 MiB |

What was in this crate:

* **Auxiliary planes**: the alpha plane of a tiled picture was one
  12 MP item — a whole-picture codec instance (the 347 MiB) that took
  none of the budget. It is tiled like its master (a hidden `grid`
  with the `auxC`, or a `tili` item under that carrier), so an RGBA
  still scales like an RGB one; the readers that rendered the single
  item's alpha render the grid's, the OS reader sample-exact.
* **Sequences**: the samples were coded one after the other. They are
  parallel jobs now (prepare + code, one picture in flight per
  worker, at most 2²⁴ pixels in flight by default (a
  caller's choice — next section) — the resident set grows by a
  picture of codec state per worker, which is the 514 MiB); an AVC
  sequence is one bitstream and stays serial.
* **Packed conversion**: bands of rows on the budget (a tenth of the
  8-worker lossy wall, more than half of the lossless one before).
* **Tile cutting**: `encode_still(&frame)` and the contract's
  `encode(&image)` copied the picture before cutting it; a picture
  already in its coding layout is cut where it is (−15 to −28 MiB).
* Box assembly, tile cutting and padding together are 0.2 % of the
  serial profile; nothing was left to take there.

What is the codecs' (`sample` profile of the serial 12 MP HEVC
encode, 2 297 samples; this crate 0.2 %, the conversion 2 % of the
wall on top):

* 30.6 % of the encode is the allocator and `bzero` under
  oxideav-h265's intra path — per-block buffers allocated and freed in
  `intra_pred::predict_angular` (4.7 %), `encoder::intra::
  search_best_mode` (4.6 %), `intra_pred::substitute_reference_samples`
  (4.5 %), `intra_predict_with_substitution` (4.3 %), `intra_predict`
  (3.4 %), `encoder::intra::forward_transform_bd` (3.1 %),
  `filter_reference_samples` (1.3 %);
* own time: `predict_angular` 15.1 %, the SAO search
  `encoder::loopfilter::edge_candidate` 9.7 % + `eval_component` 2.8 %,
  `substitute_reference_samples` 7.3 %, `encode_residual_coding`
  4.7 %, `forward_dct_1d` 3.5 %, `sao_ctb_core` 3.4 %;
* the 8-bit 4:2:0 coder holds ~40 bytes of state per picture pixel and
  ignores its `ExecutionContext`: a single-item 12 MP picture is
  ~500 MiB and serial, a 1080p sample ~58 MiB per worker — the grid
  and the bound on pictures in flight are this crate's answer to both.

**Decode** (`heifbench --no-encode --framework`, the 12 MP device
still, unchanged this round): 0.44 s / 46 MiB contract, 49 MiB through
the registry at 1 worker; 0.078 s / 62 and 66 MiB at 8. Of the 46 MiB,
36 are the grid canvas and its rotated copy (18 MiB each) — composing
the tiles straight into the rotated canvas would take the peak to
about 28 MiB and is the next step on that side. The registry's extra
3 MiB is the still packet: `Packet::data` is an owned `Vec<u8>`, so
every still packet is a copy of the file (the `"heif"` decoder's
packet is the file with its `pitm` naming the item) — one copy for a
still, *n* for a burst of *n* items. Nothing within the current core
API removes it without making packets depend on one another; the ask
is a shared packet payload in oxideav-core (`Packet::data` as a
cheaply clonable byte buffer — reference-counted bytes with a range —
or a `Demuxer` hook returning borrowed payloads), after which the
demuxer hands out its own buffer.

## Collections, tile items and alpha on the decode side (r489)

Apple M4 Max, release build against the published codec crates,
fourteen other builds running on the machine: times are medians (5 – 15
runs, before / after interleaved three times, the range of the three
medians given), peak RSS is a fresh process. Output digests are the
same before and after and at every thread budget.

| What | Before | After |
|---|---|---|
| `grid` of 4 096 `hvt1` tile items over one 2048×2048 picture (`heifscale --tile-items 2048 64`; the picture alone: 163 – 227 ms) | 1 101 – 1 655 ms | 181 – 233 ms |
| … 256 tile items (`--tile-items 2048 16`; the picture alone: 176 – 256 ms) | 207 – 275 ms | 175 – 276 ms |
| `decode_all` of a 2048×2048 picture with 64 tile items — 66 entries: the grid, the picture, each tile item (`--tile-items 2048 8`) | 9.8 – 11.2 s | 0.30 – 0.32 s |
| 12 MP still with a 12 MP alpha plane (4032×3024, both tiled, `heifbench --no-encode --runs 15`), 1 worker | 0.48 – 0.53 s, 107 – 108 MiB | 0.48 – 0.59 s, 43 – 44 MiB |
| … 8 workers | 0.071 – 0.074 s, 125 – 129 MiB | 0.072 – 0.077 s, 60 – 65 MiB |
| `decode_all` of a burst of 1 024 single-item 64×64 pictures (`heifscale --decode 1024`), 1 worker | 110 – 112 ms | 112 – 113 ms |
| … 8 workers | 111 – 134 ms | 24 – 47 ms |
| … 4 096 pictures, 8 workers (1 worker: 558 – 736 ms both) | 575 – 684 ms | 87 – 94 ms |

* **Tile items** (`hvt1`, B.2.5): every tile item of a picture took a
  copy of the whole decoded picture out of the session cache before
  its region was cut, and rebuilt the picture's item node — whose
  reference walks see every tile item pointing at it — once per tile:
  quadratic in the tile items, 4 096 × 6 MiB of copies. A tile is now
  cut out of the cached planes and the node is built once, for the
  decode.
  Shown as entries of a collection (`decode_all`: the grid, the
  picture, every tile item as a picture of its own) the tile items
  used to decode their picture once each; the item decodes of one
  `decode_all` now share a `decode::TilePictures` store
  (`ItemDecoder::with_tile_pictures` for callers decoding items one by
  one), so the picture is decoded once for all of them — see the
  `decode_all` row. The store holds each such picture until the
  `decode_all` call returns (one picture more in memory than the
  frames being returned); a caller that would rather decode per item
  and hold nothing calls `decode_item` without a store.
* **Alpha attachment**: `attach_alpha` copied the alpha plane four
  times (as a luma frame, through the same-size resize, the same-depth
  rescale and into the output) and the master's planes once. The
  decode path now moves both (`compose::attach_alpha_owned`): the
  auxiliary's plane becomes the master's alpha plane when size and
  depth agree, and the borrowed path only runs when it has to resize
  or rescale. Items and alpha tracks alike; same frames (unit-pinned
  against the borrowed function on every layout).
* **Collections on the thread budget**: `decode_all` / `decode_all_partial`
  decoded the entries of a collection one after the other whatever the
  budget, which a burst of single-item pictures cannot spend inside a
  picture. Under `DecodeOptions::with_threads(Some(n))` the entries now
  decode as ordered parallel jobs — `min(n, entries)` workers, each
  entry with `n / workers` threads of its own — and come back in the
  serial order with the serial frames, skipped list and error
  (`tests/api.rs`: 1 / 2 / 3 / 8 / 64 threads). The default stays
  serial; with a budget the pictures in flight are one per worker, so
  the working set of the decode (not the frames returned, which are
  all held either way) grows with the workers — `with_threads(None)`
  is the memory-constrained setting.

## Memory on the decode side, the registry path and sequences (r488)

Apple M4 Max, release build against the published codec crates, other
builds running on the machine; times are medians (15 decodes, single
encodes), peak RSS is a fresh process per row. The output digest /
file bytes of every row are the same before and after, and the same
at every thread budget.

**A rotated grid is composed once.** The rotations and mirrors that
lead the transformative chain of a `grid` item — or of a `tili` tiled
item, in-file or external tiles — belong to the canvas now
(`GridCanvas::with_reorientation`): every tile is written straight to
the place the chain gives it, so the unrotated picture never exists.
The chain reduces to one of the eight orientations; it is folded
whenever the composed picture goes through it without a change of
layout (4:4:4 and monochrome always, 4:2:0 at even sizes) and applied
one operation at a time otherwise — the same bytes either way, pinned
for 157 chains × 8 layouts / tile sizes / trims in
`compose::tests::oriented_grid_is_the_grid_then_the_chain`, by the
composition fuzz target's oracle, and end to end over written files
(`tests/oriented_canvas.rs`: both carriers, alpha, sizes on and off the
chroma grid, 1 and 4 workers). Under a
thread budget the workers turn their own tiles, so the collecting
thread still only copies rows. An `irot` of angle 0 no longer copies
the picture.

| decode (`heifbench --no-encode --framework`) | before | after |
|---|---|---|
| 12 MP device still (3024×4032, 48-tile grid + `irot`), contract, 1 worker | 0.51 s / 49 MiB | 0.51 s / 32 MiB |
| same, 8 workers | 0.095 s / 69 MiB | 0.090 s / 50 MiB |
| same, registry `"heif"` decoder, 1 / 8 workers | 52 / 71 MiB | 34 / 53 MiB |
| 8.5 MP device still (2566×3313, odd height → 4:4:4, `irot` 0), contract, 1 worker | 0.306 s / 60 MiB | 0.295 s / 35 MiB |
| same, 8 workers | 0.054 s / 77 MiB | 0.051 s / 55 MiB |
| same, registry decoder, 1 / 8 workers | 60 / 78 MiB | 35 / 54 MiB |

Of the 32 MiB that remain for the 12 MP still, 18 are the picture
itself and 2 the file; the rest is the tile in flight and its codec.

**The registry path's own copies** (within the released core API):

* the `"heif"` decoder kept the decoded image for
  `HeifCodec::last_image` *and* copied its planes into the frame it
  returned. The registry factory — whose callers hold a `dyn Decoder`
  and cannot ask for that image — now builds the decoder with
  `with_last_image(false)`: the planes move into the frame (the rows
  above; before the grid change the copy hid under the rotation peak);
* the `"heif"` encoder copied every frame it was sent: a packed RGB
  frame once (to learn its layout — the conversion then read the
  frame's own rows anyway), a planar frame once more than the contract
  path. Packed frames are converted from the frame's rows alone, and a
  planar YCbCr frame already in its coding layout is cut into tiles
  where it lies (`PlanesRef::from_parts` over the frame's planes).

| 12 MP still through the registry encoder (`heifencbench --framework`) | before | after |
|---|---|---|
| packed RGB, 1 / 8 workers | 4.47 s / 109 MiB, 0.74 s / 157 MiB | 4.65 s / 74 MiB, 0.77 s / 122 MiB |
| planar 4:2:0 (`--fmt yuv420p`), 1 / 8 workers | 4.56 s / 85 MiB, 0.71 s / 123 MiB | 4.67 s / 50 MiB, 0.69 s / 96 MiB |

What is left on that path is the still packet on the decode side —
`Packet::data` is an owned `Vec<u8>`, so a still packet is a copy of
the file, *n* copies for a burst of *n* items — which needs a shared
packet payload in oxideav-core (the r487 ask stands).

**Sequences: the pictures in flight are bounded by pixels, not by the
budget.** Each worker of `encode_all` holds one picture of codec
state — about 50 MiB for a 1080p HEVC picture, the codec's — so the
resident set rose with the worker count (the r487 table: 195 → 514
MiB). `EncodeOptions::sequence_pixels_in_flight`
(`with_sequence_pixels_in_flight`) bounds the pixels the workers hold
at once. The default, `SEQUENCE_PIXELS_IN_FLIGHT`, stays 2²⁴ (eight
1080p pictures): a caller who grants workers gets their wall time. A
memory-constrained caller passes 2²² — two 1080p pictures, four 720p
ones, one picture above 4 MP — and the sequence encode stays near its
serial resident set whatever the budget, at about three times the
wall time on eight workers (the "2²²" column below). The file is
the same for every bound (`tests/encode_budget.rs`).

| 16 × 1920×1080 HEVC (`heifencbench --frames 16`; the 16 source frames are 95 MiB of every row) | before | `--in-flight` 2²² | `--in-flight` 2²³ / 2²⁴ (the default) |
|---|---|---|---|
| 1 worker | 9.9 s / 177 MiB | 11.2 s / 181 MiB | — |
| 2 workers | 6.19 s / 232 MiB | 6.20 s / 228 MiB | — |
| 4 workers | 3.10 s / 331 MiB | 6.08 s / 222 MiB | — |
| 8 workers | 1.90 s / 503 MiB | 6.55 s / 229 MiB | 3.60 s / 330 MiB, 2.15 s / 521 MiB |
| 8 × 1280×720 HEVC + alpha track, 8 workers | 0.70 s / 236 MiB | 1.24 s / 156 MiB | 0.69 s / 247 MiB (2²⁴) |

The bound trades wall time for memory one for one, because the HEVC
coder these pictures take neither shrinks its per-picture state nor
spends the idle part of the budget inside a picture (it ignores its
`ExecutionContext`): both are asks on oxideav-h265, and the default
moves back up when either lands.

## Container scaling and the 12 MP transform pass (r486)

`examples/heifscale` (`cargo run --release --example heifscale --
[--runs N] [--decode] [items ...]`) times every container-side step on
files built from one 64×64 HEVC tile — a `grid` of *n* tiles and a
`burst` of *n* displayable items each with an Exif item — with the
codecs out of the picture: `write` (`HeifWriter::write_to_vec`, MIAF
brand probe included), `parse`, `info`, `graph`
(`build_primary_graph`), `check` (`miaf::check`), `items` (typed
properties + data of every item), the demuxer (`open`, then every
`packet`) and `remux` (`HeifWriter::from_files` + write). Apple M4 Max,
release build, median of 5 (other builds running on the machine: read
the ratios, not the last digit); milliseconds.

Before (r485 code; `demux` = open + packets):

| shape | items | write | parse | info | graph | check | items | demux | remux |
|---|---|---|---|---|---|---|---|---|---|
| grid | 1 025 | 7.8 | 0.065 | 0.89 | 0.77 | 1.6 | 0.70 | 9.3 | 10.3 |
| burst | 2 048 | 13.3 | 0.13 | 0.69 | 0.003 | 2.9 | 1.5 | 11.3 | 0.16 |
| grid | 4 097 | 87 | 0.29 | 11.3 | 10.9 | 20.6 | 8.5 | 147 | 102 |
| burst | 8 192 | 181 | 0.58 | 9.4 | 0.018 | 39.3 | 21.2 | 184 | 0.58 |
| grid | 16 385 | 1 175 | 1.2 | 160 | 153 | 281 | 119 | 2 408 | 1 424 |
| burst | 32 768 | 2 830 | 2.4 | 146 | 0.062 | 642 | 332 | 3 399 | 2.5 |

After:

| shape | items | file | write | parse | info | graph | check | items | open | packets (n) | remux |
|---|---|---|---|---|---|---|---|---|---|---|---|
| grid | 1 025 | 431 KiB | 5.3 | 0.066 | 0.65 | 0.53 | 1.1 | 0.48 | 1.9 | 5.9 (1 025) | 5.7 |
| burst | 2 048 | 502 KiB | 3.5 | 0.14 | 0.40 | 0.001 | 0.53 | 0.41 | 1.1 | 7.0 (1 024) | 0.36 |
| grid | 4 097 | 1 724 KiB | 21.6 | 0.27 | 3.2 | 2.4 | 4.4 | 1.4 | 9.9 | 121 (4 097) | 28.1 |
| burst | 8 192 | 2 008 KiB | 13.8 | 0.55 | 1.5 | 0.001 | 2.3 | 2.1 | 4.6 | 122 (4 096) | 1.4 |
| grid | 16 385 | 6 896 KiB | 120 | 1.2 | 15.8 | 10.5 | 22.5 | 6.5 | 34.7 | 1 763 (16 385) | 117 |
| burst | 32 768 | 8 032 KiB | 57.5 | 2.2 | 6.1 | 0.001 | 9.4 | 7.8 | 19.5 | 2 095 (16 384) | 5.3 |
| grid | 65 026 | 27 369 KiB | 451 | 5.6 | 63.8 | 45.5 | 90.3 | 28.1 | 175 | 29 005 (65 026) | 515 |
| burst | 130 000 | 32 754 KiB | 280 | 11.2 | 27.9 | 0.001 | 47.5 | 36.9 | 91.8 | 33 827 (65 000) | 25.0 |

Every step but `packets` now grows with the file, not its square
(16 385-tile grid: write 1 175 → 120 ms, `info` 160 → 16 ms, graph
153 → 10.5 ms, `check` 281 → 22.5 ms, re-mux 1 424 → 117 ms;
32 768-item burst: write 2 830 → 57.5 ms, `check` 642 → 9.4 ms, the
per-item walk 332 → 7.8 ms). What changed:

* **`Meta` lookups** (`item`, `location`, `properties_of` /
  `associations_of`, `references_from` / `references_to`,
  `groups_containing`, `display_order`) walked their vector on every
  call — a per-item loop was quadratic. A tree of 64 records or more
  now builds id → position tables on its first lookup (one pass; they
  hold positions only, every record is read from the tree and an
  entry is used only when the record at its position still carries
  the id, in constant time). Pushes and removals fall back to the
  walk; `Meta::reindex` rebuilds after ids are rewritten in place.
* **`HeifWriter`**: the `dimg` / `auxl` closures behind the `mdat`
  order and the brand probe, the thumbnail test of every item and the
  reference validation were item × reference scans; they are one pass
  over the references and set lookups.
* Found on the way: a reference box of more than 65 535 targets (a
  256 × 256 grid) and an item of more than 65 535 extents wrapped
  their 16-bit counts into a corrupt file; both are typed refusals.

`packets` is what is left: a still packet is the whole file with its
`pitm` naming the item (the `"heif"` decoder's packet format), so a
file of *n* displayable items costs *n* file copies to pull — 7 ms for
1 024 items of a 0.5 MiB file, 2.1 s for 16 384 of an 8 MiB one. Real
bursts hold a handful of pictures; making it cost what the item holds
needs packets that share the file bytes (a core `Packet` ask).

**12 MP device still** (`examples/heifbench --no-encode --runs 11`, the
4032×3024 iPhone 13 Pro Max sample: 48-tile grid + `irot`, the same
loaded machine, before / after interleaved three times): the
container's share of the 8-worker decode was the `irot` pass — one
sample at a time through the generic accessors, 4 % of the serial
decode (18 ms) but a fifth of the parallel one. The rotation now
fills its output in bands of 32 rows (every source row read once per
band, in memory order; byte-identical, pinned against the per-sample
definition on every layout) and, for planes above 2¹⁸ samples, on the
item decoder's thread budget:

| workers | before | after | peak RSS | output FNV-1a |
|---|---|---|---|---|
| 1 | 0.515 – 0.553 s | 0.535 – 0.538 s (the rotation itself 18 → 10.5 ms) | 49 → 49 MiB | `a4821e866a3cf176` both |
| 8 | 0.111 – 0.127 s | 0.091 – 0.094 s | 68 → 65 MiB | `a4821e866a3cf176` both |

At 8 workers the main thread now spends 95 % of the decode waiting
for tiles and 1.3 % placing them; the rest is the HEVC decoder's.

**Both paths, after** (`heifbench --no-encode --framework --runs 7`;
the registry path = the demuxer's still packet through the registry's
`"heif"` decoder under the same budget; `heifencbench --synth
4032x3024 --codec hevc [--framework]` for the encode — production
defaults, QP 18, the automatic 48-tile grid; the framework encode
takes the packed RGB frame, the library one its planar conversion):

| 12 MP | contract / direct | registry path | bytes |
|---|---|---|---|
| decode, device HEIC (grid + `irot`), 1 worker | 0.454 s / 46 MiB | 0.454 s / 49 MiB | digest `a4821e866a3cf176` both |
| decode, 8 workers | 0.081 s / 64 MiB | 0.081 s / 66 – 72 MiB | same |
| decode, `IMG_5195.HEIC` (8.5 MP 4:4:4 grid), 1 / 8 workers | 0.255 / 0.051 s, 57 / 76 MiB | 0.256 / 0.050 s, 58 / 77 MiB | digest `6c244757ef48bded` both |
| encode HEVC, 1 worker | 6.13 s / 88 MiB | 5.29 s / 106 MiB | 85 114 B, identical |
| encode HEVC, 8 workers | 0.76 – 0.86 s / 128 – 136 MiB | 0.84 – 1.06 s / 142 – 154 MiB | identical to 1 worker |

The registry path costs what the contract path costs: its one extra
copy of the decoded planes (the decoder keeps the image for
`last_image`) was measured by moving the planes instead — 0.083 –
0.088 s both ways at 8 workers, the same peak RSS (the peak is inside
the tile decodes) — and left alone. Sequences and plain grids are the
codec's time (`heifsoak --no-encode`, 1 → 8 workers): C027 (16 inter
frames, 720p) 0.212 → 0.208 s / 43 MiB; C031 0.561 → 0.568 s / 34 MiB;
C041 0.093 s / 59 MiB; C007 (2560×1440 grid) 0.146 → 0.053 s,
16 → 35 MiB; MIAF002 (2048² 10-bit) 0.032 s / 28 MiB.

## Decode performance (r463; baseline r462)

`examples/heifbench` (`cargo run --release --example heifbench --
[--threads N|auto] <files>`), reference machine: Apple M4 Max (16
cores), macOS 26.6, rustc 1.98.1, release build, medians of 5 runs. The
three inputs are the matrix run's 4032×3024 (12 MP) files: Apple
ImageIO's 512-px `grid` HEIC (48 tiles + `grid`), `heif-enc` x265's
single-item HEIC and `heif-enc` aom's single-item AVIF, all 8-bit 4:2:0
of the same synthetic picture. Decode = `HeifFile::parse` +
`decode_primary` (direct factories) under an `ExecutionContext` of the
given thread budget; peak RSS = maximum resident set size of a fresh
process decoding once. The output FNV-1a is the byte-identity gate: it
did not move between r462 and any r463 configuration.

| File | r462 decode / RSS | r463 serial | 2 threads | 4 threads | 8 threads | 16 threads |
|---|---|---|---|---|---|---|
| Apple grid HEIC (49 items) | 0.330 s / 89 MiB | 0.326 s / 52 MiB | 0.180 s / 61 MiB | 0.100 s / 69 MiB | 0.058 s / 88 MiB | 0.063 s / 130 MiB |
| single-item HEIC | 0.294 s / 290 MiB | 0.298 s / 290 MiB | — | — | — | — |
| single-item AVIF | 0.778 s / 229 MiB | 0.709 s / 226 MiB | — | — | — | — |

Decode, phase 1 (r463, container side): grid / `tili` / `cexg` tiles
decode as independent jobs on up to `effective_workers` threads (codec
instances made on the workers, each serial) and are written straight
into an output-size canvas as they complete; reconstructions move out
of the codec's planes when they are tight, an untransformed item is
not copied, and coded items are cached only while another use in the
graph follows. The serial grid decode holds the canvas plus one tile
(89 → 52 MiB); the single-item cases are the codecs' own work and
buffers (a 12 MP HEVC still decodes in 0.30 s with a 290 MiB peak
inside oxideav-h265, AVIF 0.71 s / 226 MiB inside oxideav-av1) — the
container adds no copies any more. Handing a single still's codec the
thread budget measured slower (HEVC 0.30 → 0.34 s), so the budget is
spent on independent items only.

## Constructing the crate's types

Every public record (typed properties, `meta` records, codec
configurations, descriptors, `EncodeOptions`, …) is
`#[non_exhaustive]`: build it with `Type::new(<every field, in
declaration order>)` — or `Default` where one exists — then read /
assign its public fields; the option records `EncodeOptions`,
`HeifEncoderOptions` and `GainMapSpec` also take `with_<field>`
setters (`EncodeOptions::default().with_qp(20).with_threads(Some(8))`).
The enums that grow with the standard (`Property`, `Colr`,
`HeifError`, `StillCodec`, `MiafProfile`, …) are `#[non_exhaustive]`
too: match them with a `_` arm. `Chroma`, `HeifFrame` / `Plane` /
`HeifPixelFormat`, `CropRect` and `Rational` stay plain (closed by the
standard, or the fundamental sample model). `HeifPlane` is the
deprecated alias of `Plane`; the interleaved 16-bit picture
`rgb::to_rgb` returns is `RgbImage16` (the contract's 8-bit
`RgbImage` / `RgbaImage` live at the root).

## Where the pieces came from

The crate consolidates this workspace's earlier clean-room HEIF
machinery, rewritten on one model:

* `crates/oxideav-avif/src/{box_parser,meta,parser,derived,grid,
  overlay,transform,alpha,avis}.rs` — the box walker shape, the raw
  `iloc` / `ipma` / `infe` version handling, the construction-method-2
  resolver, the per-pixel §6.9.1 overlay semantics and the 4:4:4
  promotion idea, the `stbl` expansion.
* `crates/oxideav-mov/src/{bmff_meta,iprp,derived,heif_write,styp}.rs`
  — the typed `clli` / `mdcv` / `cclv` / `amve` / `lsel` layouts (both
  plain and FullBox-prefixed shapes are accepted), the grid / overlay
  descriptor parsers, the two-pass `iloc` / `mdat` writer layout and
  the `styp` reading.

Everything was re-derived against the staged ISO/IEC 23008-12 (2017 +
2025), ISO/IEC 23000-22 (2025), ISO/IEC 14496-12 (2015) and H.273
texts. **The AVIF profile (AV1-specific `should`-audits, gain maps,
progressive / layered items) lives in `oxideav-avif`; migrating that
crate onto this container is a follow-up.**

## License

MIT — see [LICENSE](./LICENSE).
