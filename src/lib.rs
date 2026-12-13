//! oxideav-heif — HEIF / HEIC / MIAF image container (ISO/IEC 23008-12,
//! ISO/IEC 23000-22) for the oxideav framework.
//!
//! This crate owns the *container*: the ISOBMFF box tree, the `meta`
//! item model (items, locations, references, properties, entity
//! groups), derived images (`grid` / `iovl` / `iden`), auxiliaries
//! (alpha / depth), thumbnails, Exif / XMP / ICC metadata and the
//! `moov` image-sequence tracks. It never decodes an HEVC, AV1, AVC
//! or VVC bitstream itself — coded items are handed to `oxideav-h265`
//! / `oxideav-av1` / `oxideav-h264` / `oxideav-h266` when the
//! default-on `registry` feature is enabled.
//!
//! # Layers
//!
//! * [`boxes`] — bounds-checked ISOBMFF box reader / writer helpers.
//! * [`ftyp`] — brands and the container probe.
//! * [`meta`] — the `meta` box tree model.
//! * [`file`](mod@file) — [`HeifFile`]: whole-file parse + item payload
//!   resolution across all three `iloc` construction methods.
//! * [`props`] — the typed item-property surface (`ispe`, `pixi`,
//!   `colr`, `pasp`, `clap`, `irot`, `imir`, `iscl`, `auxC`, `hvcC`,
//!   `av1C`, `clli`, `mdcv`, `cclv`, `amve`, `rloc`, `lsel`, `a1op`,
//!   `a1lx`, `rref`, `crtt`, `mdft`, `udes`, `altt`) with the §6.5.1
//!   descriptive / transformative / essential semantics.
//! * [`hvcc`] / [`av1c`] / [`avcc`] / [`lhvc`] / [`vvcc`] — the decoder
//!   configuration records (`vvcc` also holds the Amd 2 compact VVC
//!   record of `vvi3` low-overhead files).
//! * [`derived`] — `grid` / `iovl` / `iden` descriptors and the bounded
//!   derivation graph ([`derived::build_graph`]).
//! * [`miaf`] — MIAF constraints as typed checks ([`miaf::check`]).
//! * [`image`] — the crate-local planar frame ([`HeifFrame`]) the
//!   composition layer works on; bridged to `VideoFrame` with `registry`.
//! * [`gainmap`] — ISO 21496-1 gain-map metadata (`tmap` payload) and
//!   the opt-in application producing the alternate rendition.
//! * [`compose`] — pixel composition: grid / overlay / identity
//!   derivations, `clap` / `irot` / `imir`, alpha attachment.
//! * [`sequence`] — `moov` / `trak` / `stbl` image-sequence tracks
//!   (sample tables, visual sample entries, `ccst`, the §7.2.1 matrix).
#![cfg_attr(
    feature = "registry",
    doc = r#"
* [`decode`](mod@decode) (`registry`) — coded items → pixels through
  `oxideav-h265` / `oxideav-av1` / `oxideav-h264` / `oxideav-h266`
  ([`decode::ItemDecoder`]) and the whole-image driver
  ([`decode::decode_item`] → [`DecodedImage`]).
* [`vvcdec`] (`registry`) — the VVC item decoder over
  `oxideav-h266`'s stream decoder and the Annex B → `vvcC` + item
  data split the encoder uses.
* [`demux`] (`registry`) — the framework [`Demuxer`](oxideav_core::Demuxer)
  (still stream + sequence tracks) and the `"heif"` codec.
* [`registry`] (`registry`) — [`register`] / the `oxideav_core::register!`
  entry point, probe priority, extension hints.
"#
)]
//! * [`writer`] — [`HeifWriter`] (MIAF-conformant still files from coded
//!   payloads) and [`SequenceWriter`] (`msf1` image sequences).
#![cfg_attr(
    feature = "registry",
    doc = r#"
* [`encode`](mod@encode) (`registry`) — pixels → HEVC / AV1 items through the
  oxideav encoders ([`encode::encode_still`]) and the `"heif"`
  framework [`Encoder`](oxideav_core::Encoder).
* [`mux`] (`registry`) — the framework [`Muxer`](oxideav_core::Muxer)
  writing image sequences from coded packets.
"#
)]
//!
//! The standalone build handles structure, item bytes and composition.
//! Enable `registry` for codec-backed pixel decoding and encoding.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod api;
pub mod av1c;
pub mod avcc;
pub mod boxes;
pub mod cenc;
pub mod compose;
pub mod derived;
pub mod error;
pub mod file;
pub mod ftyp;
pub mod gainmap;
pub mod hvcc;
pub mod image;
pub mod layout;
pub mod lhvc;
pub mod meta;
pub mod miaf;
pub mod mini;
pub mod pixel_transform;
pub mod props;
pub mod rgb;
pub mod sequence;
pub mod tiled;
pub mod vvcc;
#[cfg(feature = "registry")]
pub mod vvcdec;
pub mod writer;

#[cfg(feature = "registry")]
pub mod api_registry;
#[cfg(feature = "registry")]
pub mod decode;
#[cfg(feature = "registry")]
pub mod demux;
#[cfg(feature = "registry")]
pub mod encode;
#[cfg(feature = "registry")]
pub mod mux;
#[cfg(feature = "registry")]
pub mod registry;
#[cfg(feature = "registry")]
mod stream_params;

pub use api::{
    ColorInfo, ColorRange, DecodeOptions, Frame, HeifImage, ImageInfo, Metadata, Palette,
    PartialDecode, PixelFormat, RgbImage, RgbaImage, SkippedEntry, UnsignalledColour, info,
    info_of, probe,
};
pub use av1c::Av1Config;
pub use avcc::AvcConfig;
pub use derived::{
    GridDescriptor, ImageKind, ImageNode, OverlayDescriptor, build_graph, build_primary_graph,
};
pub use error::{Error, HeifError, Result};
pub use file::{HeifFile, HeifFileRef};
pub use ftyp::{BrandClass, FileType};
pub use gainmap::{GainMapMetadata, LinearRgbImage, apply_gain_map};
pub use hvcc::HevcConfig;
#[allow(deprecated)]
pub use image::HeifPlane;
pub use image::{Chroma, HeifFrame, HeifPixelFormat, Plane};
pub use lhvc::{LhevcConfig, OperatingPoints};
pub use meta::{
    EntityGroup, Extent, ItemInfo, ItemLocation, ItemReference, Meta, PropertyAssociation,
    RawProperty,
};
pub use miaf::{MiafProfile, MiafReport, MiafViolation};

#[cfg(feature = "registry")]
pub use api_registry::{
    blobs_of_metadata, decode, decode_all, decode_all_partial, decode_all_with, decode_bands_with,
    decode_file, decode_file_item, decode_from, decode_rgb8, decode_rgba8, decode_with, encode,
    encode_all, encode_owned, encode_rgb8, encode_rgba8, encode_to, metadata_of_blobs,
};
#[cfg(feature = "registry")]
pub use decode::{
    BandedDecode, DecodedImage, ItemDecoder, decode_item, decode_item_bands, decode_primary,
    decode_primary_bands,
};
#[cfg(feature = "registry")]
pub use demux::{HeifCodec, HeifDecoderOptions, HeifDemuxer, make_decoder};
#[cfg(feature = "registry")]
pub use encode::{
    EncodeOptions, HeifEncoder, HeifEncoderOptions, StillCodec, encode_still,
    encode_still_minimized, make_encoder,
};
#[cfg(feature = "registry")]
pub use mux::{HeifSequenceMuxer, open_muxer};
pub use props::{
    AuxC, AuxKind, Clap, Colr, CropRect, Imir, Irot, Ispe, ItemProperties, Pasp, Pixi, Property,
    PropertyEntry,
};
#[cfg(feature = "registry")]
#[doc(hidden)]
pub use registry::__oxideav_entry;
#[cfg(feature = "registry")]
pub use registry::{register, register_codecs, register_containers};
pub use rgb::{RgbImage16, to_rgb};
pub use sequence::{Movie, Sample, SampleEntry, Track};
pub use vvcc::{CompactVvcConfig, VvcConfig, VvcPtlRecord};
pub use writer::{
    HeifWriter, SequenceAlphaTrack, SequenceMetadataTrack, SequenceSample, SequenceWriter,
};

/// Parse a HEIF file held in memory. Direct entry point of the
/// standalone container surface; see [`HeifFile`] for what it exposes.
pub fn parse(bytes: &[u8]) -> Result<HeifFile> {
    HeifFile::parse(bytes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn empty_input_is_rejected() {
        assert!(super::parse(b"").is_err());
    }
}
