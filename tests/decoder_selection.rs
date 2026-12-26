//! Which codec implementation decodes an item when the registry holds
//! several for its codec (`ItemDecoder::with_registry`): the walk in
//! preference order, the fall-through on a refusal before the first
//! picture, the error reported when every implementation fails, and
//! the implementation remembered across the tiles of a grid.
//!
//! The implementations are stubs registered in a private registry:
//! some wrap the real HEVC decoder (optionally repainting its picture
//! so the test can tell whose it is), some refuse.
#![cfg(feature = "registry")]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};

use common::{fixture_bytes, fixture_root};
use oxideav_core::{
    CodecCapabilities, CodecId, CodecInfo, CodecParameters, CodecRegistry, Decoder, Error, Frame,
    Packet, Result,
};
use oxideav_heif::decode::{ItemDecoder, decode_primary};
use oxideav_heif::derived::build_primary_graph;
use oxideav_heif::{HeifError, HeifFile};

/// What one stub implementation was asked to do.
#[derive(Default)]
struct Stats {
    built: AtomicUsize,
    packets: AtomicUsize,
}

impl Stats {
    const fn new() -> Self {
        Self {
            built: AtomicUsize::new(0),
            packets: AtomicUsize::new(0),
        }
    }
    fn built(&self) -> usize {
        self.built.load(Ordering::SeqCst)
    }
    fn packets(&self) -> usize {
        self.packets.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Copy)]
enum Behaviour {
    /// The real decoder's picture.
    Real,
    /// The real decoder's picture, every sample replaced by the value.
    Paint(u8),
    /// Every packet is refused with this message, as `Unsupported`
    /// (a bridge declining the stream) or `InvalidData`.
    RejectUnsupported(&'static str),
    RejectInvalid(&'static str),
    /// The packet is taken, no picture ever comes out.
    NoPicture,
    /// The real decoder, except that the n-th packet this
    /// implementation sees (1-based, over all its instances) is refused.
    RejectNth(usize),
    /// One real picture, then a decode error.
    FailAfterPicture,
}

struct Stub {
    inner: Box<dyn Decoder>,
    behaviour: Behaviour,
    stats: &'static Stats,
    emitted: bool,
}

impl Stub {
    fn make(
        params: &CodecParameters,
        stats: &'static Stats,
        behaviour: Behaviour,
    ) -> Result<Box<dyn Decoder>> {
        stats.built.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Stub {
            inner: oxideav_h265::make_decoder(params)?,
            behaviour,
            stats,
            emitted: false,
        }))
    }
}

impl Decoder for Stub {
    fn codec_id(&self) -> &CodecId {
        self.inner.codec_id()
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let n = self.stats.packets.fetch_add(1, Ordering::SeqCst) + 1;
        match self.behaviour {
            Behaviour::RejectUnsupported(m) => Err(Error::unsupported(m)),
            Behaviour::RejectInvalid(m) => Err(Error::invalid(m)),
            Behaviour::RejectNth(k) if k == n => Err(Error::unsupported("stub: not this one")),
            Behaviour::NoPicture => Ok(()),
            _ => self.inner.send_packet(packet),
        }
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        match self.behaviour {
            Behaviour::NoPicture => Err(Error::Eof),
            Behaviour::FailAfterPicture if self.emitted => {
                Err(Error::invalid("stub: broke after a picture"))
            }
            Behaviour::Paint(v) => match self.inner.receive_frame()? {
                Frame::Video(mut vf) => {
                    for p in &mut vf.planes {
                        p.data.fill(v);
                    }
                    Ok(Frame::Video(vf))
                }
                other => Ok(other),
            },
            _ => {
                let f = self.inner.receive_frame()?;
                self.emitted |= matches!(f, Frame::Video(_));
                Ok(f)
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        match self.behaviour {
            Behaviour::NoPicture => Ok(()),
            _ => self.inner.flush(),
        }
    }
}

/// A stub implementation: its counters and its registry factory.
macro_rules! stub {
    ($stats:ident, $factory:ident, $behaviour:expr) => {
        static $stats: Stats = Stats::new();
        fn $factory(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
            Stub::make(params, &$stats, $behaviour)
        }
    };
}

/// A stub implementation that refuses at construction.
macro_rules! refusing_stub {
    ($stats:ident, $factory:ident, $message:expr) => {
        static $stats: Stats = Stats::new();
        fn $factory(_: &CodecParameters) -> Result<Box<dyn Decoder>> {
            $stats.built.fetch_add(1, Ordering::SeqCst);
            Err(Error::unsupported($message))
        }
    };
}

/// Register `factory` as an HEVC decoder implementation.
fn add(
    reg: &mut CodecRegistry,
    name: &str,
    priority: i32,
    hardware: bool,
    factory: oxideav_core::DecoderFactory,
) {
    reg.register(
        CodecInfo::new(CodecId::new("h265"))
            .capabilities(
                CodecCapabilities::video(name)
                    .with_decode()
                    .with_priority(priority)
                    .with_hardware(hardware),
            )
            .decoder(factory),
    );
}

fn still() -> HeifFile<Vec<u8>> {
    let root = fixture_root().expect("vendored fixtures");
    HeifFile::from_vec(fixture_bytes(&root, "still-image-with-exif")).unwrap()
}

fn grid() -> HeifFile<Vec<u8>> {
    let root = fixture_root().expect("vendored fixtures");
    HeifFile::from_vec(fixture_bytes(&root, "still-image-grid-2x2")).unwrap()
}

fn all_samples_are(frame: &oxideav_heif::HeifFrame, v: u8) -> bool {
    frame.planes.iter().all(|p| p.data.iter().all(|b| *b == v))
}

/// (a) The preferred implementation refuses at construction: the next
/// one decodes. Preference is the capability priority, not the order
/// of registration.
#[test]
fn construction_refusal_falls_through_to_the_next_implementation() {
    refusing_stub!(HW, hw, "stub bridge: no session");
    stub!(SW, sw, Behaviour::Paint(77));
    let mut reg = CodecRegistry::new();
    // Registered last, preferred by priority.
    add(&mut reg, "h265_sw_stub", 100, false, sw);
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    let f = still();
    let node = build_primary_graph(&f).unwrap();
    let got = ItemDecoder::with_registry(&reg)
        .decode_coded(&f, &node)
        .unwrap();
    assert!(all_samples_are(&got, 77));
    assert_eq!((HW.built(), SW.built(), SW.packets()), (1, 1, 1));
}

/// (b) The preferred implementation constructs, then fails on the
/// item's packet: the next one gets the same packet from the start and
/// the picture is its own.
#[test]
fn first_packet_failure_falls_through_and_the_picture_is_the_fallbacks() {
    stub!(
        HW,
        hw,
        Behaviour::RejectUnsupported("stub bridge: declined")
    );
    stub!(SW, sw, Behaviour::Paint(33));
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    add(&mut reg, "h265_sw_stub", 100, false, sw);
    let f = still();
    let node = build_primary_graph(&f).unwrap();
    let got = ItemDecoder::with_registry(&reg)
        .decode_coded(&f, &node)
        .unwrap();
    assert!(all_samples_are(&got, 33));
    assert_eq!((HW.built(), HW.packets()), (1, 1));
    assert_eq!((SW.built(), SW.packets()), (1, 1));
}

/// (b') An implementation that takes the packet and yields no picture
/// has not decoded the item either.
#[test]
fn an_implementation_without_a_picture_falls_through() {
    stub!(HW, hw, Behaviour::NoPicture);
    stub!(SW, sw, Behaviour::Real);
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    add(&mut reg, "h265_sw_stub", 100, false, sw);
    let f = still();
    let node = build_primary_graph(&f).unwrap();
    let got = ItemDecoder::with_registry(&reg)
        .decode_coded(&f, &node)
        .unwrap();
    assert_eq!(got, ItemDecoder::direct().decode_coded(&f, &node).unwrap());
    assert_eq!((HW.packets(), SW.packets()), (1, 1));
}

/// (c) The preferred implementation decodes: no other is constructed,
/// and the item is decoded once.
#[test]
fn success_constructs_no_other_implementation() {
    stub!(FIRST, first, Behaviour::Real);
    stub!(SECOND, second, Behaviour::Paint(1));
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_second", 100, false, second);
    add(&mut reg, "h265_first", 10, false, first);
    let f = still();
    let node = build_primary_graph(&f).unwrap();
    let got = ItemDecoder::with_registry(&reg)
        .decode_coded(&f, &node)
        .unwrap();
    assert_eq!(got, ItemDecoder::direct().decode_coded(&f, &node).unwrap());
    assert_eq!((FIRST.built(), FIRST.packets()), (1, 1));
    assert_eq!((SECOND.built(), SECOND.packets()), (0, 0));
}

/// (d) Every implementation fails: the error is the software
/// implementation's, wherever the hardware one ranks — the verdict on
/// a file does not depend on the bridges the host has.
#[test]
fn when_all_fail_the_software_implementations_error_is_reported() {
    stub!(
        HW,
        hw,
        Behaviour::RejectUnsupported("stub bridge: declined")
    );
    stub!(
        SW,
        sw,
        Behaviour::RejectInvalid("stub software: broken stream")
    );
    refusing_stub!(HW2, hw2, "stub bridge 2: no session");
    let f = still();
    let node = build_primary_graph(&f).unwrap();
    // Hardware preferred, hardware least preferred, and both at once.
    for hw_priorities in [&[10][..], &[200][..], &[10, 200][..]] {
        let mut reg = CodecRegistry::new();
        for p in hw_priorities {
            add(&mut reg, "h265_hw_stub", *p, true, hw);
        }
        add(&mut reg, "h265_sw_stub", 100, false, sw);
        add(&mut reg, "h265_hw2_stub", 300, true, hw2);
        let err = ItemDecoder::with_registry(&reg)
            .decode_coded(&f, &node)
            .unwrap_err();
        match &err {
            HeifError::InvalidData(m) => {
                assert!(m.contains("stub software: broken stream"), "{m}")
            }
            other => panic!("{hw_priorities:?}: {other:?}"),
        }
        // The same verdict as on a host without the bridges.
        let mut alone = CodecRegistry::new();
        add(&mut alone, "h265_sw_stub", 100, false, sw);
        let lone = ItemDecoder::with_registry(&alone)
            .decode_coded(&f, &node)
            .unwrap_err();
        assert_eq!(err.to_string(), lone.to_string());
        assert_eq!(
            err.to_string(),
            ItemDecoder::with_registry(&reg)
                .without_hardware()
                .decode_coded(&f, &node)
                .unwrap_err()
                .to_string()
        );
    }
    // Only hardware registered: the least preferred one's error.
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_hw2_stub", 300, true, hw2);
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    match ItemDecoder::with_registry(&reg)
        .decode_coded(&f, &node)
        .unwrap_err()
    {
        HeifError::Unsupported(m) => assert!(m.contains("stub bridge 2: no session"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Nothing left once hardware is excluded: no decoder for the codec.
    assert!(matches!(
        ItemDecoder::with_registry(&reg)
            .without_hardware()
            .decode_coded(&f, &node),
        Err(HeifError::Unsupported(_))
    ));
}

/// An implementation that fails after it produced a picture of the
/// item is not swapped mid-item: its error stands.
#[test]
fn a_failure_after_a_picture_is_final() {
    stub!(FIRST, first, Behaviour::FailAfterPicture);
    stub!(SECOND, second, Behaviour::Real);
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_first", 10, true, first);
    add(&mut reg, "h265_second", 100, false, second);
    let f = still();
    let node = build_primary_graph(&f).unwrap();
    match ItemDecoder::with_registry(&reg)
        .decode_coded(&f, &node)
        .unwrap_err()
    {
        HeifError::InvalidData(m) => assert!(m.contains("broke after a picture"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(SECOND.built(), 0);
}

/// `without_hardware` drops the hardware-flagged implementations.
#[test]
fn without_hardware_skips_hardware_implementations() {
    stub!(HW, hw, Behaviour::Paint(9));
    stub!(SW, sw, Behaviour::Paint(5));
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    add(&mut reg, "h265_sw_stub", 100, false, sw);
    let f = still();
    let node = build_primary_graph(&f).unwrap();
    let d = ItemDecoder::with_registry(&reg);
    assert!(!d.hardware_excluded());
    assert!(all_samples_are(&d.decode_coded(&f, &node).unwrap(), 9));
    let d = d.without_hardware();
    assert!(d.hardware_excluded());
    assert!(all_samples_are(&d.decode_coded(&f, &node).unwrap(), 5));
    assert_eq!((HW.built(), SW.built()), (1, 1));
}

/// (e) A grid whose preferred implementation fails on one tile only:
/// that tile alone is decoded by the next implementation, the others
/// stay on the preferred one, and the picture is the reference one.
#[test]
fn grid_tile_refused_by_the_preferred_implementation_alone_falls_back() {
    stub!(HW, hw, Behaviour::RejectNth(3));
    stub!(SW, sw, Behaviour::Real);
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    add(&mut reg, "h265_sw_stub", 100, false, sw);
    let f = grid();
    let want = decode_primary(&f, ItemDecoder::direct()).unwrap();
    let got = decode_primary(&f, ItemDecoder::with_registry(&reg)).unwrap();
    assert_eq!(got.frame, want.frame);
    // Four tiles: all offered to the preferred implementation, the
    // third one decoded by the other.
    assert_eq!((HW.built(), HW.packets()), (4, 4));
    assert_eq!((SW.built(), SW.packets()), (1, 1));
}

/// A grid whose preferred implementation refuses every tile: it is
/// asked for the first tile only; the implementation that decoded
/// that tile goes first for the rest. With a thread budget every
/// worker may have asked it once before the first tile completed.
#[test]
fn grid_remembers_the_implementation_that_decoded_the_first_tile() {
    stub!(
        HW,
        hw,
        Behaviour::RejectUnsupported("stub bridge: declined")
    );
    stub!(SW, sw, Behaviour::Real);
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    add(&mut reg, "h265_sw_stub", 100, false, sw);
    let f = grid();
    let want = decode_primary(&f, ItemDecoder::direct()).unwrap();
    let got = decode_primary(&f, ItemDecoder::with_registry(&reg)).unwrap();
    assert_eq!(got.frame, want.frame);
    assert_eq!((HW.built(), HW.packets()), (1, 1));
    assert_eq!((SW.built(), SW.packets()), (4, 4));

    let threads = 4;
    let got = decode_primary(&f, ItemDecoder::with_registry(&reg).with_threads(threads)).unwrap();
    assert_eq!(got.frame, want.frame);
    assert!(
        (2..=1 + threads).contains(&HW.packets()),
        "{}",
        HW.packets()
    );
    assert_eq!(SW.packets(), 8);
}

/// The remembered implementation still falls back on its own, and the
/// error of a grid no implementation decodes is the software one's.
#[test]
fn grid_error_is_the_software_implementations_whatever_was_remembered() {
    // Tile 1: hardware declines, software decodes (and is remembered).
    // Tile 2: software's second packet is refused, hardware declines.
    stub!(
        HW,
        hw,
        Behaviour::RejectUnsupported("stub bridge: declined")
    );
    stub!(SW, sw, Behaviour::RejectNth(2));
    let mut reg = CodecRegistry::new();
    add(&mut reg, "h265_hw_stub", 10, true, hw);
    add(&mut reg, "h265_sw_stub", 100, false, sw);
    let f = grid();
    match decode_primary(&f, ItemDecoder::with_registry(&reg)).unwrap_err() {
        HeifError::InvalidData(m) => assert!(m.contains("stub: not this one"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Hardware was asked for both tiles: first for tile 1, after the
    // remembered software implementation for tile 2.
    assert_eq!((HW.packets(), SW.packets()), (2, 2));
}
