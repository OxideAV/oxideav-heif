//! HEIF / MIAF file writer (standalone).
//!
//! [`HeifWriter`] assembles a MIAF-conformant still-image file from
//! already-coded item payloads: coded images (`hvc1` / `av01` / …
//! with their decoder-configuration property), derived images
//! (`grid` / `iovl` / `iden`), auxiliaries (alpha / depth via `auxl`
//! and `auxC`), thumbnails (`thmb`), Exif / XMP metadata items
//! (`cdsc`), ICC / `nclx` colour, and transformative properties. The
//! emitted layout follows MIAF §7.2.1:
//!
//! ```text
//! ftyp                 major brand + compatible brands (auto-selected)
//! meta (v0)
//!   hdlr 'pict'
//!   pitm               primary item
//!   iinf / infe v2|v3  (v3 when an id exceeds 16 bits)
//!   iref v0|v1         dimg / thmb / auxl / cdsc / prem / base
//!   iprp
//!     ipco             property boxes, one entry per distinct box (shared by every item carrying it)
//!     ipma             one row per item, essential flags kept
//!   iloc v1            cm 0 (mdat) for coded + metadata items,
//!                      cm 1 (idat) for derived items
//!   idat               derived-item bodies
//! mdat                 thumbnails + metadata first, then the primary
//!                      item's data, then everything else (§7.2.1.13)
//! ```
//!
//! [`SequenceWriter`] emits an image-sequence file (`msf1` / `hevc`):
//! a `pict` track with one `hvc1` / `av01` sample entry (`hvcC` /
//! `av1C` + `ccst`) and a flat sample table, plus a `meta` still for
//! the cover image (§7.1 recommends one).
//!
//! Coded payloads come from the caller; with the `registry` feature
//! the `encode` module produces them through the oxideav encoders.

use crate::boxes::FourCc;
use crate::boxes::write::{boxed, full_boxed, push_box};
use crate::derived::{GridDescriptor, OverlayDescriptor};
use crate::error::{HeifError, Result};
use crate::file::HeifFile;
use crate::ftyp::{
    BRAND_AVIF, BRAND_AVIS, BRAND_HEIC, BRAND_HEIX, BRAND_HEVC, BRAND_HEVX, BRAND_ISO8, BRAND_MIAF,
    BRAND_MIF1, BRAND_MSF1, BRAND_TMAP, BRAND_VVIC, BRAND_VVIS,
};
use crate::meta::{
    ITEM_TYPE_AV01, ITEM_TYPE_EXIF, ITEM_TYPE_GRID, ITEM_TYPE_HVC1, ITEM_TYPE_IDEN, ITEM_TYPE_IOVL,
    ITEM_TYPE_MIME, ITEM_TYPE_VVC1, reference,
};
use crate::miaf::{MiafProfile, check};
use crate::props::{AUX_URN_ALPHA, AUX_URN_DEPTH, AuxC, Property, write::property_box};
use std::collections::{HashMap, HashSet};

#[doc(hidden)]
/// How an item's body is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemBody {
    /// Coded image data (`mdat`, construction method 0).
    Coded(Vec<u8>),
    /// A `grid` descriptor (`idat`, construction method 1).
    Grid(GridDescriptor),
    /// An `iovl` descriptor (`idat`, construction method 1).
    Overlay(OverlayDescriptor),
    /// An `iden` item (no body).
    Identity,
    /// A metadata item body (Exif block / XMP packet, `mdat`).
    Metadata(Vec<u8>),
    /// A `tmap` `ToneMapImage` body (`idat`, construction method 1).
    ToneMap(Vec<u8>),
    /// A `cfen` `ColourFormatEnhancement` body (`idat`).
    ColourFormatEnhancement(crate::derived::ColourFormatEnhancement),
    /// A coded image item stored as several `iloc` extents (`mdat`,
    /// construction method 0) — the shape of a `cexg` item (HEIF Amd
    /// 1:2025 §6.5.41), every extent one independently decodable tile.
    CodedExtents(Vec<Vec<u8>>),
    /// A `tili` tiled image item (HEIF Amd 2:2026 §6.11): the packed
    /// tile data + offset table (`mdat`, addressed through a `deti`
    /// data reference), the `deti` entry `(flags, payload)` and the
    /// tiles' properties (written to `ipco`, associated through the
    /// `tilC`'s `TileItemPropertyAssociationBox`).
    Tiled {
        /// Tile data followed by the `TiledImageOffsetTable`.
        data: Vec<u8>,
        /// `deti` FullBox flags + body.
        deti: (u32, Vec<u8>),
        /// `tile_item_type`.
        tile_item_type: FourCc,
        /// Properties of every tile, in association order.
        tile_properties: Vec<(Property, bool)>,
    },
    /// A `tili` tiled image item whose tiles are external HEIF files
    /// (HEIF Amd 2:2026 §6.11.2, `external_tiles_urls = 1`): no data in
    /// this file, the `deti` entry `(flags, payload)` carrying the URL
    /// template the item's `iloc` entry points at.
    ExternalTiled {
        /// `deti` FullBox flags + body.
        deti: (u32, Vec<u8>),
    },
    /// A `sato` `PixelTransform` body (`idat`, construction method 1).
    PixelTransform(crate::pixel_transform::PixelTransform),
}

#[doc(hidden)]
/// One item queued for writing.
#[derive(Clone, Debug)]
pub struct WriterItem {
    /// `item_ID`.
    pub id: u32,
    /// `item_type`.
    pub item_type: FourCc,
    /// `item_name`.
    pub name: String,
    /// `content_type` (for `mime` items).
    pub content_type: Option<String>,
    /// `content_encoding` (for `mime` items; `"deflate"` on a deflated
    /// XMP packet — the body is written as given).
    pub content_encoding: Option<String>,
    /// Hidden flag (`infe` flags bit 0).
    pub hidden: bool,
    /// Body.
    pub body: ItemBody,
    /// Properties in association order with their essential flags.
    pub properties: Vec<(Property, bool)>,
}

/// A queued entity group: `(grouping_type, group_id, flags, entity ids,
/// payload after the ids)`.
type QueuedGroup = (FourCc, u32, u32, Vec<u32>, Vec<u8>);

/// One `iloc` item entry being laid out: `(item id, construction
/// method, extents as (offset, length))`.
type IlocEntry = (u32, u8, Vec<(u64, u64)>);

/// Builder for a still-image / image-collection file.
#[derive(Clone, Debug, Default)]
pub struct HeifWriter {
    items: Vec<WriterItem>,
    references: Vec<(FourCc, u32, Vec<u32>)>,
    entity_groups: Vec<QueuedGroup>,
    primary: Option<u32>,
    next_id: u32,
    major_brand: Option<FourCc>,
    compatible_brands: Option<Vec<FourCc>>,
    /// Protected items: `(item id, the payload of the item's `sinf`
    /// protection scheme information box)`.
    protections: Vec<(u32, Vec<u8>)>,
    /// A coded image item without an `nclx` colour property was
    /// imported from a file that does not declare `miaf`: its colour
    /// is what its bitstream says (ISO/IEC 14496-12 §12.1.5.1).
    /// Declaring `miaf` would give it the MIAF §7.3.6.4 default
    /// instead — another range for an HEVC / AVC picture without the
    /// range flag — so the auto-selected brands leave `miaf` out.
    bitstream_coloured_import: bool,
}

impl HeifWriter {
    /// Empty writer; item ids are assigned from 1.
    pub fn new() -> Self {
        Self {
            next_id: 1,
            ..Self::default()
        }
    }

    /// Override the brands (otherwise selected from the item types:
    /// `heic` / `heix` for HEVC, `avif` for AV1, `vvic` for VVC (HEIF
    /// L.4.1), `mif1` + `miaf` always).
    pub fn with_brands(mut self, major: FourCc, compatible: Vec<FourCc>) -> Self {
        self.major_brand = Some(major);
        self.compatible_brands = Some(compatible);
        self
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Add a coded image item; returns its id.
    pub fn add_coded_item(
        &mut self,
        item_type: FourCc,
        data: Vec<u8>,
        properties: Vec<(Property, bool)>,
    ) -> u32 {
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::Coded(data),
            properties,
        });
        id
    }

    /// Add a `cfen` colour format enhancement derived item (HEIF Amd
    /// 1:2025 §6.6.2.5) over `inputs` `(item id, channel_id)` in
    /// reference order; `properties` shall carry `pixi`, `ispe` and an
    /// `nclx` `colr`. Inputs after the first are marked hidden
    /// (§6.6.2.5.1). Packed inputs go through
    /// [`Self::add_colour_format_enhancement_inputs`].
    pub fn add_colour_format_enhancement(
        &mut self,
        inputs: &[(u32, u8)],
        properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        let inputs: Vec<(u32, crate::derived::CfenInput)> = inputs
            .iter()
            .map(|(id, c)| (*id, crate::derived::CfenInput::Channel(*c)))
            .collect();
        self.add_colour_format_enhancement_inputs(&inputs, properties)
    }

    /// Add a `cfen` item over `inputs` `(item id, channel entry)` in
    /// reference order — an unpacked channel or a packed layout
    /// (`CfenInput::Packed`, the picture cut per Amd 2:2026 §6.6.2.5.3;
    /// [`crate::compose::pack_colour_format_channels`] builds such a
    /// picture). `properties` shall carry `pixi`, `ispe` and an `nclx`
    /// `colr`; inputs after the first are marked hidden.
    pub fn add_colour_format_enhancement_inputs(
        &mut self,
        inputs: &[(u32, crate::derived::CfenInput)],
        properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        if inputs.is_empty() {
            return Err(HeifError::invalid("cfen: at least one input"));
        }
        for (_, e) in inputs {
            if let crate::derived::CfenInput::Packed {
                cols,
                rows,
                hor_guard_band_mul2,
                ver_guard_band_mul2,
                channels,
            } = e
            {
                if !(1..=8).contains(cols)
                    || !(1..=8).contains(rows)
                    || *hor_guard_band_mul2 > 31
                    || *ver_guard_band_mul2 > 31
                {
                    return Err(HeifError::invalid(
                        "cfen: packed layout needs 1..=8 columns / rows and guard bands below 32",
                    ));
                }
                if channels.len() != *cols as usize * *rows as usize {
                    return Err(HeifError::invalid(format!(
                        "cfen: {} packed_channel_id values for a {cols}x{rows} layout",
                        channels.len()
                    )));
                }
            }
        }
        let body = crate::derived::ColourFormatEnhancement {
            inputs: inputs.iter().map(|(_, e)| e.clone()).collect(),
        };
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: crate::meta::ITEM_TYPE_CFEN,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::ColourFormatEnhancement(body),
            properties,
        });
        for (k, (input, _)) in inputs.iter().enumerate() {
            if k > 0 {
                self.set_hidden(*input, true);
            }
        }
        self.add_reference(
            crate::derived::DIMG,
            id,
            inputs.iter().map(|(i, _)| *i).collect(),
        );
        Ok(id)
    }

    /// Add a `sato` pixel transform derived item (HEIF 4th edition WD
    /// §6.6.2.6) over `inputs` (the `dimg` targets, 1..=32, in the order
    /// the expression's input tokens number them). `properties` shall
    /// carry `pixi` (the output depth the results are clamped to) and
    /// `ispe`, as every input shall (§6.6.2.6.1: same dimensions,
    /// channels, chroma layout and colour information).
    pub fn add_pixel_transform(
        &mut self,
        inputs: &[u32],
        transform: crate::pixel_transform::PixelTransform,
        properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        if inputs.is_empty() || inputs.len() > 32 {
            return Err(HeifError::invalid(format!(
                "sato: {} inputs (1..=32)",
                inputs.len()
            )));
        }
        if transform.inputs_read() as usize > inputs.len() {
            return Err(HeifError::invalid(format!(
                "sato: the expression reads input {} of {}",
                transform.inputs_read(),
                inputs.len()
            )));
        }
        let has = |f: fn(&Property) -> bool| properties.iter().any(|(p, _)| f(p));
        if !has(|p| matches!(p, Property::Pixi(_))) || !has(|p| matches!(p, Property::Ispe(_))) {
            return Err(HeifError::invalid(
                "sato: the item shall carry pixi and ispe (§6.6.2.6.1)",
            ));
        }
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: crate::meta::ITEM_TYPE_SATO,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::PixelTransform(transform),
            properties,
        });
        self.add_reference(crate::derived::DIMG, id, inputs.to_vec());
        Ok(id)
    }

    /// Add a coded image item whose picture is `rows × columns`
    /// independently decodable tiles of `tile_width × tile_height`,
    /// one `iloc` extent each in row-major order, described by a `cexg`
    /// property (HEIF Amd 1:2025 §6.5.41; the tiles decode under the
    /// item's own decoder configuration). `properties` must carry the
    /// configuration and the `ispe`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_constrained_extents_item(
        &mut self,
        item_type: FourCc,
        rows: u32,
        columns: u32,
        tile_width: u32,
        tile_height: u32,
        tiles: Vec<Vec<u8>>,
        mut properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        if rows == 0 || columns == 0 || tiles.len() as u64 != rows as u64 * columns as u64 {
            return Err(HeifError::invalid(format!(
                "constrained extents: {} tiles for {columns}x{rows}",
                tiles.len()
            )));
        }
        if rows > 65_536 || columns > 65_536 {
            return Err(HeifError::invalid(
                "constrained extents: more than 65536 rows or columns",
            ));
        }
        let large_fields = tile_width > u16::MAX as u32 || tile_height > u16::MAX as u32;
        // cexg is descriptive: it precedes any transformative property.
        let first_transform = properties
            .iter()
            .position(|(p, _)| p.is_transformative())
            .unwrap_or(properties.len());
        properties.insert(
            first_transform,
            (
                Property::Cexg(crate::props::Cexg {
                    rows,
                    columns,
                    tile_width,
                    tile_height,
                    large_fields,
                    extent_config: None,
                }),
                false,
            ),
        );
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::CodedExtents(tiles),
            properties,
        });
        Ok(id)
    }

    /// Add a `tili` tiled image item (HEIF Amd 2:2026 §6.11) of
    /// `width × height` pixels cut into `tile_width × tile_height`
    /// tiles: `tiles` are the coded tile payloads in row-major order
    /// (`None` = an empty tile; the count must be `ceil(w / tw) ×
    /// ceil(h / th)`), each a picture of `tile_item_type` decodable under
    /// `tile_properties` (decoder configuration first). The tiles are
    /// stored back to back followed by the offset table (32-bit offsets
    /// and sizes) and addressed through a `deti` data reference; the
    /// item carries `tilC` + `ispe` + `properties`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_tiled_item(
        &mut self,
        width: u32,
        height: u32,
        tile_width: u32,
        tile_height: u32,
        tile_item_type: FourCc,
        tiles: Vec<Option<Vec<u8>>>,
        tile_properties: Vec<(Property, bool)>,
        properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        if tile_width == 0 || tile_height == 0 || width == 0 || height == 0 {
            return Err(HeifError::invalid("tiled item: zero dimension"));
        }
        let expect = width.div_ceil(tile_width) as u64 * height.div_ceil(tile_height) as u64;
        if tiles.len() as u64 != expect {
            return Err(HeifError::invalid(format!(
                "tiled item: {} tiles for a {}x{} image of {}x{} tiles ({expect} expected)",
                tiles.len(),
                width,
                height,
                tile_width,
                tile_height
            )));
        }
        let (data, _entry, deti) = crate::tiled::DataEntryTiledItem::pack_tiles(&tiles)?;
        let mut props = vec![
            (
                Property::TilC(crate::props::TilC {
                    tile_width,
                    tile_height,
                    extra_dimensions: Vec::new(),
                    // The association indices are assigned when the
                    // ipco is laid out.
                    in_file_tiles: Some((tile_item_type, Vec::new())),
                }),
                true,
            ),
            (Property::Ispe(crate::props::Ispe { width, height }), false),
        ];
        props.extend(properties);
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: crate::meta::ITEM_TYPE_TILI,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::Tiled {
                data,
                deti,
                tile_item_type,
                tile_properties,
            },
            properties: props,
        });
        Ok(id)
    }

    /// Add a `tili` tiled image item (HEIF Amd 2:2026 §6.11) of
    /// `width × height` pixels whose `tile_width × tile_height` tiles
    /// are external HEIF files addressed by `tiles`' URL template
    /// (§6.11.5.3; [`ExternalTiles::url`](crate::tiled::ExternalTiles::url)
    /// gives each tile's URL). Each tile file holds its tile as its only
    /// image item, with its own properties, under the `pict` handler
    /// and without entity groups (§6.11.2) — a [`HeifWriter`] file with
    /// one coded item is one. The item carries `tilC` (no
    /// `tile_item_type` / `tipa`: §6.11.3.2 leaves them to the tile
    /// files) + `ispe` + `properties`; its `iloc` entry points at the
    /// `deti` entry with one zero-length extent (no data lives in this
    /// file; ISO/IEC 14496-12 §8.11.3.3 requires an extent_count of 1
    /// or more). A directory layout must give every directory at least
    /// one tile (§6.11.5.3: NumTiles / (directoryIDend −
    /// directoryIDstart) tiles each).
    pub fn add_external_tiled_item(
        &mut self,
        width: u32,
        height: u32,
        tile_width: u32,
        tile_height: u32,
        tiles: crate::tiled::ExternalTiles,
        properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        if tile_width == 0 || tile_height == 0 || width == 0 || height == 0 {
            return Err(HeifError::invalid("tiled item: zero dimension"));
        }
        let n = width.div_ceil(tile_width) as u64 * height.div_ceil(tile_height) as u64;
        let n =
            u32::try_from(n).map_err(|_| HeifError::exhausted(format!("tiled item: {n} tiles")))?;
        // Every tile must have a URL: the directory and tile-ID rules
        // are checked on the last tile (the first overflow / the
        // undefined directory split surface there).
        tiles.url(n as u64 - 1, n as u64)?;
        let deti = crate::tiled::DataEntryTiledItem::external_entry(n, &tiles)?;
        let mut props = vec![
            (
                Property::TilC(crate::props::TilC {
                    tile_width,
                    tile_height,
                    extra_dimensions: Vec::new(),
                    in_file_tiles: None,
                }),
                true,
            ),
            (Property::Ispe(crate::props::Ispe { width, height }), false),
        ];
        props.extend(properties);
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: crate::meta::ITEM_TYPE_TILI,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::ExternalTiled { deti },
            properties: props,
        });
        Ok(id)
    }

    /// Add a `grid` derived item over `tiles` (row-major); an `ispe`
    /// of the output size is added automatically when absent.
    pub fn add_grid(
        &mut self,
        desc: GridDescriptor,
        tiles: &[u32],
        mut properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        // HEIF §6.6.2.3: one or more input images, rows_minus_one /
        // columns_minus_one one byte each, a canvas the tiles cover.
        if desc.rows == 0 || desc.columns == 0 || desc.rows > 256 || desc.columns > 256 {
            return Err(HeifError::invalid(format!(
                "grid: {}x{} layout (1..=256 rows and columns)",
                desc.rows, desc.columns
            )));
        }
        if desc.output_width == 0 || desc.output_height == 0 {
            return Err(HeifError::invalid("grid: zero output size"));
        }
        if tiles.len() != desc.tile_count() {
            return Err(HeifError::invalid(format!(
                "grid: {} tiles for a {}x{} layout",
                tiles.len(),
                desc.rows,
                desc.columns
            )));
        }
        ensure_ispe(&mut properties, desc.output_width, desc.output_height);
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: ITEM_TYPE_GRID,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::Grid(desc),
            properties,
        });
        self.references.push((reference::DIMG, id, tiles.to_vec()));
        Ok(id)
    }

    /// Add an `iovl` derived item over `inputs` (bottom-most first).
    pub fn add_overlay(
        &mut self,
        desc: OverlayDescriptor,
        inputs: &[u32],
        mut properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        // HEIF §6.6.2.2: one or more input images on a canvas.
        if inputs.is_empty() {
            return Err(HeifError::invalid("iovl: no input images"));
        }
        if desc.output_width == 0 || desc.output_height == 0 {
            return Err(HeifError::invalid("iovl: zero output size"));
        }
        if inputs.len() != desc.offsets.len() {
            return Err(HeifError::invalid(format!(
                "iovl: {} inputs for {} offsets",
                inputs.len(),
                desc.offsets.len()
            )));
        }
        ensure_ispe(&mut properties, desc.output_width, desc.output_height);
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: ITEM_TYPE_IOVL,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::Overlay(desc),
            properties,
        });
        self.references.push((reference::DIMG, id, inputs.to_vec()));
        Ok(id)
    }

    /// Add an `iden` derived item over `input` carrying `properties`
    /// (typically `ispe` + transformative properties).
    pub fn add_identity(&mut self, input: u32, properties: Vec<(Property, bool)>) -> u32 {
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: ITEM_TYPE_IDEN,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::Identity,
            properties,
        });
        self.references.push((reference::DIMG, id, vec![input]));
        id
    }

    /// Add a `tmap` tone-map derived item (HEIF Amd 1 §6.6.2.4) over
    /// `base` and `gain_map` with the ISO 21496-1 `metadata`:
    /// `alternate_colr` is the reconstructed (HDR) image's colour
    /// information, written as the item's essential `colr`; an `ispe`
    /// of the base's size is added when `properties` carries none (the
    /// output size equals the base's, 21496-1 §6.2.2). The gain map is
    /// marked hidden, the `tmap` brand joins the compatible brands, and
    /// an `altr` entity group `[tmap, base]` is added so readers
    /// without tone-map support fall back to the base (NOTE 1). The
    /// caller keeps the primary item choice (the clause's example uses
    /// the base) and may add `pixi` / `clli` hints in `properties`.
    pub fn add_tone_map(
        &mut self,
        base: u32,
        gain_map: u32,
        metadata: &crate::gainmap::GainMapMetadata,
        alternate_colr: Property,
        mut properties: Vec<(Property, bool)>,
    ) -> Result<u32> {
        if !matches!(alternate_colr, Property::Colr(_)) {
            return Err(HeifError::invalid("tmap: alternate_colr must be a colr"));
        }
        let base_ispe = self
            .items
            .iter()
            .find(|i| i.id == base)
            .and_then(|i| {
                i.properties.iter().find_map(|(p, _)| match p {
                    Property::Ispe(v) => Some(*v),
                    _ => None,
                })
            })
            .ok_or_else(|| HeifError::invalid("tmap: base item was not added or has no ispe"))?;
        if !self.items.iter().any(|i| i.id == gain_map) {
            return Err(HeifError::invalid("tmap: gain map item was not added"));
        }
        ensure_ispe(&mut properties, base_ispe.width, base_ispe.height);
        properties.insert(1, (alternate_colr, true));
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: crate::meta::ITEM_TYPE_TMAP,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::ToneMap(metadata.serialize_tmap_body()),
            properties,
        });
        self.references
            .push((reference::DIMG, id, vec![base, gain_map]));
        self.set_hidden(gain_map, true);
        let group_id = self.alloc_id();
        self.add_entity_group(*b"altr", group_id, vec![id, base]);
        Ok(id)
    }

    /// Add a thumbnail (a coded item) of `master`.
    pub fn add_thumbnail(
        &mut self,
        master: u32,
        item_type: FourCc,
        data: Vec<u8>,
        properties: Vec<(Property, bool)>,
    ) -> u32 {
        let id = self.add_coded_item(item_type, data, properties);
        self.references.push((reference::THMB, id, vec![master]));
        id
    }

    /// Add an alpha auxiliary (a coded item) of `master`. An `auxC`
    /// with the codec-independent alpha URN is added when `properties`
    /// carries none; `premultiplied` adds the `prem` reference. The
    /// auxiliary is a hidden item, except under `premultiplied`: the
    /// platform reader of one major vendor refuses a `prem` master
    /// whose alpha auxiliary is hidden (measured, `tests/live_matrix.rs`),
    /// and HEIF §6.4.2 leaves hiding an auxiliary to the writer.
    pub fn add_alpha(
        &mut self,
        master: u32,
        item_type: FourCc,
        data: Vec<u8>,
        mut properties: Vec<(Property, bool)>,
        premultiplied: bool,
    ) -> u32 {
        if !properties
            .iter()
            .any(|(p, _)| matches!(p, Property::AuxC(_)))
        {
            properties.push((
                Property::AuxC(AuxC {
                    aux_type: AUX_URN_ALPHA.into(),
                    aux_subtype: Vec::new(),
                }),
                false,
            ));
        }
        let id = self.add_coded_item(item_type, data, properties);
        self.items.last_mut().expect("just pushed").hidden = !premultiplied;
        self.references.push((reference::AUXL, id, vec![master]));
        if premultiplied {
            self.references.push((reference::PREM, master, vec![id]));
        }
        id
    }

    /// Add a depth-map auxiliary (a coded item) of `master`.
    pub fn add_depth(
        &mut self,
        master: u32,
        item_type: FourCc,
        data: Vec<u8>,
        mut properties: Vec<(Property, bool)>,
    ) -> u32 {
        if !properties
            .iter()
            .any(|(p, _)| matches!(p, Property::AuxC(_)))
        {
            properties.push((
                Property::AuxC(AuxC {
                    aux_type: AUX_URN_DEPTH.into(),
                    aux_subtype: Vec::new(),
                }),
                false,
            ));
        }
        let id = self.add_coded_item(item_type, data, properties);
        self.items.last_mut().expect("just pushed").hidden = true;
        self.references.push((reference::AUXL, id, vec![master]));
        id
    }

    /// Add an Exif metadata item describing `image`. `tiff` is the
    /// Exif payload starting at the TIFF header; the HEIF offset word
    /// (Annex A.2.1) is prepended.
    pub fn add_exif(&mut self, image: u32, tiff: &[u8]) -> u32 {
        let mut body = 0u32.to_be_bytes().to_vec();
        body.extend_from_slice(tiff);
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type: ITEM_TYPE_EXIF,
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::Metadata(body),
            properties: Vec::new(),
        });
        self.references.push((reference::CDSC, id, vec![image]));
        id
    }

    /// Add an Exif metadata item from a complete item body — the
    /// `exif_tiff_header_offset` word already in place (Annex A.2.1),
    /// as read back from another file or built by the caller.
    pub fn add_exif_raw(&mut self, image: u32, body: Vec<u8>) -> u32 {
        self.add_metadata_item(image, ITEM_TYPE_EXIF, None, body)
    }

    /// Add an XMP metadata item (`mime` / `application/rdf+xml`).
    pub fn add_xmp(&mut self, image: u32, xmp: &str) -> u32 {
        self.add_xmp_bytes(image, xmp.as_bytes().to_vec())
    }

    /// Add an XMP metadata item from its packet bytes (any encoding —
    /// Annex A.3 only requires the `application/rdf+xml` content
    /// type, so a packet that is not UTF-8 is written as is).
    pub fn add_xmp_bytes(&mut self, image: u32, packet: Vec<u8>) -> u32 {
        self.add_metadata_item(image, ITEM_TYPE_MIME, Some("application/rdf+xml"), packet)
    }

    /// Add a metadata item of any type (`Exif`, `mime` with a content
    /// type, `uri ` …) describing `image` through a `cdsc` reference;
    /// the body is written verbatim.
    pub fn add_metadata_item(
        &mut self,
        image: u32,
        item_type: FourCc,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> u32 {
        let id = self.alloc_id();
        self.items.push(WriterItem {
            id,
            item_type,
            name: String::new(),
            content_type: content_type.map(str::to_owned),
            content_encoding: None,
            hidden: false,
            body: ItemBody::Metadata(body),
            properties: Vec::new(),
        });
        self.references.push((reference::CDSC, id, vec![image]));
        id
    }

    /// Set an item's `infe` `item_name` (a UTF-8 string, written
    /// null-terminated; interior NULs are dropped).
    pub fn set_item_name(&mut self, id: u32, name: &str) {
        if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
            it.name = name.chars().filter(|c| *c != '\0').collect();
        }
    }

    /// Protect coded item `id` with Common Encryption (ISO/IEC 23001-7
    /// Amd 1 §8.3 / §8.4): its body is encrypted under `scheme`
    /// (`cenc` / `cens` / `cbc1` / `cbcs`) with the keys of `ienc`, the
    /// IVs and subsamples of `aux` and the caller's `cipher`
    /// ([`crate::cenc::encrypt`] — the crate ships no cipher and holds
    /// no key), the item gains the essential `ienc` property and the
    /// file an `ipro` entry naming the scheme. The auxiliary data is
    /// written as an `auxi` item (`aux_info_type_parameter` 0: the
    /// single-key form, 1: the multiple-key form) with an essential
    /// `iaux`, referenced by `auxr`; its id is returned — `None` when
    /// the data is empty (one constant-IV key over the whole item).
    /// NAL-structured items leave their length fields and headers
    /// clear through subsamples ([`crate::cenc::nal_subsamples`]).
    /// Refused: an item that is not a single coded body or is already
    /// protected, a constant IV under a counter scheme (§8.3.1), a
    /// pattern under `cenc` / `cbc1`, anything `encrypt` or the
    /// auxiliary-data form refuses.
    pub fn protect_item(
        &mut self,
        id: u32,
        scheme: FourCc,
        ienc: crate::cenc::ItemEncryption,
        aux: &crate::cenc::CencAuxData,
        aux_info_type_parameter: u32,
        cipher: &dyn crate::cenc::BlockCipher,
    ) -> Result<Option<u32>> {
        use crate::cenc::{SCHEME_CBC1, SCHEME_CENC, SCHEME_CENS};
        if self.protections.iter().any(|(i, _)| *i == id) {
            return Err(HeifError::invalid(format!(
                "writer: item {id} is already protected"
            )));
        }
        let counter_mode = scheme == SCHEME_CENC || scheme == SCHEME_CENS;
        if counter_mode && ienc.keys.iter().any(|k| k.constant_iv.is_some()) {
            return Err(HeifError::invalid(
                "writer: a constant IV shall not be used with counter-mode encryption \
                 (ISO/IEC 23001-7 Amd 1 §8.3.1)",
            ));
        }
        if (scheme == SCHEME_CENC || scheme == SCHEME_CBC1)
            && (ienc.crypt_byte_block, ienc.skip_byte_block) != (0, 0)
        {
            return Err(HeifError::invalid(
                "writer: the cenc / cbc1 schemes have no pattern (ienc version 0)",
            ));
        }
        let aux_bytes = aux.to_bytes(&ienc, aux_info_type_parameter)?;
        let item = self
            .items
            .iter_mut()
            .find(|i| i.id == id)
            .ok_or_else(|| HeifError::invalid(format!("writer: item {id} was not added")))?;
        let ItemBody::Coded(body) = &mut item.body else {
            return Err(HeifError::unsupported(format!(
                "writer: item {id} is not a single coded body"
            )));
        };
        *body = crate::cenc::encrypt(scheme, &ienc, aux, body, cipher)?;
        item.properties.push((Property::Ienc(ienc), true));
        let mut schm = scheme.to_vec();
        schm.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        self.protections
            .push((id, full_boxed(b"schm", 0, 0, &schm)));
        if aux_bytes.is_empty() {
            return Ok(None);
        }
        let aux_id = self.alloc_id();
        self.items.push(WriterItem {
            id: aux_id,
            item_type: *b"auxi",
            name: String::new(),
            content_type: None,
            content_encoding: None,
            hidden: false,
            body: ItemBody::Metadata(aux_bytes),
            properties: vec![(
                Property::Iaux(crate::cenc::ItemAuxInfo::new(
                    scheme,
                    aux_info_type_parameter,
                )),
                true,
            )],
        });
        self.references.push((*b"auxr", id, vec![aux_id]));
        Ok(Some(aux_id))
    }

    /// Add an arbitrary item reference.
    pub fn add_reference(&mut self, reference_type: FourCc, from: u32, to: Vec<u32>) {
        self.references.push((reference_type, from, to));
    }

    /// Add an entity group (`altr`, `brst`, …) with `flags = 0`.
    pub fn add_entity_group(&mut self, grouping_type: FourCc, group_id: u32, entities: Vec<u32>) {
        self.add_entity_group_with_flags(grouping_type, group_id, 0, entities);
    }

    /// Add an entity group carrying `EntityToGroupBox` flags (a
    /// 24-bit FullBox field whose meaning is per grouping type).
    pub fn add_entity_group_with_flags(
        &mut self,
        grouping_type: FourCc,
        group_id: u32,
        flags: u32,
        entities: Vec<u32>,
    ) {
        self.entity_groups.push((
            grouping_type,
            group_id,
            flags & 0x00ff_ffff,
            entities,
            Vec::new(),
        ));
    }

    /// Add an entity group whose `EntityToGroupBox` carries a
    /// grouping-type-specific extension after `entity_id[]` (`payload`;
    /// e.g. the `pymd` tile sizes or the `rgpa` area).
    pub fn add_entity_group_with_payload(
        &mut self,
        grouping_type: FourCc,
        group_id: u32,
        flags: u32,
        entities: Vec<u32>,
        payload: Vec<u8>,
    ) {
        self.entity_groups.push((
            grouping_type,
            group_id,
            flags & 0x00ff_ffff,
            entities,
            payload,
        ));
    }

    /// Add an image pyramid group (HEIF Amd 1:2025 §6.8.12): `layers`
    /// from the lowest-resolution overview to the base image; the tile
    /// sizes are written per layer, as one constant entry when they
    /// all agree, or left to derivation when `tile_sizes` is empty.
    pub fn add_pyramid(&mut self, group_id: u32, layers: Vec<u32>, tile_sizes: &[(u32, u32)]) {
        let mut flags = 0;
        let mut payload = Vec::new();
        if !tile_sizes.is_empty() {
            flags |= crate::meta::PyramidInfo::FLAG_TILE_INFO_PRESENT;
            let constant = tile_sizes.iter().all(|t| *t == tile_sizes[0]);
            let n = if constant {
                flags |= crate::meta::PyramidInfo::FLAG_TILE_INFO_CONSTANT;
                1
            } else {
                layers.len()
            };
            for i in 0..n {
                let (x, y) = tile_sizes.get(i).copied().unwrap_or(tile_sizes[0]);
                payload.extend_from_slice(&x.to_be_bytes());
                payload.extend_from_slice(&y.to_be_bytes());
            }
        }
        self.add_entity_group_with_payload(*b"pymd", group_id, flags, layers, payload);
    }

    /// Add a stereo pair with monoscopic fallback (HEIF Amd 1:2025
    /// §6.8.11): `[left, right, fallback]` with the fallback position
    /// in `flags & 3`.
    pub fn add_stereo_with_fallback(
        &mut self,
        group_id: u32,
        left: u32,
        right: u32,
        fallback: u32,
        position: crate::meta::StereoFallbackPosition,
    ) {
        use crate::meta::StereoFallbackPosition as P;
        let flags = match position {
            P::Unspecified => 0,
            P::Left => 1,
            P::Right => 2,
            P::Centre => 3,
        };
        self.add_entity_group_with_flags(*b"stem", group_id, flags, vec![left, right, fallback]);
    }

    /// A union of regions group (`unrg`, HEIF Amd 2:2026 §11.3.5.1)
    /// over region items that all describe one image.
    pub fn add_region_union(&mut self, group_id: u32, regions: Vec<u32>) {
        self.add_entity_group(*b"unrg", group_id, regions);
    }

    /// A compound region group (`corg`, HEIF Amd 2:2026 §11.3.5.2):
    /// `main` logically includes `parts` (at least one).
    pub fn add_compound_region(&mut self, group_id: u32, main: u32, parts: Vec<u32>) {
        let mut ids = Vec::with_capacity(parts.len() + 1);
        ids.push(main);
        ids.extend(parts);
        self.add_entity_group(*b"corg", group_id, ids);
    }

    /// Mark an item hidden (`infe` flags bit 0).
    pub fn set_hidden(&mut self, id: u32, hidden: bool) {
        if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
            it.hidden = hidden;
        }
    }

    /// Set the primary item.
    pub fn set_primary(&mut self, id: u32) {
        self.primary = Some(id);
    }

    /// The items queued so far.
    pub fn items(&self) -> &[WriterItem] {
        &self.items
    }

    /// Import image item `id` of a parsed `file` — with everything it
    /// needs to display as it did there: its derivation inputs (`dimg`,
    /// recursively), its auxiliaries (`auxl`), thumbnails (`thmb`) and
    /// metadata items (`cdsc`: Exif / XMP / any `mime` or `uri `
    /// item), its decoding dependencies (the `exbl` external base layer
    /// of an `lhv1` item, the `pred` references of a predictively coded
    /// item), the members of every `altr` group it is in (a `tmap`
    /// alternate and its gain map come along with their base), every
    /// reference among the imported items (`prem`, `base`, … included)
    /// and every entity group whose members were all imported (an
    /// `altr` group with at least two imported members is kept with
    /// those). Bodies are copied byte for byte (a multi-extent coded
    /// item keeps its extents — `cexg`), properties re-typed through
    /// [`Property::parse`] (unknown boxes verbatim), the hidden flags
    /// and item names kept; ids are re-assigned. Returns the new id of
    /// `id`; the items are added in the order the source lists them
    /// (`iinf`). A `tili` tiled item comes along with its tile data, `deti`
    /// entry and tile properties (in-file tiles; external tiles are a
    /// typed refusal). A protected item is imported as it is — the
    /// encrypted body, the `ienc` property, the `sinf` of its `ipro`
    /// entry byte for byte and the auxiliary information item behind
    /// its `auxr` reference (with its `iaux`) — so the re-muxed file
    /// decrypts under the same keys; no cipher is involved. The caller
    /// chooses the primary. An HEVC tile item (`hvt1`, B.2.5) brings
    /// the HEVC image item its `tbas` reference names and the tile
    /// items its `dpnd` references name.
    pub fn import_item<D: AsRef<[u8]>>(&mut self, file: &HeifFile<D>, id: u32) -> Result<u32> {
        Ok(self.import_items(file, &[id])?[0])
    }

    /// [`Self::import_item`] for several items of one file at once:
    /// what two of them share — a tile of two grids, the alpha plane
    /// of several masters, the picture behind a set of tile items — is
    /// imported once, and an entity group is kept when all its members
    /// are among the imported items (a `brst` burst, a `ster` pair, a
    /// `pymd` pyramid). Returns the new ids in the order of `ids`; an
    /// id given twice maps to the same item.
    pub fn import_items<D: AsRef<[u8]>>(
        &mut self,
        file: &HeifFile<D>,
        ids: &[u32],
    ) -> Result<Vec<u32>> {
        use std::collections::BTreeMap;
        let meta = file.meta()?;
        let mut map: BTreeMap<u32, u32> = BTreeMap::new();
        // What the items need: their inputs, and the items that
        // describe or accompany them.
        let mut wanted: HashSet<u32> = HashSet::new();
        let mut work: Vec<u32> = ids.to_vec();
        while let Some(src) = work.pop() {
            if !wanted.insert(src) {
                continue;
            }
            let info = meta
                .item(src)
                .ok_or_else(|| HeifError::invalid(format!("import: item {src} is not in iinf")))?;
            if info.protection_index != 0 {
                // The auxiliary information item of a protected item.
                work.extend(meta.references_from(src, b"auxr"));
            }
            work.extend(meta.references_from(src, &reference::DIMG));
            // Decoding dependencies: the external base layer of an
            // `lhv1` item (HEIF B.2.2.1.3 `exbl`) and the items a
            // predictively coded item is predicted from (§6.4.9 `pred`).
            work.extend(meta.references_from(src, &reference::EXBL));
            work.extend(meta.references_from(src, &reference::PRED));
            // An HEVC tile item is read out of the picture its `tbas`
            // names (B.2.5, §6.5.7); its dependent slice segments
            // belong to the slice of the tile item `dpnd` names.
            work.extend(meta.references_from(src, &reference::TBAS));
            work.extend(meta.references_from(src, &reference::DPND));
            for t in [reference::AUXL, reference::THMB, reference::CDSC] {
                work.extend(meta.references_to(src, &t));
            }
            for g in meta.groups_containing(src, b"altr") {
                // An entity may be a track (MIAF §7.3.11.2: an image
                // and a track as alternates); only items are imported.
                work.extend(
                    g.entity_ids
                        .iter()
                        .copied()
                        .filter(|e| meta.item(*e).is_some()),
                );
            }
        }
        // Imported in the order the source lists them (`iinf`), so the
        // collection reads in the same order and a re-mux of the
        // written file writes the same file.
        for info in meta.items.iter().filter(|i| wanted.contains(&i.id)) {
            let src = info.id;
            if map.contains_key(&src) {
                // A second `infe` for an id already imported.
                continue;
            }
            // A protected item (ISO/IEC 14496-12 §8.11.5, 23001-7
            // Amd 1 §8.3 / §8.4) travels as it is: the body still
            // encrypted, its `ienc` among the properties, the `sinf`
            // of its `ipro` entry byte for byte, and (below) the
            // auxiliary information item its `auxr` reference names.
            let protection = match info.protection_index {
                0 => None,
                n => Some(
                    meta.protection_scheme(src)
                        .ok_or_else(|| {
                            HeifError::invalid(format!(
                                "import: item {src} names protection scheme {n} of {}",
                                meta.protection_schemes.len()
                            ))
                        })?
                        .raw
                        .clone(),
                ),
            };
            let dimg = meta.references_from(src, &reference::DIMG);
            let body = match info.item_type {
                // A tiled item (Amd 2 §6.11): its data (tiles + offset
                // table, offsets relative to that data) verbatim, the
                // `deti` entry as written, the tiles' properties
                // resolved from the tilC's associations — the writer
                // re-interns them and rewrites the indices.
                _ if info.is_tiled_image() => {
                    let loc = meta.location(src).ok_or_else(|| {
                        HeifError::invalid(format!("import: tili item {src} has no iloc entry"))
                    })?;
                    let dref = match loc.data_reference_index {
                        0 => None,
                        n => meta.data_references.get(n as usize - 1),
                    }
                    .filter(|d| &d.entry_type == b"deti")
                    .ok_or_else(|| {
                        HeifError::invalid(format!(
                            "import: tili item {src}: data_reference_index {} does not name a deti entry",
                            loc.data_reference_index
                        ))
                    })?;
                    let tilc = meta
                        .properties_of(src)
                        .into_iter()
                        .find_map(|(_, raw, _)| match Property::parse(raw) {
                            Ok(Property::TilC(t)) => Some(t),
                            _ => None,
                        })
                        .ok_or_else(|| {
                            HeifError::invalid(format!("import: tili item {src} without a tilC"))
                        })?;
                    if !dref.self_contained {
                        // External tiles: the URL template travels as
                        // written; the tile files are not this file's.
                        ItemBody::ExternalTiled {
                            deti: (dref.flags, dref.payload.clone()),
                        }
                    } else {
                        let Some((tile_item_type, assoc)) = tilc.in_file_tiles else {
                            return Err(HeifError::invalid(format!(
                                "import: tili item {src}: in-file tiles but the tilC has no tile_item_type"
                            )));
                        };
                        let tile_properties = assoc
                            .iter()
                            .filter(|(_, idx)| *idx != 0)
                            .map(|(essential, idx)| {
                                let raw = meta.properties.get(*idx as usize - 1).ok_or_else(|| {
                                HeifError::invalid(format!(
                                    "import: tili item {src}: tipa names property {idx} of {}",
                                    meta.properties.len()
                                ))
                            })?;
                                Ok((Property::parse(raw)?, *essential))
                            })
                            .collect::<Result<Vec<_>>>()?;
                        ItemBody::Tiled {
                            data: file.item_data_owned(src)?,
                            deti: (dref.flags, dref.payload.clone()),
                            tile_item_type,
                            tile_properties,
                        }
                    }
                }
                ITEM_TYPE_GRID => ItemBody::Grid(GridDescriptor::parse(&file.item_data(src)?)?),
                ITEM_TYPE_IOVL => {
                    ItemBody::Overlay(OverlayDescriptor::parse(&file.item_data(src)?, dimg.len())?)
                }
                ITEM_TYPE_IDEN => ItemBody::Identity,
                crate::meta::ITEM_TYPE_TMAP => ItemBody::ToneMap(file.item_data_owned(src)?),
                crate::meta::ITEM_TYPE_SATO => {
                    ItemBody::PixelTransform(crate::pixel_transform::PixelTransform::parse(
                        &file.item_data(src)?,
                        dimg.len(),
                    )?)
                }
                crate::meta::ITEM_TYPE_CFEN => ItemBody::ColourFormatEnhancement(
                    crate::derived::ColourFormatEnhancement::parse(
                        &file.item_data(src)?,
                        dimg.len(),
                    )?,
                ),
                _ if !info.is_image() => ItemBody::Metadata(file.item_data_owned(src)?),
                _ => match file.item_extents(src) {
                    Ok(extents) if extents.len() > 1 => {
                        ItemBody::CodedExtents(extents.iter().map(|e| e.to_vec()).collect())
                    }
                    Ok(extents) => ItemBody::Coded(extents.concat()),
                    // Construction method 2 (an item built from other
                    // items' extents) resolves to one body.
                    Err(_) => ItemBody::Coded(file.item_data_owned(src)?),
                },
            };
            let mut properties = meta
                .properties_of(src)
                .into_iter()
                .map(|(_, raw, essential)| Ok((Property::parse(raw)?, essential)))
                .collect::<Result<Vec<_>>>()?;
            // A coded image without an `nclx` colour property is shown
            // by what its file is (see `UnsignalledColour`); the file
            // written here may be another kind.
            if matches!(body, ItemBody::Coded(_) | ItemBody::CodedExtents(_))
                && info.is_image()
                && !properties
                    .iter()
                    .any(|(p, _)| matches!(p, Property::Colr(crate::props::Colr::Nclx { .. })))
            {
                if !file.file_type.has_brand(&BRAND_MIAF) {
                    // Its bitstream's description stands; `miaf` would
                    // replace it.
                    self.bitstream_coloured_import = true;
                } else if !properties
                    .iter()
                    .any(|(p, _)| matches!(p, Property::Colr(_)))
                {
                    // In a MIAF file the item has the default property
                    // of MIAF §7.3.6.4: written out, it holds whether
                    // or not the new file can declare `miaf`. (Next to
                    // an ICC profile the pair would need the other
                    // form, HEIF §6.5.5; such an item is left as it
                    // is.)
                    properties.insert(0, (Property::Colr(crate::props::Colr::MIAF_DEFAULT), false));
                }
            }
            let new_id = self.alloc_id();
            self.items.push(WriterItem {
                id: new_id,
                item_type: info.item_type,
                name: info.name.clone(),
                content_type: info.content_type.clone(),
                content_encoding: info.content_encoding.clone(),
                hidden: info.is_hidden(),
                body,
                properties,
            });
            map.insert(src, new_id);
            if let Some(sinf) = protection {
                self.protections.push((new_id, sinf));
            }
        }
        // References among the imported items, in file order.
        for r in &meta.references {
            let Some(from) = map.get(&r.from_item_id) else {
                continue;
            };
            let to: Vec<u32> = r
                .to_item_ids
                .iter()
                .filter_map(|t| map.get(t).copied())
                .collect();
            if to.is_empty() {
                continue;
            }
            // Only whole derivations are meaningful; the closure above
            // imported every input, so a partial `dimg` cannot occur.
            self.references.push((r.reference_type, *from, to));
        }
        for g in &meta.entity_groups {
            let mapped: Vec<u32> = g
                .entity_ids
                .iter()
                .filter_map(|e| map.get(e).copied())
                .collect();
            let whole = mapped.len() == g.entity_ids.len();
            let alternates = &g.grouping_type == b"altr" && mapped.len() >= 2;
            if mapped.is_empty() || !(whole || alternates) {
                continue;
            }
            let gid = self.alloc_id();
            self.entity_groups.push((
                g.grouping_type,
                gid,
                g.flags & 0x00ff_ffff,
                mapped,
                g.payload.clone(),
            ));
        }
        ids.iter()
            .map(|id| {
                map.get(id)
                    .copied()
                    .ok_or_else(|| HeifError::invalid(format!("import: item {id} is not in iinf")))
            })
            .collect()
    }

    /// A writer holding the whole image collection of one file: every
    /// displayable image item ([`crate::meta::Meta::display_order`], each `altr`
    /// group with all its members) and the primary item, with
    /// everything they need ([`Self::import_items`] — shared inputs
    /// once, the groups among them kept), in the source's order, the
    /// source's primary as the primary. The collection of a file
    /// written from one writes the same bytes. Items no displayable
    /// image reaches (an orphan hidden item, a metadata item
    /// describing nothing) are left behind, and so are the file's
    /// image-sequence tracks, which are not items.
    pub fn from_collection<B: AsRef<[u8]>>(bytes: B) -> Result<Self> {
        let f = HeifFile::parse_borrowed(bytes.as_ref())?;
        let meta = f.meta()?;
        let primary = f.primary_item()?.id;
        let mut roots = vec![primary];
        let mut listed: HashSet<u32> = HashSet::from([primary]);
        for entry in meta.display_order() {
            for id in entry {
                // An `altr` entity may be a track; only items are imported.
                if meta.item(id).is_some() && listed.insert(id) {
                    roots.push(id);
                }
            }
        }
        let mut w = Self::new();
        let ids = w.import_items(&f, &roots)?;
        w.set_primary(ids[0]);
        Ok(w)
    }

    /// A writer holding the primary images of `files` (every one a
    /// HEIF-family file this crate reads — a low-overhead `mini` file
    /// included) as an image collection: each primary with everything
    /// it needs ([`Self::import_item`]), the first file's as the
    /// primary of the collection, the others in order. Each image keeps
    /// its own Exif / XMP / ICC items, so a burst stays per-picture;
    /// the brands follow the items ([`Self::selected_brands`]'s rule,
    /// truthfully).
    pub fn from_files<B: AsRef<[u8]>>(files: &[B]) -> Result<Self> {
        let mut w = Self::new();
        for (i, bytes) in files.iter().enumerate() {
            let f = HeifFile::parse_borrowed(bytes.as_ref())?;
            let primary = f.primary_item()?.id;
            let id = w.import_item(&f, primary)?;
            if i == 0 {
                w.set_primary(id);
            }
        }
        Ok(w)
    }

    fn selected_brands(&self) -> (FourCc, Vec<FourCc>) {
        // HEIF Amd 1 §10.2.6: 'tmap' shall be among the compatible
        // brands whenever a tone-map derived item is present — also
        // under a caller's brand override.
        let has_tmap = self
            .items
            .iter()
            .any(|i| matches!(i.body, ItemBody::ToneMap(_)));
        if let (Some(m), Some(c)) = (self.major_brand, &self.compatible_brands) {
            let mut c = c.clone();
            if has_tmap && !c.contains(&BRAND_TMAP) {
                c.push(BRAND_TMAP);
            }
            return (m, c);
        }
        let mut compat = vec![BRAND_MIF1];
        let mut major = BRAND_MIF1;
        let has = |t: &FourCc| self.items.iter().any(|i| &i.item_type == t);
        if has(&ITEM_TYPE_HVC1) {
            // heix when any HEVC item is above 8 bits or not 4:2:0.
            let heix = self.items.iter().any(|i| {
                i.properties.iter().any(|(p, _)| match p {
                    Property::HvcC(h) => h.bit_depth_luma() > 8 || h.chroma_format_idc != 1,
                    _ => false,
                })
            });
            major = if heix { BRAND_HEIX } else { BRAND_HEIC };
            compat.push(major);
        }
        if has(&ITEM_TYPE_AV01) {
            if major == BRAND_MIF1 {
                major = BRAND_AVIF;
            }
            compat.push(BRAND_AVIF);
        }
        if has(&ITEM_TYPE_VVC1) {
            // HEIF L.4.1.2: `vvic` among the compatible brands (with
            // `mif1`); the major brand when no other codec claims it.
            if major == BRAND_MIF1 {
                major = BRAND_VVIC;
            }
            compat.push(BRAND_VVIC);
        }
        if has(&crate::meta::ITEM_TYPE_AVC1) {
            // HEIF E.4.1.2: `avci` with `mif1`; the major brand when no
            // other codec claims it.
            if major == BRAND_MIF1 {
                major = crate::ftyp::BRAND_AVCI;
            }
            compat.push(crate::ftyp::BRAND_AVCI);
        }
        compat.push(BRAND_MIAF);
        if has_tmap {
            compat.push(BRAND_TMAP);
        }
        (major, compat)
    }

    /// The coding format every coded image the primary item's
    /// derivation reaches is in (the primary itself when coded): the
    /// family whose MIAF profile brands the file may claim (MIAF §7.3.2:
    /// a listed profile needs a conforming image among the primary and
    /// its alternates). `None` when the chain mixes codings, holds a
    /// layered (`lhv1`) item (§8.3 single-layer) or reaches no coded
    /// image.
    fn primary_coding_family(&self) -> Option<FourCc> {
        let primary = self.primary?;
        // `dimg` closure of the primary (not the auxiliaries: an alpha
        // plane is not the image the profile is about).
        let chain = self.closure_of(primary, false);
        let mut family: Option<FourCc> = None;
        for it in self.items.iter().filter(|i| chain.contains(&i.id)) {
            if !matches!(it.body, ItemBody::Coded(_) | ItemBody::CodedExtents(_)) {
                continue;
            }
            match family {
                None => family = Some(it.item_type),
                Some(f) if f == it.item_type => {}
                Some(_) => return None,
            }
        }
        family
    }

    /// The MIAF profiles (Annex A) a file whose primary coding family is
    /// `family` could conform to, lowest first.
    fn profile_candidates(family: FourCc) -> &'static [MiafProfile] {
        match &family {
            b"hvc1" | b"hev1" => &[
                MiafProfile::HevcBasic,
                MiafProfile::HevcAdvanced,
                MiafProfile::HevcExtended,
            ],
            b"av01" => &[MiafProfile::Av1Basic, MiafProfile::Av1Advanced],
            b"avc1" => &[MiafProfile::AvcBasic],
            _ => &[],
        }
    }

    /// The brands written: the caller's override as given (plus the
    /// `tmap` rule), otherwise the auto-selected set with `miaf` kept
    /// only when the file passes the §7 / §8 general requirements and
    /// every Annex A profile brand (`MiHB` / `MiHA` / `MiHE`, `MA1B` /
    /// `MA1A`, `MiAB`) the file satisfies for its primary's coding
    /// family. `probe` builds a header-only file (ftyp + meta) for a
    /// candidate `ftyp`; the MIAF checks never read coded data, so the
    /// verdict on the probe is the verdict on the file.
    fn final_brands(&self, probe: impl Fn(&[u8]) -> Vec<u8>) -> (FourCc, Vec<FourCc>) {
        let (major, mut compat) = self.selected_brands();
        if self.major_brand.is_some() && self.compatible_brands.is_some() {
            return (major, compat);
        }
        if self.bitstream_coloured_import {
            // The brand would change what the imported pictures look
            // like (see the field).
            compat.retain(|b| b != &BRAND_MIAF);
            return (major, compat);
        }
        let candidates = self
            .primary_coding_family()
            .map(Self::profile_candidates)
            .unwrap_or(&[]);
        let mut with_candidates = compat.clone();
        with_candidates.extend(candidates.iter().map(|p| p.brand()));
        let ftyp = crate::ftyp::FileType {
            box_type: *b"ftyp",
            major_brand: major,
            minor_version: 0,
            compatible_brands: with_candidates,
        }
        .to_box();
        let bytes = probe(&ftyp);
        let Ok(file) = crate::file::HeifFile::parse_borrowed(&bytes) else {
            // A header this crate cannot re-read is not a MIAF file.
            compat.retain(|b| b != &BRAND_MIAF);
            return (major, compat);
        };
        let conforms = |p: MiafProfile| match check(&file, p) {
            Ok(rep) => rep.is_conformant(),
            Err(_) => false,
        };
        if !conforms(MiafProfile::Miaf) {
            compat.retain(|b| b != &BRAND_MIAF);
            return (major, compat);
        }
        // Keep `tmap` last, as the brand rule lists it.
        let tmap = compat.iter().position(|b| b == &BRAND_TMAP);
        let profiles: Vec<FourCc> = candidates
            .iter()
            .filter(|p| conforms(**p))
            .map(|p| p.brand())
            .collect();
        match tmap {
            Some(i) => {
                let tail = compat.split_off(i);
                compat.extend(profiles);
                compat.extend(tail);
            }
            None => compat.extend(profiles),
        }
        (major, compat)
    }

    /// Serialize the file.
    pub fn write_to_vec(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.payload_len() as usize + 4096);
        self.write_to(&mut out)?;
        Ok(out)
    }

    /// The bytes every item body contributes to `mdat` (a sizing hint).
    fn payload_len(&self) -> u64 {
        self.items
            .iter()
            .map(|it| match &it.body {
                ItemBody::Coded(d) | ItemBody::Metadata(d) => d.len() as u64,
                ItemBody::CodedExtents(tiles) => tiles.iter().map(|t| t.len() as u64).sum(),
                ItemBody::Tiled { data, .. } => data.len() as u64,
                _ => 0,
            })
            .sum()
    }

    /// Serialize the file to a sink: `ftyp`, `meta`, then `mdat` with
    /// every item body written straight from the queued items (no
    /// assembled copy of the payload exists on this side).
    pub fn write_to<W: std::io::Write>(&self, out: &mut W) -> Result<()> {
        self.write_to_inner(out, None)
    }

    /// `write_to` with `aliased` naming an item whose empty coded body
    /// is a placeholder the caller re-points afterwards (the
    /// [`SequenceWriter`] cover that aliases a track sample re-targets
    /// its `iloc` extent at the sample). Every other item must carry
    /// bytes: an `iloc` extent of length 0 means "to the end of the
    /// source" (ISO/IEC 14496-12 §8.11.3.2.4.3), so an empty body
    /// would be written as a claim over everything after it.
    fn write_to_inner<W: std::io::Write>(&self, out: &mut W, aliased: Option<u32>) -> Result<()> {
        self.validate(aliased)?;
        let primary = self.primary.expect("validated");
        let large_ids = self.items.iter().any(|i| i.id > 0xffff)
            || self
                .references
                .iter()
                .any(|(_, f, t)| *f > 0xffff || t.iter().any(|x| *x > 0xffff));

        // ── ipco / ipma. The `ipco` is a pool (ISO/IEC 14496-12
        // §8.11.14: an implicitly indexed list that every `ipma` row
        // indexes into), so each distinct property box is written once
        // and every item carrying it — the tiles of a grid, a master
        // and its thumbnail, the layers of an overlay — indexes the
        // same entry. Interning is by serialized bytes: two records
        // share an entry exactly when they would be byte-identical in
        // the file, decoder configurations included (a grid of 1 024
        // tiles coded alike carries one `hvcC` / `av1C`; a master and
        // an alpha auxiliary with different parameter sets keep their
        // own). Entries are 1-based.
        let mut ipco_boxes: Vec<Vec<u8>> = Vec::new();
        let mut interned: HashMap<Vec<u8>, u16> = HashMap::new();
        let mut ipma_rows: Vec<(u32, Vec<(u16, bool)>)> = Vec::new();
        let mut intern = |p: &Property| -> u16 {
            let bytes = property_box(p);
            if let Some(&idx) = interned.get(&bytes) {
                return idx;
            }
            ipco_boxes.push(bytes.clone());
            let idx = ipco_boxes.len() as u16;
            interned.insert(bytes, idx);
            idx
        };
        for it in &self.items {
            let mut row = Vec::new();
            // A tiled item's tile properties go into the ipco first; its
            // tilC then carries their indices.
            let tile_assoc: Option<(FourCc, Vec<(bool, u16)>)> = match &it.body {
                ItemBody::Tiled {
                    tile_item_type,
                    tile_properties,
                    ..
                } => Some((
                    *tile_item_type,
                    tile_properties
                        .iter()
                        .map(|(p, e)| (*e, intern(p)))
                        .collect(),
                )),
                _ => None,
            };
            for (p, essential) in &it.properties {
                let substituted;
                let p = match (p, &tile_assoc) {
                    (Property::TilC(t), Some(assoc)) => {
                        substituted = Property::TilC(crate::props::TilC {
                            in_file_tiles: Some(assoc.clone()),
                            ..t.clone()
                        });
                        &substituted
                    }
                    _ => p,
                };
                row.push((intern(p), *essential));
            }
            if !row.is_empty() {
                ipma_rows.push((it.id, row));
            }
        }
        if ipco_boxes.len() > 0x7fff {
            return Err(HeifError::exhausted("more than 32767 properties"));
        }
        ipma_rows.sort_by_key(|(id, _)| *id);
        let large_index = ipco_boxes.len() > 127;
        let mut ipco = Vec::new();
        for b in &ipco_boxes {
            ipco.extend_from_slice(b);
        }
        let mut ipma = (ipma_rows.len() as u32).to_be_bytes().to_vec();
        for (id, row) in &ipma_rows {
            if large_ids {
                ipma.extend_from_slice(&id.to_be_bytes());
            } else {
                ipma.extend_from_slice(&(*id as u16).to_be_bytes());
            }
            ipma.push(row.len() as u8);
            for (idx, essential) in row {
                if large_index {
                    ipma.extend_from_slice(&(((*essential as u16) << 15) | idx).to_be_bytes());
                } else {
                    ipma.push(((*essential as u8) << 7) | (*idx as u8));
                }
            }
        }
        let mut iprp_body = boxed(b"ipco", &ipco);
        iprp_body.extend(full_boxed(
            b"ipma",
            large_ids as u8,
            large_index as u32,
            &ipma,
        ));
        let iprp = boxed(b"iprp", &iprp_body);

        // ── hdlr / pitm / iinf / iref / grpl
        let mut hdlr_body = vec![0u8; 4];
        hdlr_body.extend_from_slice(b"pict");
        hdlr_body.extend_from_slice(&[0u8; 12]);
        hdlr_body.push(0);
        let hdlr = full_boxed(b"hdlr", 0, 0, &hdlr_body);
        let pitm = if large_ids {
            full_boxed(b"pitm", 1, 0, &primary.to_be_bytes())
        } else {
            full_boxed(b"pitm", 0, 0, &(primary as u16).to_be_bytes())
        };
        // ipro (ISO/IEC 14496-12 §8.11.5): one sinf per distinct
        // scheme; an item's item_protection_index is its 1-based entry.
        let mut schemes: Vec<&[u8]> = Vec::new();
        for (_, sinf) in &self.protections {
            if !schemes.contains(&sinf.as_slice()) {
                schemes.push(sinf);
            }
        }
        if schemes.len() > u16::MAX as usize {
            return Err(HeifError::exhausted(format!(
                "writer: {} protection schemes (ipro counts 16 bits)",
                schemes.len()
            )));
        }
        let ipro = if schemes.is_empty() {
            Vec::new()
        } else {
            let mut body = (schemes.len() as u16).to_be_bytes().to_vec();
            for sinf in &schemes {
                body.extend(boxed(b"sinf", sinf));
            }
            full_boxed(b"ipro", 0, 0, &body)
        };
        let protection_index = |id: u32| -> u16 {
            self.protections
                .iter()
                .find(|(i, _)| *i == id)
                .and_then(|(_, s)| schemes.iter().position(|x| *x == s.as_slice()))
                .map_or(0, |p| p as u16 + 1)
        };
        let mut infes = Vec::new();
        for it in &self.items {
            let mut b = Vec::new();
            let version = if large_ids { 3 } else { 2 };
            if large_ids {
                b.extend_from_slice(&it.id.to_be_bytes());
            } else {
                b.extend_from_slice(&(it.id as u16).to_be_bytes());
            }
            b.extend_from_slice(&protection_index(it.id).to_be_bytes());
            b.extend_from_slice(&it.item_type);
            b.extend_from_slice(it.name.as_bytes());
            b.push(0);
            if it.item_type == ITEM_TYPE_MIME {
                b.extend_from_slice(it.content_type.as_deref().unwrap_or("").as_bytes());
                b.push(0);
                if let Some(enc) = &it.content_encoding {
                    b.extend_from_slice(enc.as_bytes());
                    b.push(0);
                }
            }
            infes.push(full_boxed(b"infe", version, it.hidden as u32, &b));
        }
        let mut iinf_body = if large_ids {
            (self.items.len() as u32).to_be_bytes().to_vec()
        } else {
            (self.items.len() as u16).to_be_bytes().to_vec()
        };
        for i in &infes {
            iinf_body.extend_from_slice(i);
        }
        let iinf = full_boxed(b"iinf", large_ids as u8, 0, &iinf_body);
        let iref = if self.references.is_empty() {
            Vec::new()
        } else {
            let mut body = Vec::new();
            for (t, from, to) in &self.references {
                let mut b = Vec::new();
                if large_ids {
                    b.extend_from_slice(&from.to_be_bytes());
                } else {
                    b.extend_from_slice(&(*from as u16).to_be_bytes());
                }
                b.extend_from_slice(&(to.len() as u16).to_be_bytes());
                for x in to {
                    if large_ids {
                        b.extend_from_slice(&x.to_be_bytes());
                    } else {
                        b.extend_from_slice(&(*x as u16).to_be_bytes());
                    }
                }
                body.extend(boxed(t, &b));
            }
            full_boxed(b"iref", large_ids as u8, 0, &body)
        };
        let grpl = if self.entity_groups.is_empty() {
            Vec::new()
        } else {
            let mut body = Vec::new();
            for (t, gid, flags, ents, payload) in &self.entity_groups {
                let mut b = gid.to_be_bytes().to_vec();
                b.extend_from_slice(&(ents.len() as u32).to_be_bytes());
                for e in ents {
                    b.extend_from_slice(&e.to_be_bytes());
                }
                b.extend_from_slice(payload);
                body.extend(full_boxed(t, 0, *flags, &b));
            }
            boxed(b"grpl", &body)
        };

        // ── idat + mdat bodies, in the MIAF §7.2.1.13 order. The mdat
        // is laid out as a sequence of borrowed slices and written
        // last, straight from the items.
        let mut idat = Vec::new();
        let mut idat_spans: Vec<(u32, u64, u64)> = Vec::new();
        let mut mdat_len = 0u64;
        let mut mdat_pieces: Vec<&[u8]> = Vec::new();
        // (item, extents as (offset in mdat, length)).
        let mut mdat_spans: Vec<(u32, Vec<(u64, u64)>)> = Vec::new();
        let thumbnails: HashSet<u32> = self
            .references
            .iter()
            .filter(|(t, _, _)| t == &reference::THMB)
            .map(|(_, f, _)| *f)
            .collect();
        let is_thumb_or_meta = |it: &WriterItem| {
            matches!(it.body, ItemBody::Metadata(_)) || thumbnails.contains(&it.id)
        };
        let primary_chain = self.chain_of(primary);
        let mut order: Vec<&WriterItem> = Vec::with_capacity(self.items.len());
        order.extend(self.items.iter().filter(|i| is_thumb_or_meta(i)));
        order.extend(
            self.items
                .iter()
                .filter(|i| !is_thumb_or_meta(i) && primary_chain.contains(&i.id)),
        );
        order.extend(
            self.items
                .iter()
                .filter(|i| !is_thumb_or_meta(i) && !primary_chain.contains(&i.id)),
        );
        // `deti` data references of tiled items, in mdat order (the
        // entry's 1-based position is the item's data_reference_index).
        let mut dref_entries: Vec<(u32, (u32, Vec<u8>))> = Vec::new();
        // Items whose data is not in this file (external tiles).
        let mut external_ids: Vec<u32> = Vec::new();
        for it in order {
            match &it.body {
                ItemBody::Coded(d) | ItemBody::Metadata(d) => {
                    mdat_spans.push((it.id, vec![(mdat_len, d.len() as u64)]));
                    mdat_len += d.len() as u64;
                    mdat_pieces.push(d);
                }
                ItemBody::CodedExtents(tiles) => {
                    let mut spans = Vec::with_capacity(tiles.len());
                    for t in tiles {
                        spans.push((mdat_len, t.len() as u64));
                        mdat_len += t.len() as u64;
                        mdat_pieces.push(t);
                    }
                    mdat_spans.push((it.id, spans));
                }
                ItemBody::Tiled { data, deti, .. } => {
                    mdat_spans.push((it.id, vec![(mdat_len, data.len() as u64)]));
                    mdat_len += data.len() as u64;
                    mdat_pieces.push(data);
                    dref_entries.push((it.id, deti.clone()));
                }
                ItemBody::ExternalTiled { deti } => {
                    external_ids.push(it.id);
                    dref_entries.push((it.id, deti.clone()));
                }
                ItemBody::Grid(g) => {
                    let b = g.to_bytes();
                    idat_spans.push((it.id, idat.len() as u64, b.len() as u64));
                    idat.extend_from_slice(&b);
                }
                ItemBody::Overlay(o) => {
                    let b = o.to_bytes();
                    idat_spans.push((it.id, idat.len() as u64, b.len() as u64));
                    idat.extend_from_slice(&b);
                }
                ItemBody::ToneMap(b) => {
                    idat_spans.push((it.id, idat.len() as u64, b.len() as u64));
                    idat.extend_from_slice(b);
                }
                ItemBody::ColourFormatEnhancement(c) => {
                    let b = c.to_bytes();
                    idat_spans.push((it.id, idat.len() as u64, b.len() as u64));
                    idat.extend_from_slice(&b);
                }
                ItemBody::PixelTransform(t) => {
                    let b = t.to_bytes();
                    idat_spans.push((it.id, idat.len() as u64, b.len() as u64));
                    idat.extend_from_slice(&b);
                }
                ItemBody::Identity => {}
            }
        }
        let idat_box = if idat.is_empty() {
            Vec::new()
        } else {
            boxed(b"idat", &idat)
        };

        // ── iloc (fixed widths ⇒ size independent of the mdat offset).
        let iloc_for = |mdat_base: u64| -> Vec<u8> {
            let offset_size = 8u8;
            let length_size = 8u8;
            let mut b = vec![(offset_size << 4) | length_size, 0u8];
            let count = idat_spans.len() + mdat_spans.len() + external_ids.len();
            if large_ids {
                b.extend_from_slice(&(count as u32).to_be_bytes());
            } else {
                b.extend_from_slice(&(count as u16).to_be_bytes());
            }
            let mut entries: Vec<IlocEntry> = Vec::new();
            entries.extend(mdat_spans.iter().map(|(id, spans)| {
                (
                    *id,
                    0u8,
                    spans.iter().map(|(o, l)| (mdat_base + o, *l)).collect(),
                )
            }));
            entries.extend(
                idat_spans
                    .iter()
                    .map(|(id, o, l)| (*id, 1u8, vec![(*o, *l)])),
            );
            // One zero-length extent at offset 0 of the referenced
            // (external) data: extent_count shall be >= 1.
            entries.extend(external_ids.iter().map(|id| (*id, 0u8, vec![(0, 0)])));
            entries.sort_by_key(|e| e.0);
            for (id, cm, extents) in entries {
                if large_ids {
                    b.extend_from_slice(&id.to_be_bytes());
                } else {
                    b.extend_from_slice(&(id as u16).to_be_bytes());
                }
                b.extend_from_slice(&(cm as u16).to_be_bytes());
                let dref_index = dref_entries
                    .iter()
                    .position(|(i, _)| *i == id)
                    .map(|p| p as u16 + 1)
                    .unwrap_or(0);
                b.extend_from_slice(&dref_index.to_be_bytes()); // data_reference_index
                b.extend_from_slice(&(extents.len() as u16).to_be_bytes()); // extent_count
                for (off, len) in extents {
                    b.extend_from_slice(&off.to_be_bytes());
                    b.extend_from_slice(&len.to_be_bytes());
                }
            }
            full_boxed(b"iloc", if large_ids { 2 } else { 1 }, 0, &b)
        };
        let dinf = if dref_entries.is_empty() {
            Vec::new()
        } else {
            let mut d = (dref_entries.len() as u32).to_be_bytes().to_vec();
            for (_, (flags, payload)) in &dref_entries {
                d.extend(full_boxed(b"deti", 0, *flags, payload));
            }
            boxed(b"dinf", &full_boxed(b"dref", 0, 0, &d))
        };
        let meta_with = |iloc: &[u8]| -> Vec<u8> {
            let mut body = vec![0u8; 4];
            body.extend_from_slice(&hdlr);
            body.extend_from_slice(&pitm);
            body.extend_from_slice(&dinf);
            body.extend_from_slice(&iloc_placeholder_or(iloc));
            body.extend_from_slice(&iinf);
            body.extend_from_slice(&ipro);
            body.extend_from_slice(&iref);
            body.extend_from_slice(&iprp);
            body.extend_from_slice(&grpl);
            body.extend_from_slice(&idat_box);
            boxed(b"meta", &body)
        };
        // The brands are decided on a header-only probe of this very
        // layout (the MIAF clauses read the `meta` tree and `idat`, never
        // the coded bytes), so `miaf` and the profile brands are only
        // claimed when the file satisfies them.
        let (major, compat) = self.final_brands(|ftyp| {
            let mut probe = ftyp.to_vec();
            probe.extend_from_slice(&meta_with(&iloc_for(ftyp.len() as u64 + 8)));
            probe
        });
        let ftyp = crate::ftyp::FileType {
            box_type: *b"ftyp",
            major_brand: major,
            minor_version: 0,
            compatible_brands: compat,
        }
        .to_box();
        let meta_len = meta_with(&iloc_for(0)).len() as u64;
        let large = mdat_len + 8 > u32::MAX as u64;
        let mdat_header = if large { 16 } else { 8 };
        let mdat_base = ftyp.len() as u64 + meta_len + mdat_header;
        let meta = meta_with(&iloc_for(mdat_base));
        debug_assert_eq!(meta.len() as u64, meta_len);
        let io = |e: std::io::Error| HeifError::invalid(format!("writer: output: {e}"));
        out.write_all(&ftyp).map_err(io)?;
        out.write_all(&meta).map_err(io)?;
        if large {
            out.write_all(&1u32.to_be_bytes()).map_err(io)?;
            out.write_all(b"mdat").map_err(io)?;
            out.write_all(&(mdat_len + 16).to_be_bytes()).map_err(io)?;
        } else {
            out.write_all(&((mdat_len + 8) as u32).to_be_bytes())
                .map_err(io)?;
            out.write_all(b"mdat").map_err(io)?;
        }
        for piece in mdat_pieces {
            out.write_all(piece).map_err(io)?;
        }
        Ok(())
    }

    /// Items reachable from `id` through `dimg` / `auxl` (as targets).
    fn chain_of(&self, id: u32) -> HashSet<u32> {
        self.closure_of(id, true)
    }

    /// `id` and everything it reaches through `dimg` references —
    /// with `auxiliaries`, also the items carrying an `auxl` reference
    /// to a member. One pass over the references builds the adjacency,
    /// so a grid of thousands of tiles (or a burst with as many
    /// references) costs what it holds, not its square.
    fn closure_of(&self, id: u32, auxiliaries: bool) -> HashSet<u32> {
        let mut inputs: HashMap<u32, Vec<&[u32]>> = HashMap::new();
        let mut aux_of: HashMap<u32, Vec<u32>> = HashMap::new();
        for (t, f, to) in &self.references {
            if t == &reference::DIMG {
                inputs.entry(*f).or_default().push(to);
            } else if auxiliaries && t == &reference::AUXL {
                for x in to {
                    aux_of.entry(*x).or_default().push(*f);
                }
            }
        }
        let mut seen: HashSet<u32> = HashSet::from([id]);
        let mut work = vec![id];
        while let Some(cur) = work.pop() {
            let dimg = inputs
                .get(&cur)
                .into_iter()
                .flatten()
                .flat_map(|l| l.iter());
            let aux = aux_of.get(&cur).into_iter().flatten();
            for x in dimg.chain(aux) {
                if seen.insert(*x) {
                    work.push(*x);
                }
            }
        }
        seen
    }

    fn validate(&self, aliased: Option<u32>) -> Result<()> {
        let primary = self
            .primary
            .ok_or_else(|| HeifError::invalid("writer: no primary item set"))?;
        if !self.items.iter().any(|i| i.id == primary) {
            return Err(HeifError::invalid(format!(
                "writer: primary item {primary} was not added"
            )));
        }
        let mut ids: Vec<u32> = self.items.iter().map(|i| i.id).collect();
        ids.sort_unstable();
        if ids.windows(2).any(|w| w[0] == w[1]) {
            return Err(HeifError::invalid("writer: duplicate item id"));
        }
        for (t, f, to) in &self.references {
            // SingleItemTypeReferenceBox reference_count is 16 bits
            // (ISO/IEC 14496-12 §8.11.12.2).
            if to.len() > u16::MAX as usize {
                return Err(HeifError::exhausted(format!(
                    "writer: reference '{}' from item {f} names {} items (a reference box \
                     holds at most 65535)",
                    crate::boxes::fourcc_str(t),
                    to.len()
                )));
            }
            for x in std::iter::once(f).chain(to) {
                if ids.binary_search(x).is_err() {
                    return Err(HeifError::invalid(format!(
                        "writer: reference '{}' names item {x} which was not added",
                        crate::boxes::fourcc_str(t)
                    )));
                }
            }
        }
        for it in &self.items {
            let is_image = !matches!(it.body, ItemBody::Metadata(_))
                && it.item_type != ITEM_TYPE_EXIF
                && it.item_type != ITEM_TYPE_MIME;
            if is_image
                && !it
                    .properties
                    .iter()
                    .any(|(p, _)| matches!(p, Property::Ispe(_)))
            {
                return Err(HeifError::invalid(format!(
                    "writer: image item {} has no ispe (HEIF §6.5.3 requires one)",
                    it.id
                )));
            }
            if matches!(it.body, ItemBody::Coded(_) | ItemBody::CodedExtents(_))
                && !it.properties.iter().any(|(p, _)| p.is_decoder_config())
            {
                return Err(HeifError::invalid(format!(
                    "writer: coded item {} has no decoder configuration property",
                    it.id
                )));
            }
            // `ipma` association_count is one byte.
            let assoc = it.properties.len()
                + match &it.body {
                    ItemBody::Tiled {
                        tile_properties, ..
                    } => tile_properties.len(),
                    _ => 0,
                };
            if it.properties.len() > 255 || assoc > 255 {
                return Err(HeifError::exhausted(format!(
                    "writer: item {} carries {} property associations (ipma holds at most 255)",
                    it.id,
                    it.properties.len()
                )));
            }
            // No item is written with an empty body: its `iloc` extent
            // would have extent_length 0, which a reader takes as "to
            // the end of the source" (14496-12 §8.11.3.2.4.3) — the
            // item would silently claim every byte after its offset.
            // iloc extent_count is 16 bits (ISO/IEC 14496-12 §8.11.3.2).
            if let ItemBody::CodedExtents(tiles) = &it.body
                && tiles.len() > u16::MAX as usize
            {
                return Err(HeifError::exhausted(format!(
                    "writer: item {} has {} extents (an iloc entry holds at most 65535)",
                    it.id,
                    tiles.len()
                )));
            }
            let empty = match &it.body {
                ItemBody::Coded(d) => d.is_empty() && aliased != Some(it.id),
                ItemBody::Metadata(d) | ItemBody::ToneMap(d) => d.is_empty(),
                ItemBody::CodedExtents(tiles) => {
                    tiles.is_empty() || tiles.iter().any(|t| t.is_empty())
                }
                ItemBody::Tiled { data, .. } => data.is_empty(),
                ItemBody::ExternalTiled { .. }
                | ItemBody::Grid(_)
                | ItemBody::Overlay(_)
                | ItemBody::Identity
                | ItemBody::ColourFormatEnhancement(_)
                | ItemBody::PixelTransform(_) => false,
            };
            if empty {
                return Err(HeifError::invalid(format!(
                    "writer: item {} ({}) has an empty body — an iloc extent of length 0 \
                     means \"to the end of the source\"",
                    it.id,
                    crate::boxes::fourcc_str(&it.item_type)
                )));
            }
        }
        Ok(())
    }
}

fn iloc_placeholder_or(iloc: &[u8]) -> Vec<u8> {
    iloc.to_vec()
}

fn ensure_ispe(props: &mut Vec<(Property, bool)>, w: u32, h: u32) {
    if !props.iter().any(|(p, _)| matches!(p, Property::Ispe(_))) {
        props.insert(
            0,
            (
                Property::Ispe(crate::props::Ispe {
                    width: w,
                    height: h,
                }),
                false,
            ),
        );
    }
}

/// One sample queued for a track of a [`SequenceWriter`] — the master
/// track ([`SequenceWriter::push_sample`]), an alpha auxiliary track
/// ([`SequenceAlphaTrack`]) or a timed metadata track
/// ([`SequenceMetadataTrack`]). Build it with [`SequenceSample::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceSample {
    /// Coded sample bytes (length-prefixed NAL units / an AV1 TU).
    pub data: Vec<u8>,
    /// Duration in the media timescale.
    pub duration: u32,
    /// Sync sample.
    pub sync: bool,
}
impl SequenceSample {
    /// Every field as a positional argument, in declaration order.
    pub fn new(data: Vec<u8>, duration: u32, sync: bool) -> Self {
        Self {
            data,
            duration,
            sync,
        }
    }
}

/// An alpha auxiliary track for [`SequenceWriter`] (HEIF §7.5.3): a
/// second `pict`-timed track with handler `auxv`, an `auxl` track
/// reference to the master, and an `auxi` in its sample entry; sample
/// `i` is time-parallel to the master's sample `i` (same durations).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SequenceAlphaTrack {
    /// Sample entry type (`hvc1` / `av01` / `avc1`).
    pub entry_type: FourCc,
    /// Decoder configuration property of the alpha entry.
    pub config: Property,
    /// Coded picture size.
    pub width: u16,
    /// Coded picture size.
    pub height: u16,
    /// `auxi` `aux_track_type` URN (an alpha URN).
    pub aux_type: String,
    /// The alpha samples, one per master sample.
    pub samples: Vec<SequenceSample>,
    /// Extra sample-entry children.
    pub entry_properties: Vec<Property>,
}
impl SequenceAlphaTrack {
    /// Queue one alpha sample (time-parallel to the master sample of
    /// the same index; `duration` in the master's timescale).
    pub fn push_sample(&mut self, data: Vec<u8>, duration: u32, sync: bool) {
        self.samples.push(SequenceSample::new(data, duration, sync));
    }

    /// Replace the queued samples.
    pub fn with_samples(mut self, samples: Vec<SequenceSample>) -> Self {
        self.samples = samples;
        self
    }

    /// Every field as a positional argument, in declaration order
    /// (the struct is `#[non_exhaustive]`: build it here or from
    /// `Default` where one exists, then read / assign its public fields).
    pub fn new(
        entry_type: FourCc,
        config: Property,
        width: u16,
        height: u16,
        aux_type: String,
        samples: Vec<SequenceSample>,
        entry_properties: Vec<Property>,
    ) -> Self {
        Self {
            entry_type,
            config,
            width,
            height,
            aux_type,
            samples,
            entry_properties,
        }
    }
}

/// A timed metadata track for [`SequenceWriter`] (HEIF §8.3): a
/// `meta`-handler track linked to the master by a `cdsc` track
/// reference whose samples describe the time-parallel master samples
/// — `Exif` samples (Annex A.2.2: every sample an `ExifDataBlock`,
/// sample entry `Exif`) or XMP packets (Annex A.3: an XML metadata
/// sample entry `metx` naming the XMP namespace). The samples carry
/// their own durations in `timescale` (a sample describes the master
/// samples its interval covers; one sample over the whole duration
/// describes them all), so a track need not have one sample per
/// picture.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SequenceMetadataTrack {
    /// What the samples are.
    pub kind: crate::sequence::MetadataTrackKind,
    /// Media timescale of this track.
    pub timescale: u32,
    /// The samples: `Exif` — the payload from the TIFF header on (the
    /// `ExifDataBlock` offset word is written by the writer); XMP —
    /// the packet bytes.
    pub samples: Vec<SequenceSample>,
}
impl SequenceMetadataTrack {
    /// The bytes the samples occupy in `mdat` (an Exif sample is stored
    /// as an `ExifDataBlock`: four bytes longer than its payload).
    fn stored_len(&self) -> u64 {
        let prefix = match self.kind {
            crate::sequence::MetadataTrackKind::Exif => 4u64,
            _ => 0,
        };
        self.samples
            .iter()
            .map(|s| s.data.len() as u64 + prefix)
            .sum()
    }

    /// Every field as a positional argument, in declaration order.
    pub fn new(
        kind: crate::sequence::MetadataTrackKind,
        timescale: u32,
        samples: Vec<SequenceSample>,
    ) -> Self {
        Self {
            kind,
            timescale,
            samples,
        }
    }
}

/// The XML namespace a `metx` XMP track's sample entry names: the
/// namespace of the `x:xmpmeta` packet wrapper (HEIF Annex A.3 asks
/// for "the XMP namespace" without spelling it; this is the one the
/// packet's own root element declares).
pub const XMP_NAMESPACE: &str = "adobe:ns:meta/";

/// Builder for an image-sequence file (`msf1`).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SequenceWriter {
    /// Media timescale.
    pub timescale: u32,
    /// Sample entry type (`hvc1` / `av01`).
    pub entry_type: FourCc,
    /// Decoder configuration property (`HvcC` / `Av1C`) for the entry.
    pub config: Property,
    /// The sample entry's `width`: the *cropped* frame width of the
    /// samples (ISO/IEC 14496-15 §4.5 — the size after the codec's own
    /// conformance window, not a block-padded one). The `tkhd` carries
    /// the presentation size: this size narrowed by an entry `clap` /
    /// scaled by an entry `pasp`.
    pub width: u16,
    /// The sample entry's `height` (see [`SequenceWriter::width`]).
    pub height: u16,
    /// Extra sample-entry children (`colr`, `clap`, `pasp`, …).
    pub entry_properties: Vec<Property>,
    /// The samples.
    pub samples: Vec<SequenceSample>,
    /// Optional still image for the file-level `meta` (cover image).
    pub still: Option<HeifWriter>,
    /// `ccst` fields: `(all_ref_pics_intra, intra_pred_used, max_ref_per_pic)`.
    pub coding_constraints: (bool, bool, u8),
    /// Brand override `(major, compatible)`; otherwise selected from the
    /// entry type (`hevc` / `hevx` / `avis` + `msf1` / `iso8` / `miaf`,
    /// plus `mif1` with a cover still).
    pub brands: Option<(FourCc, Vec<FourCc>)>,
    /// Alias the cover still's primary item onto a track sample: the
    /// primary item's `iloc` extent points at that sample's bytes in
    /// the track `mdat` instead of carrying a copy (the still's
    /// primary must be a coded item; its queued body is ignored).
    pub cover_sample: Option<usize>,
    /// Alpha auxiliary track (track 2).
    pub alpha: Option<SequenceAlphaTrack>,
    /// Looping signalled through an edit list (MIAF Amd 1:2025 Annex
    /// A.2 / ISO/IEC 14496-12 §8.6.6.1 `RepeatEdits`): `None` writes
    /// no `edts` (viewers play such a sequence indefinitely);
    /// [`crate::sequence::LoopBehaviour::Times`] writes an `elst`
    /// covering the media once with `RepeatEdits` set and the track
    /// duration multiplied (clear, and the single pass, for `Times(1)`);
    /// [`crate::sequence::LoopBehaviour::Forever`] sets `RepeatEdits`
    /// with the all-ones (indefinite) track duration.
    pub looping: Option<crate::sequence::LoopBehaviour>,
    /// Exif payload (from the TIFF header on) true for the whole
    /// sequence, written as an `Exif` item of the master track's
    /// `MetaBox` (HEIF §8.3, Annex A.2.2).
    pub exif: Option<Vec<u8>>,
    /// XMP packet true for the whole sequence, written as a `mime`
    /// (`application/rdf+xml`) item of the master track's `MetaBox`
    /// (Annex A.3).
    pub xmp: Option<Vec<u8>>,
    /// Timed metadata tracks describing the master track (tracks after
    /// the alpha one, each with a `cdsc` reference to track 1).
    pub metadata_tracks: Vec<SequenceMetadataTrack>,
    /// Copyright declarations for the whole presentation, written as
    /// `cprt` boxes of the movie-level `udta` (ISO/IEC 14496-12
    /// §8.10.2), one per language; each language must be a
    /// three-letter lower-case code or the write is refused.
    pub copyrights: Vec<crate::sequence::Copyright>,
    /// Copyright declarations for the picture track alone, written as
    /// `cprt` boxes of the master track's `udta` (§8.10.2: a `cprt`
    /// in a track applies to that track).
    pub track_copyrights: Vec<crate::sequence::Copyright>,
    /// The orientation the tracks are shown in, written as the
    /// `TrackHeaderBox` matrix of the picture track and its alpha track
    /// (HEIF §7.2.1: a mirror and / or a rotation by a multiple of
    /// 90°, applied by readers after the sample entry's clean
    /// aperture). `None` writes the unity matrix.
    pub orientation: Option<crate::sequence::TrackOrientation>,
}
impl SequenceWriter {}

impl SequenceWriter {
    /// New sequence writer; `config` must be an `HvcC`, `Av1C`, `AvcC`
    /// or `VvcC` property.
    pub fn new(
        entry_type: FourCc,
        config: Property,
        width: u16,
        height: u16,
        timescale: u32,
    ) -> Self {
        Self {
            timescale,
            entry_type,
            config,
            width,
            height,
            entry_properties: Vec::new(),
            samples: Vec::new(),
            still: None,
            coding_constraints: (true, true, 15),
            brands: None,
            cover_sample: None,
            alpha: None,
            looping: None,
            exif: None,
            xmp: None,
            metadata_tracks: Vec::new(),
            copyrights: Vec::new(),
            track_copyrights: Vec::new(),
            orientation: None,
        }
    }

    /// Set the display orientation (see [`SequenceWriter::orientation`]).
    pub fn with_orientation(
        mut self,
        orientation: Option<crate::sequence::TrackOrientation>,
    ) -> Self {
        self.orientation = orientation;
        self
    }

    /// Add a copyright declaration for the picture track (`cprt` in
    /// the track's `udta`).
    pub fn with_track_copyright(mut self, language: &str, notice: &str) -> Self {
        self.track_copyrights
            .push(crate::sequence::Copyright::new(language, notice));
        self
    }

    /// Add a copyright declaration (`cprt`, §8.10.2) for the whole
    /// presentation; `language` is an ISO 639-2/T three-letter code
    /// (`"und"` when undetermined).
    pub fn with_copyright(mut self, language: &str, notice: &str) -> Self {
        self.copyrights
            .push(crate::sequence::Copyright::new(language, notice));
        self
    }

    /// Set the sequence-level Exif payload (see [`SequenceWriter::exif`]).
    pub fn with_exif(mut self, exif: Option<Vec<u8>>) -> Self {
        self.exif = exif;
        self
    }

    /// Set the sequence-level XMP packet (see [`SequenceWriter::xmp`]).
    pub fn with_xmp(mut self, xmp: Option<Vec<u8>>) -> Self {
        self.xmp = xmp;
        self
    }

    /// Queue a timed metadata track (see [`SequenceMetadataTrack`]).
    pub fn push_metadata_track(&mut self, track: SequenceMetadataTrack) {
        self.metadata_tracks.push(track);
    }

    /// Set the looping behaviour (see [`SequenceWriter::looping`]).
    pub fn with_looping(mut self, looping: crate::sequence::LoopBehaviour) -> Self {
        self.looping = Some(looping);
        self
    }

    /// Override the brands (see [`SequenceWriter::brands`]).
    pub fn with_brands(mut self, major: FourCc, compatible: Vec<FourCc>) -> Self {
        self.brands = Some((major, compatible));
        self
    }

    /// Queue a sample.
    pub fn push_sample(&mut self, data: Vec<u8>, duration: u32, sync: bool) {
        self.samples.push(SequenceSample {
            data,
            duration,
            sync,
        });
    }

    /// Serialize the file.
    pub fn write_to_vec(&self) -> Result<Vec<u8>> {
        if self.samples.is_empty() {
            return Err(HeifError::invalid("sequence writer: no samples"));
        }
        if !self.config.is_decoder_config() {
            return Err(HeifError::invalid(
                "sequence writer: config is not a decoder configuration",
            ));
        }
        if let Some(a) = &self.alpha {
            if a.samples.len() != self.samples.len() {
                return Err(HeifError::invalid(format!(
                    "sequence writer: {} alpha samples for {} master samples",
                    a.samples.len(),
                    self.samples.len()
                )));
            }
            if !a.config.is_decoder_config() {
                return Err(HeifError::invalid(
                    "sequence writer: alpha config is not a decoder configuration",
                ));
            }
        }
        for (i, m) in self.metadata_tracks.iter().enumerate() {
            if m.samples.is_empty() {
                return Err(HeifError::invalid(format!(
                    "sequence writer: metadata track {i} has no samples"
                )));
            }
        }
        let (major, compat) = self.auto_brands();
        if self.brands.is_some() {
            return self.assemble(major, compat);
        }
        // Truthful `miaf`: the general requirements (§7 / §8) are checked
        // on the assembled file; a file that fails them is written
        // without the brand. The profile brands of the cover still's
        // coding family (MIAF §7.3.2) follow the same rule.
        let candidates: &[MiafProfile] = match &self.still {
            Some(w) => w
                .primary_coding_family()
                .map(HeifWriter::profile_candidates)
                .unwrap_or(&[]),
            None => &[],
        };
        let mut with_candidates = compat.clone();
        with_candidates.extend(candidates.iter().map(|p| p.brand()));
        let bytes = self.assemble(major, with_candidates.clone())?;
        let truthful = match crate::file::HeifFile::parse_borrowed(&bytes) {
            Ok(file) => {
                let conforms = |p: MiafProfile| match check(&file, p) {
                    Ok(rep) => rep.is_conformant(),
                    Err(_) => false,
                };
                if conforms(MiafProfile::Miaf) {
                    let mut c = compat.clone();
                    c.extend(
                        candidates
                            .iter()
                            .filter(|p| conforms(**p))
                            .map(|p| p.brand()),
                    );
                    c
                } else {
                    compat
                        .iter()
                        .filter(|b| *b != &BRAND_MIAF)
                        .copied()
                        .collect()
                }
            }
            Err(_) => compat
                .iter()
                .filter(|b| *b != &BRAND_MIAF)
                .copied()
                .collect(),
        };
        if truthful == with_candidates {
            return Ok(bytes);
        }
        self.assemble(major, truthful)
    }

    /// The brands before the truthfulness pass: the caller's override,
    /// else `msf1` + the codec brand (`hevc` / `hevx` / `avis` / `vvis`
    /// / `avcs`) + `iso8` + `miaf` (+ `mif1` with a cover still), the
    /// codec brand major.
    fn auto_brands(&self) -> (FourCc, Vec<FourCc>) {
        let codec_brand = match &self.entry_type {
            b"hvc1" | b"hev1" => match &self.config {
                Property::HvcC(h) if h.bit_depth_luma() > 8 || h.chroma_format_idc != 1 => {
                    BRAND_HEVX
                }
                _ => BRAND_HEVC,
            },
            b"av01" => BRAND_AVIS,
            // HEIF L.4.2: `vvis` for a VVC image sequence.
            b"vvc1" | b"vvi1" => BRAND_VVIS,
            // HEIF E.4.2: `avcs` for an AVC image sequence.
            b"avc1" | b"avc3" => crate::ftyp::BRAND_AVCS,
            _ => BRAND_MSF1,
        };
        match &self.brands {
            Some((m, c)) => (*m, c.clone()),
            None => {
                let mut compat = vec![BRAND_MSF1, codec_brand, BRAND_ISO8, BRAND_MIAF];
                if self.still.is_some() {
                    compat.push(BRAND_MIF1);
                }
                (codec_brand, compat)
            }
        }
    }

    /// Serialize the file under the given brands.
    fn assemble(&self, major: FourCc, compat: Vec<FourCc>) -> Result<Vec<u8>> {
        let ts = self.timescale.max(1);
        let total: u64 = self.samples.iter().map(|s| s.duration as u64).sum();
        let ftyp = crate::ftyp::FileType {
            box_type: *b"ftyp",
            major_brand: major,
            minor_version: 0,
            compatible_brands: compat,
        }
        .to_box();
        // Cover aliasing: the still's primary item is written with an
        // empty body and its iloc extent re-pointed at the sample.
        let alias = match (self.cover_sample, &self.still) {
            (Some(i), Some(w)) => {
                if i >= self.samples.len() {
                    return Err(HeifError::invalid(format!(
                        "sequence writer: cover_sample {i} but only {} samples",
                        self.samples.len()
                    )));
                }
                let primary = w
                    .primary
                    .ok_or_else(|| HeifError::invalid("sequence writer: still has no primary"))?;
                let is_coded = w
                    .items
                    .iter()
                    .any(|it| it.id == primary && matches!(it.body, ItemBody::Coded(_)));
                if !is_coded {
                    return Err(HeifError::invalid(
                        "sequence writer: cover_sample needs a coded primary item",
                    ));
                }
                Some((primary, i))
            }
            _ => None,
        };
        let still_writer = match (&self.still, alias) {
            (Some(w), Some((primary, _))) => {
                let mut w = w.clone();
                for it in w.items.iter_mut() {
                    if it.id == primary {
                        it.body = ItemBody::Coded(Vec::new());
                    }
                }
                Some(w)
            }
            (Some(w), None) => Some(w.clone()),
            (None, _) => None,
        };
        // Optional still meta (a HeifWriter file minus its ftyp/mdat).
        let (still_meta, still_mdat) = match &still_writer {
            Some(w) => {
                let mut bytes = Vec::with_capacity(w.payload_len() as usize + 4096);
                w.write_to_inner(&mut bytes, alias.map(|(primary, _)| primary))?;
                let f = crate::file::HeifFile::parse_borrowed(&bytes)?;
                let meta_h = f
                    .top_level
                    .iter()
                    .find(|h| &h.box_type == b"meta")
                    .cloned()
                    .expect("writer emits meta");
                let mdat_h = f
                    .top_level
                    .iter()
                    .find(|h| &h.box_type == b"mdat")
                    .cloned()
                    .expect("writer emits mdat");
                (
                    bytes[meta_h.start..meta_h.end()].to_vec(),
                    (
                        bytes[mdat_h.payload_start..mdat_h.end()].to_vec(),
                        mdat_h.start as u64,
                    ),
                )
            }
            None => (Vec::new(), (Vec::new(), 0)),
        };
        // moov
        let next_track_id: u32 =
            2 + self.alpha.is_some() as u32 + self.metadata_tracks.len() as u32;
        let first_meta_track = 2 + self.alpha.is_some() as u32;
        // The sequence-level metadata: a MetaBox in the master trak
        // (HEIF §8.3), its items in `idat` so nothing depends on the
        // file layout.
        // Item ids of the track-level meta are a scope of their own
        // (14496-12 §8.11.1), but a reader that pools every MetaBox's
        // items into one table trips over a collision with the cover
        // still's ids (measured: ffmpeg refuses a file whose cover
        // carries Exif / XMP items and whose track meta re-uses their
        // ids), so they start past the still's.
        let first_item_id = self.still.as_ref().map(|w| w.next_id).unwrap_or(1);
        let track_meta = track_meta_box(self.exif.as_deref(), self.xmp.as_deref(), first_item_id);
        // User data: one `cprt` per declaration (§8.10.2), movie-level
        // and on the picture track.
        let udta = udta_box(&self.copyrights)?;
        let track_udta = udta_box(&self.track_copyrights)?;
        let mvhd = {
            let mut b = vec![0u8; 8];
            b.extend_from_slice(&ts.to_be_bytes());
            b.extend_from_slice(&looping_boxes(self.looping, total).0.to_be_bytes());
            b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate
            b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume
            b.extend_from_slice(&[0u8; 10]);
            for m in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] {
                b.extend_from_slice(&m.to_be_bytes());
            }
            b.extend_from_slice(&[0u8; 24]);
            b.extend_from_slice(&next_track_id.to_be_bytes()); // next_track_ID
            full_boxed(b"mvhd", 0, 0, &b)
        };
        let matrix = self
            .orientation
            .unwrap_or(crate::sequence::TrackOrientation::new(0, false))
            .matrix();
        let master = TrackSpec {
            track_id: 1,
            handler: *b"pict",
            tkhd_flags: 3,
            entry_type: self.entry_type,
            config: &self.config,
            width: self.width,
            height: self.height,
            entry_properties: &self.entry_properties,
            aux_type: None,
            coding_constraints: self.coding_constraints,
            samples: &self.samples,
            tref_auxl: None,
            looping: self.looping,
            matrix,
            meta: &track_meta,
            udta: &track_udta,
        };
        let alpha = self.alpha.as_ref().map(|a| TrackSpec {
            track_id: 2,
            handler: *b"auxv",
            // §7.5.3.1: auxiliary tracks should not be in_movie.
            tkhd_flags: 1,
            entry_type: a.entry_type,
            config: &a.config,
            width: a.width,
            height: a.height,
            entry_properties: &a.entry_properties,
            aux_type: Some(a.aux_type.as_str()),
            coding_constraints: self.coding_constraints,
            samples: &a.samples,
            tref_auxl: Some(1),
            looping: self.looping,
            matrix,
            meta: &[],
            udta: &[],
        });
        let master_len: u64 = self.samples.iter().map(|s| s.data.len() as u64).sum();
        let alpha_len: u64 = self
            .alpha
            .as_ref()
            .map(|a| a.samples.iter().map(|s| s.data.len() as u64).sum())
            .unwrap_or(0);
        let moov_for = |base: u64| -> Vec<u8> {
            let mut moov = Vec::new();
            moov.extend_from_slice(&mvhd);
            moov.extend_from_slice(&udta);
            moov.extend(trak_box(&master, ts, base));
            if let Some(a) = &alpha {
                moov.extend(trak_box(a, ts, base + master_len));
            }
            let mut off = base + master_len + alpha_len;
            for (i, m) in self.metadata_tracks.iter().enumerate() {
                moov.extend(metadata_trak_box(
                    m,
                    first_meta_track + i as u32,
                    ts,
                    off,
                    self.looping,
                ));
                off += m.stored_len();
            }
            boxed(b"moov", &moov)
        };
        // Layout: ftyp, [meta], moov, mdat(still data + samples). The
        // file-level meta precedes the moov: a black-box reader that
        // walks the track-level MetaBox (HEIF §8.3) with the item state
        // of a file-level one it has already read refuses the file
        // ("missing stream referenced by thmb item") whenever the cover
        // still carries `cdsc` metadata items; read first, the
        // file-level meta is complete before the track's is seen, and
        // every other reader on this machine opens both orders.
        let moov_len = moov_for(0).len() as u64;
        let mut still_meta = still_meta;
        let (still_mdat_bytes, still_mdat_old_base) = still_mdat;
        let mdat_start = ftyp.len() as u64 + moov_len + still_meta.len() as u64;
        let mdat_payload = mdat_start + 8;
        let samples_base = mdat_payload + still_mdat_bytes.len() as u64;
        if !still_meta.is_empty() {
            // Relocate the still's iloc offsets: they were written for
            // an mdat at `still_mdat_old_base + 8`; the same payload now
            // starts at `mdat_payload`. An aliased primary points at
            // its sample instead.
            let delta = mdat_payload as i128 - (still_mdat_old_base + 8) as i128;
            let override_extent = alias.map(|(primary, i)| {
                let off: u64 = self.samples[..i].iter().map(|s| s.data.len() as u64).sum();
                (
                    primary,
                    samples_base + off,
                    self.samples[i].data.len() as u64,
                )
            });
            relocate_iloc(&mut still_meta, delta, override_extent)?;
        }
        let mut out = ftyp;
        out.extend_from_slice(&still_meta);
        out.extend(moov_for(samples_base));
        let mut mdat = still_mdat_bytes;
        for s in &self.samples {
            mdat.extend_from_slice(&s.data);
        }
        if let Some(a) = &self.alpha {
            for s in &a.samples {
                mdat.extend_from_slice(&s.data);
            }
        }
        for m in &self.metadata_tracks {
            for s in &m.samples {
                match m.kind {
                    crate::sequence::MetadataTrackKind::Exif => {
                        mdat.extend_from_slice(&crate::meta::exif_data_block(&s.data))
                    }
                    _ => mdat.extend_from_slice(&s.data),
                }
            }
        }
        push_box(&mut out, b"mdat", &mdat);
        Ok(out)
    }
}

/// A track-level `MetaBox` (ISO/IEC 14496-12 §8.11.1, `pict` handler —
/// no `pitm`, so the handler is required) holding an `Exif` item
/// (Annex A.2.1 `ExifDataBlock`) and / or an XMP `mime` item, their
/// bodies in `idat` (construction method 1). Empty when neither is
/// given. Items are numbered from `first_item_id`.
fn track_meta_box(exif: Option<&[u8]>, xmp: Option<&[u8]>, first_item_id: u32) -> Vec<u8> {
    let mut items: Vec<(FourCc, Option<&str>, Vec<u8>)> = Vec::new();
    if let Some(e) = exif {
        items.push((ITEM_TYPE_EXIF, None, crate::meta::exif_data_block(e)));
    }
    if let Some(x) = xmp {
        items.push((ITEM_TYPE_MIME, Some("application/rdf+xml"), x.to_vec()));
    }
    if items.is_empty() {
        return Vec::new();
    }
    let mut hdlr_body = vec![0u8; 4];
    hdlr_body.extend_from_slice(b"pict");
    hdlr_body.extend_from_slice(&[0u8; 12]);
    hdlr_body.push(0);
    let hdlr = full_boxed(b"hdlr", 0, 0, &hdlr_body);
    let mut iinf_body = (items.len() as u16).to_be_bytes().to_vec();
    let mut iloc_body = vec![(4 << 4) | 4, 0]; // offset_size 4, length_size 4, base_offset_size 0, index_size 0
    iloc_body.extend_from_slice(&(items.len() as u16).to_be_bytes());
    let mut idat = Vec::new();
    for (i, (item_type, content_type, body)) in items.iter().enumerate() {
        let id = (first_item_id + i as u32).min(u16::MAX as u32) as u16;
        let mut infe = id.to_be_bytes().to_vec();
        infe.extend_from_slice(&0u16.to_be_bytes()); // item_protection_index
        infe.extend_from_slice(item_type);
        infe.push(0); // item_name
        if let Some(ct) = content_type {
            infe.extend_from_slice(ct.as_bytes());
            infe.push(0);
        }
        iinf_body.extend(full_boxed(b"infe", 2, 0, &infe));
        iloc_body.extend_from_slice(&id.to_be_bytes());
        iloc_body.extend_from_slice(&1u16.to_be_bytes()); // construction_method 1 (idat)
        iloc_body.extend_from_slice(&0u16.to_be_bytes()); // data_reference_index
        iloc_body.extend_from_slice(&1u16.to_be_bytes()); // extent_count
        iloc_body.extend_from_slice(&(idat.len() as u32).to_be_bytes());
        iloc_body.extend_from_slice(&(body.len() as u32).to_be_bytes());
        idat.extend_from_slice(body);
    }
    let mut meta = hdlr;
    meta.extend(full_boxed(b"iinf", 0, 0, &iinf_body));
    meta.extend(full_boxed(b"iloc", 1, 0, &iloc_body));
    meta.extend(boxed(b"idat", &idat));
    full_boxed(b"meta", 0, 0, &meta)
}

/// A timed metadata `trak` (ISO/IEC 14496-12 §12.3: `meta` handler,
/// `nmhd`, a `MetaDataSampleEntry`) whose samples start at
/// `chunk_offset`, with a `cdsc` track reference to track 1 (HEIF
/// §8.3). `Exif` tracks get the `Exif` sample entry (Annex A.2.2),
/// XMP tracks a `metx` entry naming [`XMP_NAMESPACE`] (A.3).
fn metadata_trak_box(
    m: &SequenceMetadataTrack,
    track_id: u32,
    movie_ts: u32,
    chunk_offset: u64,
    looping: Option<crate::sequence::LoopBehaviour>,
) -> Vec<u8> {
    use crate::sequence::MetadataTrackKind as K;
    let ts = m.timescale.max(1);
    let total: u64 = m.samples.iter().map(|s| s.duration as u64).sum();
    // The track header counts in the movie timescale.
    let movie_total = total
        .saturating_mul(movie_ts as u64)
        .checked_div(ts as u64)
        .unwrap_or(total);
    let (tkhd_duration, edts) = looping_boxes(looping, movie_total);
    let tkhd = {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(&track_id.to_be_bytes());
        b.extend_from_slice(&[0u8; 4]);
        b.extend_from_slice(&tkhd_duration.to_be_bytes());
        b.extend_from_slice(&[0u8; 8]);
        b.extend_from_slice(&[0u8; 8]);
        for mx in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] {
            b.extend_from_slice(&mx.to_be_bytes());
        }
        b.extend_from_slice(&[0u8; 8]); // width / height 0
        full_boxed(b"tkhd", 0, 3, &b)
    };
    let tref = boxed(b"tref", &boxed(b"cdsc", &1u32.to_be_bytes()));
    let mdhd = {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(&ts.to_be_bytes());
        b.extend_from_slice(&(total.min(u32::MAX as u64) as u32).to_be_bytes());
        b.extend_from_slice(&0x55c4u16.to_be_bytes()); // 'und'
        b.extend_from_slice(&0u16.to_be_bytes());
        full_boxed(b"mdhd", 0, 0, &b)
    };
    let hdlr = {
        let mut b = vec![0u8; 4];
        b.extend_from_slice(b"meta");
        b.extend_from_slice(&[0u8; 12]);
        b.push(0);
        full_boxed(b"hdlr", 0, 0, &b)
    };
    let nmhd = full_boxed(b"nmhd", 0, 0, &[]);
    let dinf = {
        let url = full_boxed(b"url ", 0, 1, &[]);
        let mut d = 1u32.to_be_bytes().to_vec();
        d.extend(url);
        boxed(b"dinf", &full_boxed(b"dref", 0, 0, &d))
    };
    let stsd = {
        let mut e = vec![0u8; 6];
        e.extend_from_slice(&1u16.to_be_bytes());
        let entry_type: FourCc = match m.kind {
            K::Exif => *b"Exif",
            _ => {
                e.push(0); // content_encoding: none
                e.extend_from_slice(XMP_NAMESPACE.as_bytes());
                e.push(0);
                e.push(0); // schema_location: none
                *b"metx"
            }
        };
        let mut b = 1u32.to_be_bytes().to_vec();
        b.extend(boxed(&entry_type, &e));
        full_boxed(b"stsd", 0, 0, &b)
    };
    // Sample sizes as stored (the Exif offset word included).
    let stored: Vec<SequenceSample> = m
        .samples
        .iter()
        .map(|s| SequenceSample {
            data: match m.kind {
                K::Exif => crate::meta::exif_data_block(&s.data),
                _ => s.data.clone(),
            },
            duration: s.duration,
            sync: s.sync,
        })
        .collect();
    let mut stbl = stsd;
    stbl.extend(sample_table_boxes(&stored, chunk_offset));
    let mut minf = Vec::new();
    minf.extend_from_slice(&nmhd);
    minf.extend_from_slice(&dinf);
    minf.extend(boxed(b"stbl", &stbl));
    let mut mdia = Vec::new();
    mdia.extend_from_slice(&mdhd);
    mdia.extend_from_slice(&hdlr);
    mdia.extend(boxed(b"minf", &minf));
    let mut trak = Vec::new();
    trak.extend_from_slice(&tkhd);
    trak.extend_from_slice(&tref);
    trak.extend_from_slice(&edts);
    trak.extend(boxed(b"mdia", &mdia));
    boxed(b"trak", &trak)
}

/// One track of a [`SequenceWriter`] file.
struct TrackSpec<'a> {
    track_id: u32,
    handler: FourCc,
    tkhd_flags: u32,
    entry_type: FourCc,
    config: &'a Property,
    width: u16,
    height: u16,
    entry_properties: &'a [Property],
    aux_type: Option<&'a str>,
    coding_constraints: (bool, bool, u8),
    samples: &'a [SequenceSample],
    tref_auxl: Option<u32>,
    looping: Option<crate::sequence::LoopBehaviour>,
    /// The `tkhd` matrix.
    matrix: [i32; 9],
    /// A serialized track-level `meta` box (empty = none).
    meta: &'a [u8],
    /// A serialized `udta` box (track-level `cprt`s), or empty.
    udta: &'a [u8],
}

/// `(tkhd duration, edts box)` for a looping setting over a media
/// duration `total` (movie timescale == media timescale here).
fn looping_boxes(looping: Option<crate::sequence::LoopBehaviour>, total: u64) -> (u32, Vec<u8>) {
    use crate::sequence::LoopBehaviour as L;
    let clamp = |d: u64| d.min(u32::MAX as u64 - 1) as u32;
    let elst = |repeat: bool| {
        let mut b = 1u32.to_be_bytes().to_vec();
        b.extend_from_slice(&clamp(total).to_be_bytes()); // segment_duration
        b.extend_from_slice(&0u32.to_be_bytes()); // media_time
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // media_rate 1.0
        boxed(b"edts", &full_boxed(b"elst", 0, repeat as u32, &b))
    };
    match looping {
        None => (clamp(total), Vec::new()),
        Some(L::Times(1)) => (clamp(total), elst(false)),
        Some(L::Times(n)) => (clamp(total.saturating_mul(n)), elst(true)),
        Some(L::Forever) => (u32::MAX, elst(true)),
    }
}

/// The `tkhd` `width` / `height` (16.16 fixed point) of a visual
/// track whose sample entry codes `width × height` pixels: the track's
/// visual presentation size (ISO/IEC 14496-12 §8.3.2.3 — "need not be
/// the same as the pixel dimensions of the images, which is documented
/// in the sample description"). The entry's `clap` (§12.1.4) narrows
/// the coded picture to its clean aperture — a coded size padded to the
/// codec's block alignment presents at the visible size — and a
/// non-square `pasp` scales the horizontal dimension (§12.1.4.1 NOTE:
/// "normally, the horizontal dimension of the video is scaled"). The
/// fractions keep their 16.16 precision; a degenerate (zero
/// denominator) box is ignored.
pub(crate) fn presentation_size(width: u16, height: u16, entry: &[Property]) -> (u32, u32) {
    let fixed = |n: u32, d: u32| -> Option<u64> { (d != 0).then(|| ((n as u64) << 16) / d as u64) };
    let mut w = (width as u64) << 16;
    let mut h = (height as u64) << 16;
    for p in entry {
        if let Property::Clap(c) = p
            && let (Some(cw), Some(ch)) =
                (fixed(c.width_n, c.width_d), fixed(c.height_n, c.height_d))
        {
            w = cw;
            h = ch;
        }
    }
    for p in entry {
        if let Property::Pasp(a) = p
            && a.h_spacing != 0
            && a.v_spacing != 0
            && a.h_spacing != a.v_spacing
        {
            w = w * a.h_spacing as u64 / a.v_spacing as u64;
        }
    }
    let clamp = |v: u64| v.min(u32::MAX as u64) as u32;
    (clamp(w), clamp(h))
}

/// Serialize a `trak` whose single chunk starts at `chunk_offset`.
fn trak_box(t: &TrackSpec<'_>, ts: u32, chunk_offset: u64) -> Vec<u8> {
    let total: u64 = t.samples.iter().map(|s| s.duration as u64).sum();
    let (tkhd_duration, edts) = looping_boxes(t.looping, total);
    let tkhd = {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(&t.track_id.to_be_bytes());
        b.extend_from_slice(&[0u8; 4]);
        b.extend_from_slice(&tkhd_duration.to_be_bytes());
        b.extend_from_slice(&[0u8; 8]);
        b.extend_from_slice(&[0u8; 8]); // layer, alternate_group, volume, reserved
        for m in t.matrix {
            b.extend_from_slice(&m.to_be_bytes());
        }
        let (pw, ph) = presentation_size(t.width, t.height, t.entry_properties);
        b.extend_from_slice(&pw.to_be_bytes());
        b.extend_from_slice(&ph.to_be_bytes());
        full_boxed(b"tkhd", 0, t.tkhd_flags, &b)
    };
    let tref = match t.tref_auxl {
        Some(id) => boxed(b"tref", &boxed(b"auxl", &id.to_be_bytes())),
        None => Vec::new(),
    };
    let mdhd = {
        let mut b = vec![0u8; 8];
        b.extend_from_slice(&ts.to_be_bytes());
        b.extend_from_slice(&(total.min(u32::MAX as u64) as u32).to_be_bytes());
        b.extend_from_slice(&0x55c4u16.to_be_bytes()); // 'und'
        b.extend_from_slice(&0u16.to_be_bytes());
        full_boxed(b"mdhd", 0, 0, &b)
    };
    let hdlr = {
        let mut b = vec![0u8; 4];
        b.extend_from_slice(&t.handler);
        b.extend_from_slice(&[0u8; 12]);
        b.push(0);
        full_boxed(b"hdlr", 0, 0, &b)
    };
    let vmhd = full_boxed(b"vmhd", 0, 1, &[0u8; 8]);
    let dinf = {
        let url = full_boxed(b"url ", 0, 1, &[]);
        let mut d = 1u32.to_be_bytes().to_vec();
        d.extend(url);
        boxed(b"dinf", &full_boxed(b"dref", 0, 0, &d))
    };
    let stsd = {
        let mut e = vec![0u8; 6];
        e.extend_from_slice(&1u16.to_be_bytes());
        e.extend_from_slice(&[0u8; 16]);
        e.extend_from_slice(&t.width.to_be_bytes());
        e.extend_from_slice(&t.height.to_be_bytes());
        e.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        e.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        e.extend_from_slice(&[0u8; 4]);
        e.extend_from_slice(&1u16.to_be_bytes());
        e.extend_from_slice(&[0u8; 32]);
        e.extend_from_slice(&0x0018u16.to_be_bytes());
        e.extend_from_slice(&0xffffu16.to_be_bytes());
        e.extend(property_box(t.config));
        let (a, i, m) = t.coding_constraints;
        let w = ((a as u32) << 31) | ((i as u32) << 30) | (((m & 0x0f) as u32) << 26);
        e.extend(full_boxed(b"ccst", 0, 0, &w.to_be_bytes()));
        if let Some(urn) = t.aux_type {
            // HEIF §7.5.3.3: a FullBox holding the null-terminated URN.
            let mut b = urn.as_bytes().to_vec();
            b.push(0);
            e.extend(full_boxed(b"auxi", 0, 0, &b));
        }
        for p in t.entry_properties {
            e.extend(property_box(p));
        }
        let mut b = 1u32.to_be_bytes().to_vec();
        b.extend(boxed(&t.entry_type, &e));
        full_boxed(b"stsd", 0, 0, &b)
    };
    let mut stbl = stsd;
    stbl.extend(sample_table_boxes(t.samples, chunk_offset));
    let mut minf = Vec::new();
    minf.extend_from_slice(&vmhd);
    minf.extend_from_slice(&dinf);
    minf.extend(boxed(b"stbl", &stbl));
    let mut mdia = Vec::new();
    mdia.extend_from_slice(&mdhd);
    mdia.extend_from_slice(&hdlr);
    mdia.extend(boxed(b"minf", &minf));
    let mut trak = Vec::new();
    trak.extend_from_slice(&tkhd);
    trak.extend_from_slice(&tref);
    trak.extend_from_slice(&edts);
    trak.extend(boxed(b"mdia", &mdia));
    trak.extend_from_slice(t.meta);
    trak.extend_from_slice(t.udta);
    boxed(b"trak", &trak)
}

/// A `udta` box holding one `cprt` per declaration (ISO/IEC 14496-12
/// §8.10.2), empty bytes for no declaration; a language that is not a
/// three-letter lower-case code is refused.
fn udta_box(copyrights: &[crate::sequence::Copyright]) -> Result<Vec<u8>> {
    if copyrights.is_empty() {
        return Ok(Vec::new());
    }
    let mut body = Vec::new();
    for c in copyrights {
        let cprt = c.to_body().ok_or_else(|| {
            HeifError::invalid(format!(
                "sequence writer: cprt language {:?} is not a three-letter lower-case code",
                c.language
            ))
        })?;
        body.extend(full_boxed(b"cprt", 0, 0, &cprt));
    }
    Ok(boxed(b"udta", &body))
}

/// The sample tables of one chunk starting at `chunk_offset`: `stts`
/// (duration runs), `stsc` (one chunk), `stsz`, `stco` / `co64` per
/// ISO/IEC 14496-12 §8.7.5 (32-bit offsets whenever they fit — several
/// third-party readers refuse a table without `stco`), and `stss`
/// when not every sample is a sync sample.
fn sample_table_boxes(samples: &[SequenceSample], chunk_offset: u64) -> Vec<u8> {
    let t_samples = samples;
    let stts = {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for s in t_samples {
            match runs.last_mut() {
                Some((n, d)) if *d == s.duration => *n += 1,
                _ => runs.push((1, s.duration)),
            }
        }
        let mut b = (runs.len() as u32).to_be_bytes().to_vec();
        for (n, d) in runs {
            b.extend_from_slice(&n.to_be_bytes());
            b.extend_from_slice(&d.to_be_bytes());
        }
        full_boxed(b"stts", 0, 0, &b)
    };
    let stsc = {
        let mut b = 1u32.to_be_bytes().to_vec();
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&(t_samples.len() as u32).to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        full_boxed(b"stsc", 0, 0, &b)
    };
    let stsz = {
        let mut b = 0u32.to_be_bytes().to_vec();
        b.extend_from_slice(&(t_samples.len() as u32).to_be_bytes());
        for s in t_samples {
            b.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
        }
        full_boxed(b"stsz", 0, 0, &b)
    };
    let stss = if t_samples.iter().all(|s| s.sync) {
        Vec::new()
    } else {
        let syncs: Vec<u32> = t_samples
            .iter()
            .enumerate()
            .filter(|(_, s)| s.sync)
            .map(|(i, _)| i as u32 + 1)
            .collect();
        let mut b = (syncs.len() as u32).to_be_bytes().to_vec();
        for s in syncs {
            b.extend_from_slice(&s.to_be_bytes());
        }
        full_boxed(b"stss", 0, 0, &b)
    };
    // ISO/IEC 14496-12 §8.7.5: `stco` (32-bit offsets) whenever the
    // chunk offset fits, `co64` only when it does not — several
    // third-party readers refuse a table without `stco`.
    let chunk = {
        let mut b = 1u32.to_be_bytes().to_vec();
        if let Ok(off32) = u32::try_from(chunk_offset) {
            b.extend_from_slice(&off32.to_be_bytes());
            full_boxed(b"stco", 0, 0, &b)
        } else {
            b.extend_from_slice(&chunk_offset.to_be_bytes());
            full_boxed(b"co64", 0, 0, &b)
        }
    };
    let mut out = Vec::new();
    out.extend_from_slice(&stts);
    out.extend_from_slice(&stsc);
    out.extend_from_slice(&stsz);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&stss);
    out
}

/// Shift every construction-method-0 extent offset of the `iloc` inside
/// a serialized `meta` box by `delta`; `override_extent = (item_id,
/// offset, length)` re-points that item's (single) extent instead. The
/// writer always emits `iloc` v1 / v2 with 8-byte offsets and lengths,
/// so the patch is in place.
fn relocate_iloc(
    meta: &mut [u8],
    delta: i128,
    override_extent: Option<(u32, u64, u64)>,
) -> Result<()> {
    let body_start = 8 + 4; // box header + FullBox
    let mut cursor = body_start;
    while cursor + 8 <= meta.len() {
        let size = u32::from_be_bytes([
            meta[cursor],
            meta[cursor + 1],
            meta[cursor + 2],
            meta[cursor + 3],
        ]) as usize;
        if size < 8 || cursor + size > meta.len() {
            return Err(HeifError::invalid("relocate: malformed meta child"));
        }
        if &meta[cursor + 4..cursor + 8] == b"iloc" {
            let b = &mut meta[cursor + 8..cursor + size];
            let version = b[0];
            let mut p = 4usize;
            let offset_size = (b[p] >> 4) as usize;
            let length_size = (b[p] & 0x0f) as usize;
            let base_offset_size = (b[p + 1] >> 4) as usize;
            let index_size = if version >= 1 {
                (b[p + 1] & 0x0f) as usize
            } else {
                0
            };
            p += 2;
            let count = if version < 2 {
                let c = u16::from_be_bytes([b[p], b[p + 1]]) as usize;
                p += 2;
                c
            } else {
                let c = u32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]) as usize;
                p += 4;
                c
            };
            for _ in 0..count {
                let item_id = if version < 2 {
                    let v = u16::from_be_bytes([b[p], b[p + 1]]) as u32;
                    p += 2;
                    v
                } else {
                    let v = u32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]);
                    p += 4;
                    v
                };
                let cm = if version >= 1 {
                    let w = u16::from_be_bytes([b[p], b[p + 1]]);
                    p += 2;
                    (w & 0x0f) as u8
                } else {
                    0
                };
                p += 2; // data_reference_index
                p += base_offset_size;
                let extents = u16::from_be_bytes([b[p], b[p + 1]]) as usize;
                p += 2;
                for _ in 0..extents {
                    p += index_size;
                    let over = override_extent.filter(|(id, _, _)| *id == item_id);
                    if let (Some((_, off, len)), true) =
                        (over, offset_size == 8 && length_size == 8)
                    {
                        b[p..p + 8].copy_from_slice(&off.to_be_bytes());
                        b[p + 8..p + 16].copy_from_slice(&len.to_be_bytes());
                    } else if cm == 0 && offset_size == 8 {
                        let mut o = [0u8; 8];
                        o.copy_from_slice(&b[p..p + 8]);
                        let v = (u64::from_be_bytes(o) as i128 + delta) as u64;
                        b[p..p + 8].copy_from_slice(&v.to_be_bytes());
                    } else if cm == 0 {
                        return Err(HeifError::unsupported(
                            "relocate: iloc offsets are not 8 bytes",
                        ));
                    }
                    p += offset_size + length_size;
                }
            }
            return Ok(());
        }
        cursor += size;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hvcc::HevcConfig;
    use crate::props::{Colr, Ispe, Pixi};

    fn hvcc() -> HevcConfig {
        let raw = crate::hvcc::tests::sample_record();
        HevcConfig::parse(&raw).unwrap()
    }

    #[test]
    fn presentation_size_follows_clap_and_pasp() {
        use crate::props::{Clap, Pasp};
        // No clap / pasp: the coded size.
        assert_eq!(presentation_size(64, 48, &[]), (64 << 16, 48 << 16));
        // An integer clean aperture over a padded picture.
        let crop = Clap::new(33, 1, 17, 1, -31, 2, -15, 2);
        assert_eq!(
            presentation_size(64, 32, &[Property::Clap(crop)]),
            (33 << 16, 17 << 16)
        );
        // Fractional apertures keep their 16.16 precision.
        let half = Clap::new(67, 2, 35, 2, 0, 1, 0, 1);
        assert_eq!(
            presentation_size(64, 32, &[Property::Clap(half)]),
            ((67 << 16) / 2, (35 << 16) / 2)
        );
        // A non-square pixel scales the horizontal dimension after the
        // aperture; a square one changes nothing.
        let wide = [Property::Pasp(Pasp::new(4, 3)), Property::Clap(crop)];
        assert_eq!(presentation_size(64, 32, &wide), ((44 << 16), 17 << 16));
        assert_eq!(
            presentation_size(64, 32, &[Property::Pasp(Pasp::new(5, 5))]),
            (64 << 16, 32 << 16)
        );
        // Degenerate boxes are ignored.
        let zero = Clap::new(33, 0, 17, 1, 0, 1, 0, 1);
        assert_eq!(
            presentation_size(
                64,
                32,
                &[Property::Clap(zero), Property::Pasp(Pasp::new(0, 1))]
            ),
            (64 << 16, 32 << 16)
        );
    }

    fn std_props(w: u32, h: u32) -> Vec<(Property, bool)> {
        vec![
            (Property::HvcC(hvcc()), true),
            (
                Property::Ispe(Ispe {
                    width: w,
                    height: h,
                }),
                false,
            ),
            (
                Property::Pixi(Pixi {
                    bits_per_channel: vec![8, 8, 8],
                }),
                false,
            ),
            (Property::Colr(Colr::MIAF_DEFAULT), false),
        ]
    }

    #[test]
    fn writes_a_collection_that_parses_and_is_miaf_conformant() {
        let mut w = HeifWriter::new();
        let tiles: Vec<u32> = (0..4)
            .map(|i| w.add_coded_item(ITEM_TYPE_HVC1, vec![i as u8; 16], std_props(64, 64)))
            .collect();
        let grid = w
            .add_grid(
                GridDescriptor {
                    rows: 2,
                    columns: 2,
                    output_width: 128,
                    output_height: 128,
                },
                &tiles,
                vec![(Property::Colr(Colr::MIAF_DEFAULT), false)],
            )
            .unwrap();
        let thumb = w.add_thumbnail(grid, ITEM_TYPE_HVC1, vec![9; 8], std_props(64, 64));
        let alpha = w.add_alpha(grid, ITEM_TYPE_HVC1, vec![7; 8], std_props(128, 128), false);
        let exif = w.add_exif(grid, b"II*\0\x08\0\0\0");
        let xmp = w.add_xmp(grid, "<x:xmpmeta/>");
        w.set_primary(grid);
        let bytes = w.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        assert!(f.file_type.has_brand(&BRAND_HEIC));
        assert!(f.file_type.has_brand(&BRAND_MIF1));
        assert!(f.file_type.has_brand(&BRAND_MIAF));
        let meta = f.meta().unwrap();
        assert_eq!(meta.primary_item_id, Some(grid));
        assert_eq!(meta.items.len(), 9);
        assert_eq!(meta.derivation_inputs(grid), tiles);
        assert_eq!(meta.thumbnails_of(grid), vec![thumb]);
        assert_eq!(meta.auxiliaries_of(grid), vec![alpha]);
        assert_eq!(meta.metadata_of(grid), vec![exif, xmp]);
        assert!(meta.item(alpha).unwrap().is_hidden());
        // The ipco is a pool: every distinct property box is written
        // once. The 4 tiles, the alpha and the thumbnail carry the
        // same hvcC bytes here, so the file holds exactly one; the
        // tiles share ispe / pixi / colr, the thumbnail its own ispe,
        // the alpha its auxC + pixi.
        let hvcc_count = meta
            .properties
            .iter()
            .filter(|p| &p.box_type == b"hvcC")
            .count();
        assert_eq!(hvcc_count, 1, "one shared hvcC");
        assert!(meta.properties.len() <= 8, "{}", meta.properties.len());
        for id in tiles.iter().chain([&alpha, &thumb]) {
            assert!(
                meta.properties_of(*id)
                    .iter()
                    .any(|(_, p, essential)| &p.box_type == b"hvcC" && *essential),
                "item {id} references the shared hvcC as essential"
            );
        }
        assert_eq!(f.item_data(tiles[2]).unwrap().as_ref(), &[2u8; 16]);
        assert_eq!(f.item_data(grid).unwrap().len(), 8);
        assert_eq!(
            f.item_data(exif).unwrap().as_ref(),
            b"\0\0\0\0II*\0\x08\0\0\0"
        );
        assert!(meta.item(xmp).unwrap().is_xmp());
        let graph = crate::derived::build_primary_graph(&f).unwrap();
        assert_eq!(graph.inputs.len(), 4);
        assert!(graph.alpha.is_some());
        let rep = crate::miaf::check(&f, crate::miaf::MiafProfile::Miaf).unwrap();
        assert!(rep.is_conformant(), "{:#?}", rep.violations);
        // MIAF §7.2.1.13: thumbnail and metadata bodies precede the primary chain.
        let thumb_off = f.item_file_spans(thumb).unwrap()[0].0;
        let tile_off = f.item_file_spans(tiles[0]).unwrap()[0].0;
        assert!(thumb_off < tile_off);
    }

    #[test]
    fn validation_rejects_incomplete_items() {
        let mut w = HeifWriter::new();
        let id = w.add_coded_item(ITEM_TYPE_HVC1, vec![1], vec![]);
        w.set_primary(id);
        assert!(w.write_to_vec().is_err(), "no ispe / hvcC");
        let mut w = HeifWriter::new();
        w.add_coded_item(ITEM_TYPE_HVC1, vec![1], std_props(1, 1));
        assert!(w.write_to_vec().is_err(), "no primary");
        let mut w = HeifWriter::new();
        let id = w.add_coded_item(ITEM_TYPE_HVC1, vec![1], std_props(1, 1));
        w.set_primary(id);
        w.add_reference(reference::THMB, 99, vec![id]);
        assert!(w.write_to_vec().is_err(), "dangling reference");
    }

    #[test]
    fn identity_and_overlay_round_trip() {
        let mut w = HeifWriter::new();
        let base = w.add_coded_item(ITEM_TYPE_HVC1, vec![1; 4], std_props(64, 64));
        let stamp = w.add_coded_item(ITEM_TYPE_HVC1, vec![2; 4], std_props(16, 16));
        let ovl = w
            .add_overlay(
                OverlayDescriptor {
                    canvas_fill: [0, 0, 0, 65535],
                    output_width: 64,
                    output_height: 64,
                    offsets: vec![(0, 0), (8, 8)],
                },
                &[base, stamp],
                vec![],
            )
            .unwrap();
        let iden = w.add_identity(
            ovl,
            vec![
                (
                    Property::Ispe(Ispe {
                        width: 64,
                        height: 64,
                    }),
                    false,
                ),
                (Property::Irot(crate::props::Irot { angle: 1 }), true),
            ],
        );
        w.set_primary(iden);
        let bytes = w.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        let g = crate::derived::build_primary_graph(&f).unwrap();
        assert_eq!(
            g.chain_types(),
            vec![ITEM_TYPE_IDEN, ITEM_TYPE_IOVL, ITEM_TYPE_HVC1]
        );
        assert_eq!(g.output_size().unwrap(), (64, 64));
        let rep = crate::miaf::check(&f, crate::miaf::MiafProfile::Miaf).unwrap();
        assert!(rep.is_conformant(), "{:#?}", rep.violations);
    }

    #[test]
    fn sequence_writer_round_trips_through_the_track_walker() {
        let mut sw = SequenceWriter::new(ITEM_TYPE_HVC1, Property::HvcC(hvcc()), 64, 64, 30);
        sw.push_sample(vec![1; 10], 1, true);
        sw.push_sample(vec![2; 12], 1, false);
        sw.push_sample(vec![3; 14], 2, true);
        let mut still = HeifWriter::new();
        let id = still.add_coded_item(ITEM_TYPE_HVC1, vec![1; 10], std_props(64, 64));
        still.set_primary(id);
        sw.still = Some(still);
        let bytes = sw.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        assert!(f.file_type.has_brand(&BRAND_MSF1));
        assert!(f.file_type.has_brand(&BRAND_HEVC));
        let mv = crate::sequence::parse_movie(&f).unwrap().unwrap();
        assert_eq!(mv.timescale, 30);
        let t = &mv.tracks[0];
        assert_eq!(&t.handler, b"pict");
        assert_eq!(t.samples.len(), 3);
        assert_eq!(t.samples[1].dts, 1);
        assert!(!t.samples[1].is_sync);
        assert_eq!(t.samples[2].duration, 2);
        assert_eq!(
            crate::sequence::sample_bytes(&f, &t.samples[2]).unwrap(),
            &[3u8; 14]
        );
        let e = t.primary_entry().unwrap();
        assert!(e.hvcc.is_some() && e.ccst.is_some());
        assert_eq!(f.item_data(id).unwrap().as_ref(), &[1u8; 10]);
        assert_eq!(f.primary_item().unwrap().id, id);
        let rep = crate::miaf::check(&f, crate::miaf::MiafProfile::Miaf).unwrap();
        assert!(rep.is_conformant(), "{:#?}", rep.violations);
    }

    #[test]
    fn sequence_writer_brand_override_and_cover_alias() {
        let mut sw = SequenceWriter::new(ITEM_TYPE_HVC1, Property::HvcC(hvcc()), 64, 64, 30)
            .with_brands(*b"avis", vec![*b"avis", *b"msf1", *b"iso8", *b"mif1"]);
        sw.push_sample(vec![1; 10], 1, true);
        sw.push_sample(vec![2; 12], 1, true);
        let mut still = HeifWriter::new();
        // The queued body is ignored once the primary aliases a sample.
        let id = still.add_coded_item(ITEM_TYPE_HVC1, vec![9; 99], std_props(64, 64));
        still.set_primary(id);
        sw.still = Some(still);
        sw.cover_sample = Some(1);
        let bytes = sw.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        assert_eq!(f.file_type.major_brand, *b"avis");
        assert_eq!(
            f.file_type.compatible_brands,
            vec![*b"avis", *b"msf1", *b"iso8", *b"mif1"]
        );
        assert!(!f.file_type.has_brand(&BRAND_HEVC));
        let mv = crate::sequence::parse_movie(&f).unwrap().unwrap();
        let t = &mv.tracks[0];
        assert_eq!(f.item_data(id).unwrap().as_ref(), &[2u8; 12]);
        let span = f.item_file_spans(id).unwrap()[0];
        assert_eq!(
            span,
            (
                t.samples[1].offset as usize,
                t.samples[1].offset as usize + 12
            )
        );
        // No duplicate bytes: the mdat holds exactly the samples.
        let mdat = f.top_level.iter().find(|h| &h.box_type == b"mdat").unwrap();
        assert_eq!(mdat.end() - mdat.payload_start, 22);
        assert!(!bytes.windows(99).any(|w| w == [9u8; 99]));
        let rep = crate::miaf::check(&f, crate::miaf::MiafProfile::Miaf).unwrap();
        assert!(rep.is_conformant(), "{:#?}", rep.violations);
        // Out-of-range alias is refused.
        sw.cover_sample = Some(7);
        assert!(sw.write_to_vec().is_err());
    }

    #[test]
    fn raw_metadata_bodies_item_names_and_group_flags() {
        let mut w = HeifWriter::new();
        let id = w.add_coded_item(ITEM_TYPE_HVC1, vec![1; 4], std_props(8, 8));
        w.set_primary(id);
        w.set_item_name(id, "primary\0image");
        let exif = w.add_exif_raw(id, b"\0\0\0\x06XXXXXXMM\0*".to_vec());
        let xmp = w.add_xmp_bytes(id, vec![0xff, 0xfe, b'<', b'x', b'/', b'>']);
        let uri = w.add_metadata_item(id, *b"uri ", None, b"custom".to_vec());
        w.set_item_name(uri, "note");
        w.add_entity_group_with_flags(*b"altr", 5, 0x12_3456, vec![id, exif]);
        let bytes = w.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        let meta = f.meta().unwrap();
        assert_eq!(meta.item(id).unwrap().name, "primaryimage");
        assert_eq!(meta.item(uri).unwrap().name, "note");
        assert_eq!(
            f.item_data(exif).unwrap().as_ref(),
            b"\0\0\0\x06XXXXXXMM\0*"
        );
        let body = f.item_data(exif).unwrap();
        let off = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
        assert_eq!(&body[4 + off..], b"MM\0*");
        assert_eq!(
            f.item_data(xmp).unwrap().as_ref(),
            &[0xff, 0xfe, b'<', b'x', b'/', b'>']
        );
        assert!(meta.item(xmp).unwrap().is_xmp());
        assert_eq!(meta.item(uri).unwrap().item_type, *b"uri ");
        assert_eq!(meta.metadata_of(id), vec![exif, xmp, uri]);
        let g = &meta.entity_groups[0];
        assert_eq!((g.version, g.flags, g.group_id), (0, 0x12_3456, 5));
        assert_eq!(g.entity_ids, vec![id, exif]);
    }

    #[test]
    fn tone_map_item_layout_follows_the_amendment() {
        let mut w = HeifWriter::new();
        let base = w.add_coded_item(ITEM_TYPE_HVC1, vec![1; 4], std_props(64, 48));
        let mut gprops = std_props(32, 24);
        gprops.retain(|(p, _)| !matches!(p, Property::Colr(_)));
        gprops.push((
            Property::Colr(Colr::Nclx {
                primaries: 2,
                transfer: 2,
                matrix: 2,
                full_range: true,
            }),
            false,
        ));
        let gain = w.add_coded_item(ITEM_TYPE_HVC1, vec![2; 4], gprops);
        let meta_in = crate::gainmap::GainMapMetadata {
            minimum_version: 0,
            writer_version: 0,
            is_multichannel: false,
            use_base_colour_space: true,
            base_hdr_headroom: crate::gainmap::Rational { num: 0, den: 1 },
            alternate_hdr_headroom: crate::gainmap::Rational { num: 3, den: 1 },
            channels: vec![crate::gainmap::GainMapChannel {
                gain_map_min: crate::gainmap::Rational { num: -1, den: 1 },
                gain_map_max: crate::gainmap::Rational { num: 3, den: 1 },
                gamma: crate::gainmap::Rational { num: 1, den: 1 },
                base_offset: crate::gainmap::Rational { num: 1, den: 64 },
                alternate_offset: crate::gainmap::Rational { num: 1, den: 64 },
            }],
        };
        let alt = Colr::Nclx {
            primaries: 1,
            transfer: 16,
            matrix: 6,
            full_range: true,
        };
        // Wrong argument shapes are refused.
        assert!(
            w.add_tone_map(
                base,
                gain,
                &meta_in,
                Property::Irot(crate::props::Irot { angle: 0 }),
                vec![]
            )
            .is_err()
        );
        assert!(
            w.add_tone_map(base, 99, &meta_in, Property::Colr(alt.clone()), vec![])
                .is_err()
        );
        let tmap = w
            .add_tone_map(base, gain, &meta_in, Property::Colr(alt.clone()), vec![])
            .unwrap();
        w.set_primary(base);
        let bytes = w.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        assert!(f.file_type.has_brand(&BRAND_TMAP), "§10.2.6 brand");
        let m = f.meta().unwrap();
        assert_eq!(m.derivation_inputs(tmap), vec![base, gain]);
        assert!(m.item(gain).unwrap().is_hidden());
        assert!(!m.item(tmap).unwrap().is_hidden());
        let body = f.item_data(tmap).unwrap();
        assert_eq!(body[0], 0, "ToneMapImage version");
        assert_eq!(
            crate::gainmap::GainMapMetadata::parse_tmap_body(&body).unwrap(),
            meta_in
        );
        assert_eq!(m.location(tmap).unwrap().construction_method, 1, "idat");
        let props = crate::props::ItemProperties::resolve(m, tmap).unwrap();
        assert_eq!(props.ispe().map(|i| (i.width, i.height)), Some((64, 48)));
        assert_eq!(props.nclx(), Some(&alt));
        assert!(
            props
                .entries
                .iter()
                .any(|e| matches!(e.property, Property::Colr(_)) && e.essential)
        );
        let g = &m.entity_groups[0];
        assert_eq!(
            (g.grouping_type, g.entity_ids.clone()),
            (*b"altr", vec![tmap, base])
        );
        assert!(g.group_id != base && g.group_id != gain && g.group_id != tmap);
        let rep = crate::miaf::check(&f, crate::miaf::MiafProfile::Miaf).unwrap();
        assert!(rep.is_conformant(), "{:#?}", rep.violations);
        // A brand override still gets the mandatory tmap brand.
        let w2 = w
            .clone()
            .with_brands(BRAND_AVIF, vec![BRAND_AVIF, BRAND_MIF1]);
        let f2 = HeifFile::from_vec(w2.write_to_vec().unwrap()).unwrap();
        assert!(f2.file_type.has_brand(&BRAND_TMAP));
        // Missing brand / bad version / unspecified-colr rules fire.
        let mut bad = bytes.clone();
        let at = bad.windows(4).position(|w| w == b"tmap").unwrap();
        bad[at..at + 4].copy_from_slice(b"zzzz");
        let fb = HeifFile::parse(&bad).unwrap();
        let rep = crate::miaf::check(&fb, crate::miaf::MiafProfile::Miaf).unwrap();
        assert!(
            rep.violations.iter().any(|v| v.clause == "HEIF-A1 10.2.6"),
            "{:#?}",
            rep.violations
        );
    }

    #[test]
    fn sample_entry_hdr_boxes_round_trip() {
        let mut sw = SequenceWriter::new(ITEM_TYPE_HVC1, Property::HvcC(hvcc()), 64, 64, 30);
        let mdcv = crate::props::Mdcv {
            display_primaries: [(34000, 16000), (13250, 34500), (7500, 3000)],
            white_point: (15635, 16450),
            max_luminance: 10_000_000,
            min_luminance: 50,
        };
        let amve = crate::props::Amve {
            ambient_illuminance: 314_000,
            ambient_light_x: 15635,
            ambient_light_y: 16450,
        };
        let cclv = crate::props::Cclv {
            cancel: false,
            persistence: false,
            primaries: Some([(1, 2), (3, 4), (5, 6)]),
            min_luminance: Some(0),
            max_luminance: Some(1000),
            avg_luminance: None,
        };
        sw.entry_properties.push(Property::Clli(crate::props::Clli {
            max_content_light_level: 4000,
            max_pic_average_light_level: 400,
        }));
        sw.entry_properties.push(Property::Mdcv(mdcv));
        sw.entry_properties.push(Property::Cclv(cclv));
        sw.entry_properties.push(Property::Amve(amve));
        sw.push_sample(vec![1; 10], 1, true);
        let bytes = sw.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        let mv = crate::sequence::parse_movie(&f).unwrap().unwrap();
        let e = mv.tracks[0].primary_entry().unwrap();
        assert_eq!(e.clli.map(|c| c.max_content_light_level), Some(4000));
        assert_eq!(e.mdcv, Some(mdcv));
        assert_eq!(e.cclv, Some(cclv));
        assert_eq!(e.amve, Some(amve));
        // Plain boxes on the wire: 8-byte header + body.
        let amve_box = e.children.iter().find(|c| &c.box_type == b"amve").unwrap();
        assert_eq!(amve_box.body.len(), 8);
        let cclv_box = e.children.iter().find(|c| &c.box_type == b"cclv").unwrap();
        assert_eq!(cclv_box.body.len(), 1 + 24 + 8);
    }

    #[test]
    fn large_ids_switch_to_32_bit_boxes() {
        let mut w = HeifWriter::new();
        w.next_id = 70_000;
        let id = w.add_coded_item(ITEM_TYPE_HVC1, vec![1], std_props(1, 1));
        w.set_primary(id);
        let bytes = w.write_to_vec().unwrap();
        let f = HeifFile::parse(&bytes).unwrap();
        assert_eq!(f.primary_item().unwrap().id, 70_000);
        assert_eq!(f.meta().unwrap().items[0].version, 3);
    }
}
