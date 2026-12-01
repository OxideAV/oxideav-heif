//! The colour description of a coded image **without an `nclx` colour
//! property**. ISO/IEC 14496-12 12.1.5.1 has the `colr` box take
//! precedence over the bitstream's colour information — which stands
//! when there is no box; MIAF 7.3.6.4 gives the images of a MIAF file
//! a default property instead (BT.709 primaries, sRGB transfer, BT.601
//! matrix, full range) and has the bitstream ignored. The default
//! policy is the bitstream's description in every file; the MIAF
//! reading is opt-in, per file kind (`Standard`) or for every file
//! (`MiafDefault`).
//!
//! The files are this crate's own: a limited-range picture coded with
//! its range in the bitstream (HEVC VUI / AV1 sequence header), then
//! re-written without its `colr`, under a MIAF brand and without one.
#![cfg(feature = "registry")]

use std::io::Cursor;

use oxideav_core::{
    CodecId, CodecOptions, CodecParameters, Frame, Packet, RuntimeContext, TimeBase,
};
use oxideav_heif::decode::{ItemDecoder, decode_item, decode_primary};
use oxideav_heif::encode::{EncodeOptions, StillCodec, encode_still};
use oxideav_heif::image::Chroma;
use oxideav_heif::props::{Colr, ItemProperties, Property};
use oxideav_heif::{
    ColorRange, DecodeOptions, HeifDecoderOptions, HeifFile, HeifFrame, HeifPixelFormat,
    HeifWriter, UnsignalledColour,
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

/// The description of `bytes`' primary picture and its planes, under
/// `policy`.
fn shown(bytes: &[u8], policy: UnsignalledColour) -> oxideav_heif::HeifImage {
    let opts = DecodeOptions::default().with_unsignalled_colour(policy);
    oxideav_heif::decode_with(bytes, &opts).unwrap()
}

/// The two files of one codec: the limited-range picture without its
/// `colr`, not MIAF and MIAF, and the declared source.
fn files(codec: StillCodec, major: [u8; 4]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    // Limited range, declared in the `colr` and in the bitstream.
    let opts = EncodeOptions::default()
        .with_codec(codec)
        .with_colr(nclx(false));
    let source = encode_still(&picture(), &opts).unwrap();
    let plain = without_colr(&source, major, &[*b"mif1", major]);
    let miaf = without_colr(&source, major, &[*b"mif1", *b"miaf", major]);
    (source, plain, miaf)
}

const CODECS: [(StillCodec, [u8; 4]); 2] =
    [(StillCodec::Hevc, *b"heic"), (StillCodec::Av1, *b"avif")];

#[test]
fn the_default_is_the_bitstream_in_every_file() {
    assert_eq!(UnsignalledColour::default(), UnsignalledColour::Bitstream);
    assert_eq!(
        DecodeOptions::default().unsignalled_colour,
        UnsignalledColour::Bitstream
    );
    assert_eq!(
        HeifDecoderOptions::default()
            .to_decode_options()
            .unsignalled_colour,
        UnsignalledColour::Bitstream
    );
    for (codec, major) in CODECS {
        let (source, plain, miaf) = files(codec, major);
        let declared = oxideav_heif::decode(&source).unwrap();
        assert_eq!(declared.color.range, ColorRange::Limited, "{codec:?}");
        let range = |bytes: &[u8], policy: UnsignalledColour| {
            let img = shown(bytes, policy);
            // The samples are the coded ones whatever the description.
            assert_eq!(img.planes, declared.planes, "{codec:?} {policy:?}");
            assert_eq!(
                (img.color.primaries, img.color.transfer, img.color.matrix),
                (1, 13, 6)
            );
            img.color.range
        };
        use UnsignalledColour::{Bitstream, MiafDefault, Standard};
        // The default, named: the bitstream's limited range stands,
        // MIAF file or not.
        assert_eq!(range(&plain, Bitstream), ColorRange::Limited, "{codec:?}");
        assert_eq!(range(&miaf, Bitstream), ColorRange::Limited, "{codec:?}");
        // Opt-in, each document where it applies: the default property
        // (full range) in the MIAF file only.
        assert_eq!(range(&plain, Standard), ColorRange::Limited, "{codec:?}");
        assert_eq!(range(&miaf, Standard), ColorRange::Full, "{codec:?}");
        // Opt-in, the MIAF default in every file.
        assert_eq!(range(&plain, MiafDefault), ColorRange::Full);
        assert_eq!(range(&miaf, MiafDefault), ColorRange::Full);

        // Every surface reports the bitstream's description without
        // being asked, and none calls it explicit.
        for bytes in [&plain, &miaf] {
            let file = HeifFile::parse(bytes).unwrap();
            let img = decode_primary(&file, ItemDecoder::direct()).unwrap();
            assert!(!img.nclx_explicit);
            assert_eq!(img.nclx, nclx(false), "{codec:?}");
            let info = oxideav_heif::info(bytes).unwrap();
            assert_eq!(info.color.range, ColorRange::Limited, "{codec:?}");
            let one = oxideav_heif::decode(bytes).unwrap();
            assert_eq!(one.color.range, ColorRange::Limited, "{codec:?}");
            let all = oxideav_heif::decode_all(bytes).unwrap();
            assert_eq!(all[0].image.color.range, ColorRange::Limited);
            let mut band_range = None;
            oxideav_heif::decode_bands_with(bytes, &DecodeOptions::default(), |_, band| {
                band_range = Some(band.color.range);
                Ok(())
            })
            .unwrap();
            assert_eq!(band_range, Some(ColorRange::Limited), "{codec:?}");
            // The packed conversion follows the description: the same
            // samples give different RGB under the two ranges, and the
            // default's is the bitstream's.
            let rgb = one.to_rgb8();
            assert_eq!(rgb, shown(bytes, Bitstream).to_rgb8(), "{codec:?}");
            assert_ne!(rgb, shown(bytes, MiafDefault).to_rgb8(), "{codec:?}");
            assert_eq!(rgb, declared.to_rgb8(), "{codec:?}: the declared picture");
        }
        // An explicit colr is never over-ridden.
        for policy in [Standard, Bitstream, MiafDefault] {
            assert_eq!(shown(&source, policy).color, declared.color);
        }
    }
}

/// The opt-in readings reach every surface that takes options: the
/// band decode, `decode_all`, and the registry decoder's
/// `unsignalled_colour` option.
#[test]
fn the_miaf_readings_are_opt_in_on_every_surface() {
    use UnsignalledColour::{Bitstream, MiafDefault, Standard};
    for (codec, major) in CODECS {
        let (_, plain, miaf) = files(codec, major);
        for (bytes, is_miaf) in [(&plain, false), (&miaf, true)] {
            for (policy, name) in [
                (Bitstream, "bitstream"),
                (Standard, "standard"),
                (MiafDefault, "miaf_default"),
            ] {
                let want = match policy {
                    Bitstream => ColorRange::Limited,
                    Standard if !is_miaf => ColorRange::Limited,
                    _ => ColorRange::Full,
                };
                let tag = format!("{codec:?} miaf={is_miaf} {name}");
                let opts = DecodeOptions::default().with_unsignalled_colour(policy);
                let all = oxideav_heif::decode_all_with(bytes, &opts).unwrap();
                assert_eq!(all[0].image.color.range, want, "{tag}: decode_all");
                let mut band_range = None;
                oxideav_heif::decode_bands_with(bytes, &opts, |_, band| {
                    band_range = Some(band.color.range);
                    Ok(())
                })
                .unwrap();
                assert_eq!(band_range, Some(want), "{tag}: bands");
                let file = HeifFile::parse(bytes).unwrap();
                let direct =
                    decode_primary(&file, ItemDecoder::direct().with_unsignalled_colour(policy))
                        .unwrap();
                assert_eq!(direct.nclx, nclx(want == ColorRange::Full), "{tag}");

                // The registry decoder: the option by name, and the
                // typed record.
                let bag = CodecOptions::new().set("unsignalled_colour", name);
                let typed = oxideav_core::parse_options::<HeifDecoderOptions>(&bag).unwrap();
                assert_eq!(typed.unsignalled_colour, policy, "{tag}");
                assert_eq!(
                    HeifDecoderOptions::default().with_unsignalled_colour(policy),
                    typed
                );
                let mut params = CodecParameters::video(CodecId::new("heif"));
                params.options = bag;
                let mut dec = oxideav_heif::make_decoder(&params).unwrap();
                let pkt = Packet::new(0, TimeBase::new(1, 1), bytes.clone()).with_keyframe(true);
                dec.send_packet(&pkt).unwrap();
                dec.flush().unwrap();
                let frame = loop {
                    match dec.receive_frame().unwrap() {
                        Frame::Video(v) => break v,
                        _ => continue,
                    }
                };
                let core_want = match want {
                    ColorRange::Full => oxideav_core::ColorRange::Full,
                    _ => oxideav_core::ColorRange::Limited,
                };
                assert_eq!(
                    frame.color_signal().map(|s| s.range),
                    Some(core_want),
                    "{tag}: registry frame"
                );
                assert_eq!(
                    dec.output_params().map(|p| p.color_signal.range),
                    Some(core_want),
                    "{tag}: registry output_params"
                );
            }
        }
        // An option value outside the declared set is refused.
        let bag = CodecOptions::new().set("unsignalled_colour", "full");
        assert!(oxideav_core::parse_options::<HeifDecoderOptions>(&bag).is_err());
    }
}

/// The registry path without options: the demuxer's stream parameters
/// and the frames of the `"heif"` decoder carry the bitstream's
/// description, MIAF file or not.
#[test]
fn the_framework_path_shows_the_bitstream() {
    let mut ctx = RuntimeContext::new();
    oxideav_heif::register(&mut ctx);
    for (codec, major) in CODECS {
        let (_, plain, miaf) = files(codec, major);
        for bytes in [plain, miaf] {
            let mut d = ctx
                .containers
                .open_demuxer("heif", Box::new(Cursor::new(bytes)), &ctx.codecs)
                .unwrap();
            let params = d.streams()[0].params.clone();
            assert_eq!(
                params.color_signal.range,
                oxideav_core::ColorRange::Limited,
                "{codec:?}: stream parameters"
            );
            assert_eq!(
                params.pixel_format,
                Some(oxideav_core::PixelFormat::Yuv420P),
                "{codec:?}: the limited-range layout"
            );
            let pkt = d.next_packet().unwrap();
            let mut dec = ctx.codecs.first_decoder(&params).unwrap();
            dec.send_packet(&pkt).unwrap();
            dec.flush().unwrap();
            let Frame::Video(v) = dec.receive_frame().unwrap() else {
                panic!("a picture first: the shape is the announced one");
            };
            assert_eq!(
                v.color_signal().map(|s| s.range),
                Some(oxideav_core::ColorRange::Limited),
                "{codec:?}: frame"
            );
        }
    }
}

/// Thumbnails and auxiliaries follow the same rule as their master: a
/// thumbnail item without an `nclx` is described by its bitstream.
#[test]
fn a_thumbnail_without_a_colr_is_described_by_its_bitstream() {
    for (codec, major) in CODECS {
        let (source, ..) = files(codec, major);
        let file = HeifFile::parse(&source).unwrap();
        let item = file.primary_item().unwrap();
        let props = ItemProperties::resolve(file.meta().unwrap(), item.id).unwrap();
        let all: Vec<(Property, bool)> = props
            .entries
            .iter()
            .map(|e| (e.property.clone(), e.essential))
            .collect();
        let bare: Vec<(Property, bool)> = all
            .iter()
            .filter(|(p, _)| !matches!(p, Property::Colr(_)))
            .cloned()
            .collect();
        let data = file.item_data_owned(item.id).unwrap();
        for brands in [vec![*b"mif1", major], vec![*b"mif1", *b"miaf", major]] {
            let mut w = HeifWriter::new().with_brands(major, brands);
            let master = w.add_coded_item(item.item_type, data.clone(), all.clone());
            let thumb = w.add_thumbnail(master, item.item_type, data.clone(), bare.clone());
            w.set_primary(master);
            let bytes = w.write_to_vec().unwrap();
            let f = HeifFile::parse(&bytes).unwrap();
            let img = decode_item(&f, thumb, ItemDecoder::direct()).unwrap();
            assert!(!img.nclx_explicit);
            assert_eq!(img.nclx, nclx(false), "{codec:?}: thumbnail");
            let opts = DecodeOptions::default().with_item_id(Some(thumb));
            let t = oxideav_heif::decode_with(&bytes, &opts).unwrap();
            assert_eq!(t.color.range, ColorRange::Limited, "{codec:?}");
            let t = oxideav_heif::decode_with(
                &bytes,
                &opts.with_unsignalled_colour(UnsignalledColour::MiafDefault),
            )
            .unwrap();
            assert_eq!(t.color.range, ColorRange::Full, "{codec:?}: opt-in");
        }
    }
}

/// A re-mux (`import_item`, `from_files`, `from_collection`) keeps a
/// picture without an `nclx` looking the same: no colour property is
/// written for it, so the default shows its bitstream's description
/// before and after; and the `miaf` brand — which decides under the
/// opt-in `Standard` reading — is declared after the re-mux exactly
/// when it was before.
#[test]
fn a_remux_keeps_the_picture_without_a_colr_as_it_was() {
    use UnsignalledColour::{Bitstream, MiafDefault, Standard};
    for (codec, major) in CODECS {
        let (_, plain, miaf) = files(codec, major);
        for (bytes, is_miaf) in [(&plain, false), (&miaf, true)] {
            let src = HeifFile::parse(bytes).unwrap();
            let mut by_item = HeifWriter::new();
            let id = by_item
                .import_item(&src, src.primary_item().unwrap().id)
                .unwrap();
            by_item.set_primary(id);
            let outputs = [
                ("import_item", by_item.write_to_vec().unwrap()),
                (
                    "from_files",
                    HeifWriter::from_files(&[bytes])
                        .unwrap()
                        .write_to_vec()
                        .unwrap(),
                ),
                (
                    "from_collection",
                    HeifWriter::from_collection(bytes)
                        .unwrap()
                        .write_to_vec()
                        .unwrap(),
                ),
            ];
            for (path, out) in outputs {
                let tag = format!("{codec:?} miaf={is_miaf} {path}");
                let dst = HeifFile::parse(&out).unwrap();
                // No colour property appeared.
                let props =
                    ItemProperties::resolve(dst.meta().unwrap(), dst.primary_item().unwrap().id)
                        .unwrap();
                assert!(props.nclx().is_none(), "{tag}: an nclx was written");
                assert_eq!(dst.file_type.has_brand(b"miaf"), is_miaf, "{tag}: brand");
                // The default: the same picture, the bitstream's range.
                let before = oxideav_heif::decode(bytes).unwrap();
                let after = oxideav_heif::decode(&out).unwrap();
                assert_eq!(after.color.range, ColorRange::Limited, "{tag}");
                assert_eq!(after.color, before.color, "{tag}");
                assert_eq!(after.planes, before.planes, "{tag}");
                assert_eq!(after.to_rgb8(), before.to_rgb8(), "{tag}");
                // The opt-in readings too.
                for policy in [Bitstream, Standard, MiafDefault] {
                    assert_eq!(
                        shown(&out, policy).color,
                        shown(bytes, policy).color,
                        "{tag} {policy:?}"
                    );
                }
                // … and a second generation.
                let again = HeifWriter::from_files(&[&out])
                    .unwrap()
                    .write_to_vec()
                    .unwrap();
                assert_eq!(oxideav_heif::decode(&again).unwrap().color, before.color);
            }
        }
    }
}

/// An `av1C` that does not carry its sequence header: the description
/// travels with the picture's data, and every surface still reports it
/// — `info` and the stream parameters included, which decode nothing.
#[test]
fn an_av1_item_whose_configuration_has_no_sequence_header() {
    let fmt = HeifPixelFormat::new(Chroma::Yuv420, 8, false).unwrap();
    let mut big = HeifFrame::zeroed(256, 192, fmt).unwrap();
    let mut x = 0x2545_f491u32;
    for plane in &mut big.planes {
        for s in &mut plane.data {
            // Noise inside the nominal limited range: an item well
            // over a few hundred bytes.
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *s = 16 + ((x >> 24) % 200) as u8;
        }
    }
    let opts = EncodeOptions::default()
        .with_codec(StillCodec::Av1)
        .with_colr(nclx(false));
    let source = encode_still(&big, &opts).unwrap();
    let declared = oxideav_heif::decode(&source).unwrap();
    let file = HeifFile::parse(&source).unwrap();
    let item = file.primary_item().unwrap();
    let data = file.item_data_owned(item.id).unwrap();
    assert!(data.len() > 1024, "{} bytes of coded picture", data.len());
    let props = ItemProperties::resolve(file.meta().unwrap(), item.id).unwrap();
    let bare: Vec<(Property, bool)> = props
        .entries
        .iter()
        .filter(|e| !matches!(e.property, Property::Colr(_)))
        .map(|e| match &e.property {
            Property::Av1C(c) => {
                let mut c = c.clone();
                c.config_obus.clear();
                c.raw = c.serialize();
                (Property::Av1C(c), e.essential)
            }
            p => (p.clone(), e.essential),
        })
        .collect();
    for brands in [vec![*b"mif1", *b"avif"], vec![*b"mif1", *b"miaf", *b"avif"]] {
        let mut w = HeifWriter::new().with_brands(*b"avif", brands);
        let id = w.add_coded_item(item.item_type, data.clone(), bare.clone());
        w.set_primary(id);
        let bytes = w.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        let cfg = ItemProperties::resolve(f.meta().unwrap(), f.primary_item().unwrap().id).unwrap();
        assert!(
            cfg.entries
                .iter()
                .any(|e| matches!(&e.property, Property::Av1C(c) if c.config_obus.is_empty()))
        );
        assert_eq!(
            oxideav_heif::info(&bytes).unwrap().color.range,
            ColorRange::Limited
        );
        let img = oxideav_heif::decode(&bytes).unwrap();
        assert_eq!(img.color, declared.color);
        assert_eq!(img.planes, declared.planes);
        assert_eq!(
            shown(&bytes, UnsignalledColour::MiafDefault).color.range,
            ColorRange::Full
        );
    }
}

/// A sequence whose sample entry carries no `colr`, with an alpha
/// track: the stream the demuxer composes from the two (stills
/// synthesized per sample for the `"heif"` decoder) is described by
/// the track's bitstream — an HEVC bitstream that names no range is
/// limited range — in its stream parameters and on its frames, as
/// `decode_all` describes the track, and under every setting of the
/// decoder's option (tracks have no MIAF default).
#[test]
fn a_composed_track_stream_is_described_by_its_bitstream() {
    use oxideav_heif::encode::encode_hevc_picture;
    use oxideav_heif::writer::{SequenceAlphaTrack, SequenceWriter};
    let fmt = HeifPixelFormat::new(Chroma::Yuv420, 8, false).unwrap();
    let plane = |seed: usize| {
        let mut f = HeifFrame::zeroed(64, 48, fmt).unwrap();
        for (p, plane) in f.planes.iter_mut().enumerate() {
            for (i, s) in plane.data.iter_mut().enumerate() {
                *s = 16 + ((i * (3 + p) + 11 * p + 29 * seed) % 200) as u8;
            }
        }
        f
    };
    let mut sw: Option<SequenceWriter> = None;
    let mut at: Option<SequenceAlphaTrack> = None;
    for i in 0..2 {
        let pic = encode_hevc_picture(&plane(i), "pcm", 0).unwrap();
        let apic = encode_hevc_picture(&plane(i + 7), "pcm", 0).unwrap();
        sw.get_or_insert_with(|| SequenceWriter::new(*b"hvc1", pic.config.clone(), 64, 48, 1000))
            .push_sample(pic.data, 40, true);
        at.get_or_insert_with(|| {
            SequenceAlphaTrack::new(
                *b"hvc1",
                apic.config.clone(),
                64,
                48,
                oxideav_heif::props::AUX_URN_ALPHA_HEVC.to_string(),
                Vec::new(),
                Vec::new(),
            )
        })
        .push_sample(apic.data, 40, true);
    }
    let mut sw = sw.unwrap();
    assert!(sw.entry_properties.is_empty(), "no colr on the entry");
    sw.alpha = at;
    let bytes = sw.write_to_vec().unwrap();

    let frames = oxideav_heif::decode_all(&bytes).unwrap();
    assert_eq!(frames.len(), 2);
    for f in &frames {
        assert_eq!(f.image.color.range, ColorRange::Limited);
    }
    let mut ctx = RuntimeContext::new();
    oxideav_heif::register(&mut ctx);
    for policy in ["bitstream", "standard", "miaf_default"] {
        let mut d = ctx
            .containers
            .open_demuxer("heif", Box::new(Cursor::new(bytes.clone())), &ctx.codecs)
            .unwrap();
        let composed = d
            .streams()
            .iter()
            .find(|s| s.params.codec_id == CodecId::new("heif"))
            .expect("a composed stream")
            .clone();
        assert_eq!(
            composed.params.color_signal.range,
            oxideav_core::ColorRange::Limited,
            "stream parameters"
        );
        assert!(composed.params.pixel_format.unwrap().has_alpha());
        let mut params = composed.params.clone();
        params.options = CodecOptions::new().set("unsignalled_colour", policy);
        let mut dec = oxideav_heif::make_decoder(&params).unwrap();
        let mut pictures = 0;
        while let Ok(pkt) = d.next_packet() {
            if pkt.stream_index != composed.index {
                continue;
            }
            dec.send_packet(&pkt).unwrap();
            loop {
                match dec.receive_frame() {
                    Ok(Frame::Video(v)) => {
                        assert_eq!(
                            v.color_signal().map(|s| s.range),
                            Some(oxideav_core::ColorRange::Limited),
                            "{policy}: frame {pictures}"
                        );
                        pictures += 1;
                    }
                    // The shape is the announced one: no event.
                    Ok(other) => panic!("{policy}: unexpected {other:?}"),
                    Err(_) => break,
                }
            }
        }
        assert_eq!(pictures, 2, "{policy}");
    }
}
