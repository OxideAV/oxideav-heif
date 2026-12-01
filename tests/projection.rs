//! Items carrying a projection format property (`prfr`): a black-box
//! encoder marks the property essential on omnidirectional pictures
//! (`heif-enc --omaf-image-projection equirectangular|cube-map` writes
//! a FullBox with a one-byte body), and black-box readers show such an
//! item as the flat projected picture. The property describes how the
//! picture maps onto a sphere; it does not change the decoded samples.
//! This crate keeps the box raw and decodes the item; an essential
//! property of any other unknown type still stops the item (ISO/IEC
//! 14496-12 8.11.14).
#![cfg(feature = "registry")]

use oxideav_heif::decode::{ItemDecoder, decode_primary};
use oxideav_heif::encode::{EncodeOptions, encode_still};
use oxideav_heif::image::Chroma;
use oxideav_heif::meta::RawProperty;
use oxideav_heif::props::{ItemProperties, Property};
use oxideav_heif::{HeifFile, HeifFrame, HeifPixelFormat, HeifWriter};

fn picture() -> HeifFrame {
    let fmt = HeifPixelFormat::new(Chroma::Yuv420, 8, false).unwrap();
    let mut f = HeifFrame::zeroed(64, 48, fmt).unwrap();
    for (p, plane) in f.planes.iter_mut().enumerate() {
        for (i, s) in plane.data.iter_mut().enumerate() {
            *s = (i * (3 + 2 * p) + 17 * p) as u8;
        }
    }
    f
}

/// The plain file re-written with one more essential property on its
/// primary item.
fn with_essential(plain: &[u8], box_type: [u8; 4], body: &[u8]) -> Vec<u8> {
    let file = HeifFile::parse(plain).unwrap();
    let id = file.primary_item().unwrap().id;
    let item_type = file.primary_item().unwrap().item_type;
    let props = ItemProperties::resolve(file.meta().unwrap(), id).unwrap();
    let mut list: Vec<(Property, bool)> = props
        .entries
        .iter()
        .map(|e| (e.property.clone(), e.essential))
        .collect();
    list.push((
        Property::Unknown(RawProperty::new(
            box_type,
            None,
            body.to_vec(),
            8 + body.len(),
        )),
        true,
    ));
    let mut w = HeifWriter::new().with_brands(*b"heic", vec![*b"mif1", *b"heic"]);
    let new_id = w.add_coded_item(item_type, file.item_data_owned(id).unwrap(), list);
    w.set_primary(new_id);
    w.write_to_vec().unwrap()
}

#[test]
fn an_essential_projection_property_does_not_stop_the_item() {
    let opts = EncodeOptions::default().with_hevc_mode("pcm".into());
    let plain = encode_still(&picture(), &opts).unwrap();
    let want = oxideav_heif::decode(&plain).unwrap();
    // version 0, flags 0, projection type: 0 and 1 are the two bodies
    // the black-box encoder writes.
    for projection in [0u8, 1] {
        let bytes = with_essential(&plain, *b"prfr", &[0, 0, 0, 0, projection]);
        let file = HeifFile::parse(&bytes).unwrap();
        let id = file.primary_item().unwrap().id;
        let props = ItemProperties::resolve(file.meta().unwrap(), id).unwrap();
        let kept = props
            .entries
            .iter()
            .find(|e| e.property.box_type() == *b"prfr")
            .expect("the property is carried");
        assert!(kept.essential);
        assert!(
            matches!(&kept.property, Property::Unknown(r) if r.body == [0, 0, 0, 0, projection])
        );
        assert!(props.unsupported_essential().is_empty());
        let img = decode_primary(&file, ItemDecoder::direct()).unwrap();
        assert_eq!(img.frame, want.to_frame().unwrap());
        // Every surface.
        let contract = oxideav_heif::decode(&bytes).unwrap();
        assert_eq!(contract.to_frame().unwrap(), want.to_frame().unwrap());
        assert_eq!(oxideav_heif::decode_all(&bytes).unwrap().len(), 1);
        let info = oxideav_heif::info(&bytes).unwrap();
        assert_eq!((info.width, info.height), (64, 48));
    }
}

#[test]
fn any_other_unknown_essential_property_still_stops_the_item() {
    let opts = EncodeOptions::default().with_hevc_mode("pcm".into());
    let plain = encode_still(&picture(), &opts).unwrap();
    let bytes = with_essential(&plain, *b"zzzz", &[0, 0, 0, 0, 0]);
    let file = HeifFile::parse(&bytes).unwrap();
    let id = file.primary_item().unwrap().id;
    let props = ItemProperties::resolve(file.meta().unwrap(), id).unwrap();
    assert_eq!(props.unsupported_essential(), vec![*b"zzzz"]);
    let e = oxideav_heif::decode(&bytes).unwrap_err().to_string();
    assert!(e.contains("zzzz"), "{e}");
}
