//! The colour description of a coded image **without an `nclx` colour
//! property**. ISO/IEC 14496-12 12.1.5.1 has the `colr` box take
//! precedence over the bitstream's colour information — which stands
//! when there is no box; MIAF 7.3.6.4 gives the images of a MIAF file
//! a default property instead (BT.709 primaries, sRGB transfer, BT.601
//! matrix, full range) and has the bitstream ignored. The default
//! policy follows each document where it applies; the two others pick
//! one reading for every file.
//!
//! The files are this crate's own: a limited-range picture coded with
//! its range in the bitstream (HEVC VUI / AV1 sequence header), then
//! re-written without its `colr`, under a MIAF brand and without one.
#![cfg(feature = "registry")]

use oxideav_heif::decode::{ItemDecoder, decode_primary};
use oxideav_heif::encode::{EncodeOptions, StillCodec, encode_still};
use oxideav_heif::image::Chroma;
use oxideav_heif::props::{Colr, ItemProperties, Property};
use oxideav_heif::{
    ColorRange, DecodeOptions, HeifFile, HeifFrame, HeifPixelFormat, HeifWriter, UnsignalledColour,
};

fn picture() -> HeifFrame {
    let fmt = HeifPixelFormat::new(Chroma::Yuv420, 8, false).unwrap();
    let mut f = HeifFrame::zeroed(64, 48, fmt).unwrap();
    for (p, plane) in f.planes.iter_mut().enumerate() {
        for (i, s) in plane.data.iter_mut().enumerate() {
            // Inside the nominal limited range.
            *s = 16 + ((i * (3 + p) + 11 * p) % 200) as u8;
        }
    }
    f
}

fn nclx(full_range: bool) -> Colr {
    Colr::Nclx {
        primaries: 1,
        transfer: 13,
        matrix: 6,
        full_range,
    }
}

/// `source` re-written with its primary item stripped of every `colr`,
/// under `brands`.
fn without_colr(source: &[u8], major: [u8; 4], brands: &[[u8; 4]]) -> Vec<u8> {
    let file = HeifFile::parse(source).unwrap();
    let item = file.primary_item().unwrap();
    let props = ItemProperties::resolve(file.meta().unwrap(), item.id).unwrap();
    let kept: Vec<(Property, bool)> = props
        .entries
        .iter()
        .filter(|e| !matches!(e.property, Property::Colr(_)))
        .map(|e| (e.property.clone(), e.essential))
        .collect();
    assert!(
        kept.len() < props.entries.len(),
        "the source carries a colr"
    );
    let mut w = HeifWriter::new().with_brands(major, brands.to_vec());
    let id = w.add_coded_item(item.item_type, file.item_data_owned(item.id).unwrap(), kept);
    w.set_primary(id);
    w.write_to_vec().unwrap()
}

#[test]
fn the_bitstream_stands_without_a_colr_and_miaf_defines_its_default() {
    for (codec, major) in [(StillCodec::Hevc, *b"heic"), (StillCodec::Av1, *b"avif")] {
        // Limited range, declared in the `colr` and in the bitstream.
        let opts = EncodeOptions::default()
            .with_codec(codec)
            .with_colr(nclx(false));
        let source = encode_still(&picture(), &opts).unwrap();
        let declared = oxideav_heif::decode(&source).unwrap();
        assert_eq!(declared.color.range, ColorRange::Limited, "{codec:?}");

        let plain = without_colr(&source, major, &[*b"mif1", major]);
        let miaf = without_colr(&source, major, &[*b"mif1", *b"miaf", major]);
        let range = |bytes: &[u8], policy: UnsignalledColour| {
            let opts = DecodeOptions::default().with_unsignalled_colour(policy);
            let img = oxideav_heif::decode_with(bytes, &opts).unwrap();
            // The samples are the coded ones whatever the description.
            assert_eq!(img.planes, declared.planes, "{codec:?} {policy:?}");
            assert_eq!(
                (img.color.primaries, img.color.transfer, img.color.matrix),
                (1, 13, 6)
            );
            img.color.range
        };
        use UnsignalledColour::{Bitstream, MiafDefault, Standard};
        // Not a MIAF file: the bitstream's limited range stands.
        assert_eq!(range(&plain, Standard), ColorRange::Limited, "{codec:?}");
        // A MIAF file: the default property, full range.
        assert_eq!(range(&miaf, Standard), ColorRange::Full, "{codec:?}");
        // One reading for every file.
        assert_eq!(range(&plain, Bitstream), ColorRange::Limited);
        assert_eq!(range(&miaf, Bitstream), ColorRange::Limited);
        assert_eq!(range(&plain, MiafDefault), ColorRange::Full);
        assert_eq!(range(&miaf, MiafDefault), ColorRange::Full);

        // Every surface reports the same description, and none calls
        // it explicit.
        for (bytes, want_full) in [(&plain, false), (&miaf, true)] {
            let file = HeifFile::parse(bytes).unwrap();
            let img = decode_primary(&file, ItemDecoder::direct()).unwrap();
            assert!(!img.nclx_explicit);
            assert_eq!(img.nclx, nclx(want_full), "{codec:?}");
            let info = oxideav_heif::info(bytes).unwrap();
            assert_eq!(info.color.range == ColorRange::Full, want_full);
            let all = oxideav_heif::decode_all(bytes).unwrap();
            assert_eq!(all[0].image.color.range == ColorRange::Full, want_full);
            let mut band_range = None;
            oxideav_heif::decode_bands_with(bytes, &DecodeOptions::default(), |_, band| {
                band_range = Some(band.color.range);
                Ok(())
            })
            .unwrap();
            assert_eq!(band_range == Some(ColorRange::Full), want_full);
            // The packed conversion follows the description: the same
            // samples give different RGB under the two ranges.
            let rgb = oxideav_heif::decode(bytes).unwrap().to_rgb8();
            let full = range(bytes, MiafDefault);
            assert_eq!(full, ColorRange::Full);
            let as_full = oxideav_heif::decode_with(
                bytes,
                &DecodeOptions::default().with_unsignalled_colour(MiafDefault),
            )
            .unwrap()
            .to_rgb8();
            assert_eq!(rgb == as_full, want_full, "{codec:?}");
        }
        // An explicit colr is never over-ridden.
        for policy in [Standard, Bitstream, MiafDefault] {
            let opts = DecodeOptions::default().with_unsignalled_colour(policy);
            let img = oxideav_heif::decode_with(&source, &opts).unwrap();
            assert_eq!(img.color, declared.color);
        }
    }
}
