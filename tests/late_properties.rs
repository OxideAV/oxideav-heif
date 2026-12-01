//! Items whose decoder configuration and auxiliary type are associated
//! **after** a transformative property: the association order a
//! widely deployed platform writer uses in part of its files (its own
//! system pictures: `colr, ispe, irot, pixi, hvcC` on the master and
//! `hvcC, ispe, irot, pixi, auxC` on the alpha auxiliary). HEIF 6.5.1
//! has readers ignore a descriptive property that follows a
//! transformative one; ignoring these two leaves an item that cannot
//! be decoded and an alpha plane that is not one, and every black-box
//! reader decodes the files. This crate honours the decoder
//! configuration and `auxC` wherever they stand, and keeps ignoring
//! the others.
#![cfg(feature = "registry")]

use oxideav_heif::decode::{ItemDecoder, decode_primary};
use oxideav_heif::encode::{EncodeOptions, StillCodec, encode_still};
use oxideav_heif::image::Chroma;
use oxideav_heif::props::{Irot, ItemProperties, Property};
use oxideav_heif::{HeifFile, HeifFrame, HeifPixelFormat, HeifWriter};

fn picture() -> HeifFrame {
    let fmt = HeifPixelFormat::new(Chroma::Yuv420, 8, true).unwrap();
    let mut f = HeifFrame::zeroed(64, 48, fmt).unwrap();
    for (p, plane) in f.planes.iter_mut().enumerate() {
        for (i, s) in plane.data.iter_mut().enumerate() {
            *s = (i * (5 + p) + 29 * p) as u8;
        }
    }
    f
}

/// The properties of `id` with `irot` inserted at `at` (counted from
/// the end when the list is shorter).
fn with_irot_at(file: &HeifFile, id: u32, at: usize) -> Vec<(Property, bool)> {
    let props = ItemProperties::resolve(file.meta().unwrap(), id).unwrap();
    let mut list: Vec<(Property, bool)> = props
        .entries
        .iter()
        .map(|e| (e.property.clone(), e.essential))
        .collect();
    // The geometry first, as the platform writer has it: `ispe` stays
    // ahead of the rotation.
    list.sort_by_key(|(p, _)| !matches!(p, Property::Ispe(_) | Property::Colr(_)));
    let at = at.min(list.len());
    list.insert(at, (Property::Irot(Irot::new(1)), true));
    list
}

#[test]
fn configuration_and_auxiliary_type_after_a_rotation_are_honoured() {
    for codec in [StillCodec::Hevc, StillCodec::Av1] {
        let opts = EncodeOptions::default()
            .with_codec(codec)
            .with_hevc_mode("pcm".into());
        let plain = encode_still(&picture(), &opts).unwrap();
        // What the picture is once turned: the encoder's own file with
        // the rotation on both items (properties in the usual order).
        let turned = encode_still(
            &picture(),
            &opts
                .clone()
                .with_transforms(vec![Property::Irot(Irot::new(1))]),
        )
        .unwrap();
        let want = oxideav_heif::decode(&turned).unwrap();
        assert!(want.format().has_alpha());
        assert_eq!((want.width(), want.height()), (48, 64));

        let file = HeifFile::parse(&plain).unwrap();
        let meta = file.meta().unwrap();
        let master = file.primary_item().unwrap();
        let alpha_id = meta.auxiliaries_of(master.id)[0];
        let alpha = meta.items.iter().find(|i| i.id == alpha_id).unwrap();
        // `irot` right after the leading `colr` / `ispe`: everything
        // else — the decoder configuration, `pixi`, `auxC` — follows it.
        let master_props = with_irot_at(&file, master.id, 2);
        let alpha_props = with_irot_at(&file, alpha_id, 1);
        let position = |list: &[(Property, bool)], is: fn(&Property) -> bool| {
            list.iter().position(|(p, _)| is(p)).unwrap()
        };
        let irot = |p: &Property| matches!(p, Property::Irot(_));
        assert!(
            position(&master_props, irot) < position(&master_props, Property::is_decoder_config)
        );
        assert!(
            position(&alpha_props, irot)
                < position(&alpha_props, |p| matches!(p, Property::AuxC(_)))
        );
        let major = if codec == StillCodec::Hevc {
            *b"heic"
        } else {
            *b"avif"
        };
        let mut w = HeifWriter::new().with_brands(major, vec![*b"mif1", major]);
        let m = w.add_coded_item(
            master.item_type,
            file.item_data_owned(master.id).unwrap(),
            master_props,
        );
        w.add_alpha(
            m,
            alpha.item_type,
            file.item_data_owned(alpha_id).unwrap(),
            alpha_props,
            false,
        );
        w.set_primary(m);
        let bytes = w.write_to_vec().unwrap();

        let got = oxideav_heif::decode(&bytes).unwrap_or_else(|e| panic!("{codec:?}: {e}"));
        assert_eq!(
            got.format(),
            want.format(),
            "{codec:?}: the alpha plane is kept"
        );
        assert_eq!(got.planes, want.planes, "{codec:?}");
        let info = oxideav_heif::info(&bytes).unwrap();
        assert!(info.has_alpha);
        assert_eq!((info.width, info.height), (48, 64));
        let direct = decode_primary(&HeifFile::parse(&bytes).unwrap(), ItemDecoder::direct());
        assert_eq!(direct.unwrap().frame, want.to_frame().unwrap());
        assert_eq!(oxideav_heif::decode_all(&bytes).unwrap().len(), 1);
    }
}
