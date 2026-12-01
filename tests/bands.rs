//! The band-by-band decode (`decode_bands_with`, `decode_item_bands`):
//! the bands, one after another, are byte for byte the whole-picture
//! decode — for the grids that are decoded a tile row at a time and
//! for every shape that falls back to one band — at every thread
//! budget; the limits apply; a sink error stops the decode.
#![cfg(feature = "registry")]

use oxideav_heif::decode::{ItemDecoder, decode_primary, decode_primary_bands};
use oxideav_heif::encode::{EncodeOptions, StillCodec, encode_still};
use oxideav_heif::image::Chroma;
use oxideav_heif::props::{Clap, CropRect, Imir, Irot, Property};
use oxideav_heif::{DecodeOptions, HeifError, HeifFile, HeifFrame, HeifPixelFormat, Plane};

fn picture(w: u32, h: u32, chroma: Chroma, depth: u8, alpha: bool) -> HeifFrame {
    let fmt = HeifPixelFormat::new(chroma, depth, alpha).unwrap();
    let mut f = HeifFrame::zeroed(w, h, fmt).unwrap();
    let max = u32::from(fmt.max_value());
    let mut state = 0x2545_F491u32;
    for p in 0..fmt.plane_count() {
        let (pw, ph) = f.plane_dims(p);
        for y in 0..ph {
            for x in 0..pw {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let v = (x * 3 + y * 5 + p as u32 * 40 + (state >> 28)) % (max + 1);
                f.set_sample(p, x, y, v as u16);
            }
        }
    }
    f
}

/// Stack bands into planes: the rows of each band's planes appended.
#[derive(Default)]
struct Stack {
    planes: Vec<Vec<u8>>,
    rows: u32,
    bands: Vec<(u32, u32)>,
}

impl Stack {
    fn push(&mut self, y: u32, planes: &[Plane], height: u32) {
        assert_eq!(y, self.rows, "bands arrive top to bottom, without gaps");
        if self.planes.is_empty() {
            self.planes = vec![Vec::new(); planes.len()];
        }
        assert_eq!(planes.len(), self.planes.len(), "one layout for every band");
        for (to, from) in self.planes.iter_mut().zip(planes) {
            to.extend_from_slice(&from.data);
        }
        self.rows += height;
        self.bands.push((y, height));
    }
}

fn assert_bands_are_the_picture(name: &str, bytes: &[u8], expect_banded: bool) {
    for threads in [1usize, 2, 5] {
        let opts = DecodeOptions::default().with_threads(Some(threads));
        let whole = oxideav_heif::decode_with(bytes, &opts).unwrap();
        let mut stack = Stack::default();
        let mut formats = Vec::new();
        let how = oxideav_heif::decode_bands_with(bytes, &opts, |y, band| {
            assert_eq!(band.width(), whole.width(), "{name}: bands are full width");
            assert_eq!(band.color, whole.color, "{name}: bands carry the colour");
            formats.push(band.format());
            stack.push(y, &band.planes, band.height());
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{name} at {threads} threads: {e}"));
        assert_eq!((how.width, how.height), (whole.width(), whole.height()));
        assert_eq!(how.is_banded(), expect_banded, "{name}: {how:?}");
        assert_eq!(how.bands as usize, stack.bands.len());
        assert_eq!(stack.rows, whole.height(), "{name}: every row delivered");
        assert!(formats.iter().all(|f| *f == whole.format()), "{name}");
        assert_eq!(stack.planes.len(), whole.planes.len());
        for (p, (got, want)) in stack.planes.iter().zip(&whole.planes).enumerate() {
            assert!(
                got == &want.data,
                "{name} at {threads} threads: plane {p} of the bands is not the picture's"
            );
        }
        if expect_banded {
            assert!(
                stack.bands.iter().all(|(_, h)| *h <= how.band_rows),
                "{name}: a band taller than announced"
            );
            assert!(how.band_rows < whole.height());
        }
    }
}

#[test]
fn grids_arrive_a_tile_row_at_a_time() {
    for (codec, cname) in [(StillCodec::Hevc, "hevc"), (StillCodec::Av1, "av1")] {
        for (w, h, chroma, depth, tile) in [
            (192u32, 128u32, Chroma::Yuv420, 8u8, 64u32),
            // The last row and column of tiles are cut by the canvas.
            (200, 150, Chroma::Yuv420, 8, 64),
            (130, 258, Chroma::Yuv420, 8, 64),
            (192, 130, Chroma::Yuv444, 8, 64),
            (192, 128, Chroma::Yuv420, 10, 64),
            (128, 192, Chroma::Mono, 8, 64),
        ] {
            if codec == StillCodec::Hevc && chroma == Chroma::Yuv444 {
                // The HEVC still encoder codes 4:2:0.
                continue;
            }
            let name = format!("{cname} {w}x{h} {chroma:?} {depth}-bit, tiles of {tile}");
            let opts = EncodeOptions::default()
                .with_codec(codec)
                .with_chroma(Some(chroma))
                .with_grid_tile(Some(tile));
            let bytes = encode_still(&picture(w, h, chroma, depth, false), &opts)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_bands_are_the_picture(&name, &bytes, true);
        }
    }
}

/// A portrait shot is a grid under a rotation: the bands of the shown
/// picture are tile columns. Every chain of a quarter turn and a
/// mirror the writer takes (MIAF 7.3.6.7: `irot`, then `imir`), on
/// every layout a turn leaves alone; longer chains are held to the
/// same bytes by the `heif_decode` fuzz target.
#[test]
fn turned_and_mirrored_grids_arrive_in_bands_of_the_shown_picture() {
    let chains: Vec<(&str, Vec<Property>)> = vec![
        ("irot 1", vec![Property::Irot(Irot::new(1))]),
        ("irot 2", vec![Property::Irot(Irot::new(2))]),
        ("irot 3", vec![Property::Irot(Irot::new(3))]),
        ("imir 0", vec![Property::Imir(Imir::new(0))]),
        ("imir 1", vec![Property::Imir(Imir::new(1))]),
        (
            "irot 1 + imir 1",
            vec![Property::Irot(Irot::new(1)), Property::Imir(Imir::new(1))],
        ),
        (
            "irot 3 + imir 0",
            vec![Property::Irot(Irot::new(3)), Property::Imir(Imir::new(0))],
        ),
        (
            "irot 2 + imir 1",
            vec![Property::Irot(Irot::new(2)), Property::Imir(Imir::new(1))],
        ),
    ];
    for (codec, chroma) in [
        (StillCodec::Hevc, Chroma::Yuv420),
        (StillCodec::Av1, Chroma::Yuv444),
        (StillCodec::Av1, Chroma::Mono),
    ] {
        for (cname, chain) in &chains {
            // Three columns and two rows of tiles, the last of each cut.
            let name = format!("{codec:?} {chroma:?} {cname}");
            let opts = EncodeOptions::default()
                .with_codec(codec)
                .with_chroma(Some(chroma))
                .with_grid_tile(Some(64))
                .with_transforms(chain.clone());
            let bytes = encode_still(&picture(180, 100, chroma, 8, false), &opts)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_bands_are_the_picture(&name, &bytes, true);
        }
    }
    // 4:2:2 is promoted to 4:4:4 by a turn: decoded whole, same bytes.
    let opts = EncodeOptions::default()
        .with_codec(StillCodec::Av1)
        .with_chroma(Some(Chroma::Yuv422))
        .with_grid_tile(Some(64))
        .with_transforms(vec![Property::Irot(Irot::new(1))]);
    let bytes = encode_still(&picture(192, 128, Chroma::Yuv422, 8, false), &opts).unwrap();
    assert_bands_are_the_picture("4:2:2 turned", &bytes, false);
    let opts = opts.with_transforms(Vec::new());
    let bytes = encode_still(&picture(192, 128, Chroma::Yuv422, 8, false), &opts).unwrap();
    assert_bands_are_the_picture("4:2:2 as coded", &bytes, true);
}

#[test]
fn other_shapes_arrive_whole_and_identical() {
    let hevc = EncodeOptions::default();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "one coded item",
            encode_still(&picture(96, 80, Chroma::Yuv420, 8, false), &hevc).unwrap(),
        ),
        (
            "grid with alpha",
            encode_still(
                &picture(192, 128, Chroma::Yuv420, 8, true),
                &hevc.clone().with_grid_tile(Some(64)),
            )
            .unwrap(),
        ),
        (
            "grid under a clean aperture",
            encode_still(
                &picture(192, 128, Chroma::Yuv420, 8, false),
                &hevc
                    .clone()
                    .with_grid_tile(Some(64))
                    .with_transforms(vec![Property::Clap(Clap::for_rect(
                        192,
                        128,
                        CropRect {
                            x: 16,
                            y: 8,
                            width: 100,
                            height: 90,
                        },
                    ))]),
            )
            .unwrap(),
        ),
        (
            "grid cut, then turned",
            encode_still(
                &picture(192, 128, Chroma::Yuv420, 8, false),
                &hevc.clone().with_grid_tile(Some(64)).with_transforms(vec![
                    Property::Clap(Clap::for_rect(
                        192,
                        128,
                        CropRect {
                            x: 0,
                            y: 0,
                            width: 64,
                            height: 64,
                        },
                    )),
                    Property::Irot(Irot::new(1)),
                ]),
            )
            .unwrap(),
        ),
        (
            "grid of odd size",
            encode_still(
                &picture(191, 127, Chroma::Yuv420, 8, false),
                &hevc.clone().with_grid_tile(Some(64)),
            )
            .unwrap(),
        ),
        (
            "grid of one row",
            encode_still(
                &picture(192, 64, Chroma::Yuv420, 8, false),
                &hevc.clone().with_grid_tile(Some(64)),
            )
            .unwrap(),
        ),
    ];
    for (name, bytes) in &cases {
        assert_bands_are_the_picture(name, bytes, false);
    }
}

#[test]
fn the_item_decoder_surface_gives_the_same_bands() {
    let opts = EncodeOptions::default().with_grid_tile(Some(64));
    let bytes = encode_still(&picture(256, 200, Chroma::Yuv420, 8, false), &opts).unwrap();
    let file = HeifFile::parse(&bytes).unwrap();
    let whole = decode_primary(&file, ItemDecoder::direct()).unwrap().frame;
    for threads in [1, 3] {
        let mut stack = Stack::default();
        let how = decode_primary_bands(
            &file,
            ItemDecoder::direct().with_threads(threads),
            |y, band| {
                band.validate()?;
                stack.push(y, &band.planes, band.height);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!((how.bands, how.band_rows), (4, 64));
        assert_eq!(stack.bands, vec![(0, 64), (64, 64), (128, 64), (192, 8)]);
        for (got, want) in stack.planes.iter().zip(&whole.planes) {
            assert!(got == &want.data);
        }
    }
}

#[test]
fn a_sink_error_stops_the_decode_and_limits_apply() {
    let opts = EncodeOptions::default().with_grid_tile(Some(64));
    let bytes = encode_still(&picture(192, 256, Chroma::Yuv420, 8, false), &opts).unwrap();
    let mut seen = 0;
    let e = oxideav_heif::decode_bands_with(&bytes, &DecodeOptions::default(), |_, _| {
        seen += 1;
        if seen == 2 {
            Err(HeifError::invalid("enough"))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(e.to_string().contains("enough"), "{e}");
    assert_eq!(seen, 2, "no band after the refusal");
    // The picture is over the caller's budget: nothing is decoded.
    let tight = DecodeOptions::default().with_max_pixels(Some(1000));
    let mut bands = 0;
    assert!(
        oxideav_heif::decode_bands_with(&bytes, &tight, |_, _| {
            bands += 1;
            Ok(())
        })
        .is_err()
    );
    assert_eq!(bands, 0);
    // A damaged tile in a later row: the rows before it were
    // delivered, the decode ends in the error.
    let file = HeifFile::parse(&bytes).unwrap();
    let meta = file.meta().unwrap();
    let last_tile = meta
        .items
        .iter()
        .filter(|i| &i.item_type == b"hvc1")
        .map(|i| i.id)
        .max()
        .unwrap();
    let data = file.item_data_owned(last_tile).unwrap();
    let at = bytes
        .windows(data.len())
        .position(|w| w == data.as_slice())
        .unwrap();
    let mut damaged = bytes.clone();
    // The NAL unit length of the tile's first unit now runs past the item.
    damaged[at..at + 4].copy_from_slice(&0x00FF_FFFFu32.to_be_bytes());
    let whole = oxideav_heif::decode(&damaged);
    let mut delivered = 0;
    let banded = oxideav_heif::decode_bands_with(&damaged, &DecodeOptions::default(), |_, _| {
        delivered += 1;
        Ok(())
    });
    assert!(whole.is_err() && banded.is_err());
    assert_eq!(delivered, 3, "the three rows before the damaged tile");
}
