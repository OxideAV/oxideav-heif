//! The cover image of a written sequence that has an alpha track is
//! the first frame **with its alpha**: a reader that shows the file's
//! primary item and one that plays the track start on the same
//! picture. (Until r497 the cover aliased the first colour sample and
//! carried no alpha auxiliary: the system's file browser showed the
//! track's translucent first frame, an item reader an opaque one.)
#![cfg(feature = "registry")]

use std::time::Duration;

use oxideav_heif::{
    EncodeOptions, Frame, HeifImage, PixelFormat, Plane, StillCodec, decode, decode_all,
    encode_all, info,
};

fn picture(w: u32, h: u32, seed: u8) -> HeifImage {
    let (wu, hu) = (w as usize, h as usize);
    let (cw, ch) = (wu.div_ceil(2), hu.div_ceil(2));
    let y: Vec<u8> = (0..wu * hu)
        .map(|i| 16 + ((i * 7 + seed as usize * 31) % 220) as u8)
        .collect();
    let c: Vec<u8> = (0..cw * ch)
        .map(|i| 16 + ((i * 3 + seed as usize) % 224) as u8)
        .collect();
    let a: Vec<u8> = (0..wu * hu)
        .map(|i| {
            if i % wu < wu / 2 {
                255
            } else {
                (i * 5 + seed as usize) as u8
            }
        })
        .collect();
    HeifImage::new(
        w,
        h,
        PixelFormat::Yuva420P,
        vec![
            Plane::new(wu, y),
            Plane::new(cw, c.clone()),
            Plane::new(cw, c),
            Plane::new(wu, a),
        ],
    )
    .unwrap()
}

#[test]
fn the_cover_of_an_alpha_sequence_carries_the_first_frame_s_alpha() {
    for codec in [StillCodec::Hevc, StillCodec::Av1] {
        let opts = EncodeOptions::default()
            .with_codec(codec)
            .with_hevc_mode("pcm".into());
        let frames: Vec<Frame> = (0..3)
            .map(|i| {
                Frame::new(
                    picture(64, 48, i),
                    Some(Duration::from_millis(40)),
                    None,
                    None,
                )
            })
            .collect();
        let bytes = encode_all(&frames, &opts).unwrap();
        let all = decode_all(&bytes).unwrap();
        let track: Vec<&Frame> = all.iter().filter(|f| f.track_id.is_some()).collect();
        assert_eq!(track.len(), 3, "{codec:?}");
        assert!(track[0].image.format().has_alpha());
        // The primary item: the first frame, alpha included.
        let cover = decode(&bytes).unwrap();
        assert!(cover.format().has_alpha(), "{codec:?}: the cover has alpha");
        assert_eq!(cover.planes, track[0].image.planes, "{codec:?}");
        assert!(info(&bytes).unwrap().has_alpha);
        // A sequence without alpha keeps a cover without one.
        let opaque: Vec<Frame> = frames
            .iter()
            .map(|f| {
                let mut image = f.image.clone();
                image.planes.truncate(3);
                let image =
                    HeifImage::new(64, 48, PixelFormat::Yuv420P, image.planes.clone()).unwrap();
                Frame::new(image, f.delay, None, None)
            })
            .collect();
        let bytes = encode_all(&opaque, &opts).unwrap();
        assert!(!decode(&bytes).unwrap().format().has_alpha());
    }
}
