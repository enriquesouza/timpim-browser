/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Minimal ISOBMFF/HEIF demuxing for AVIF still images: the `meta` box
//! (items, locations, properties, references) is all we need; sample data
//! is reached through `iloc` extents. All parsing is bounds-checked — the
//! input is untrusted network data.

use std::collections::HashMap;
use std::ops::Range;

use crate::{AvifError, Result};

pub(crate) type ItemId = u32;

const MAX_ITEMS: usize = 4096;
const MAX_PROPERTIES: usize = 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Nclx {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

#[derive(Clone, Debug)]
enum Property {
    Av1ConfigObus(Vec<u8>),
    Nclx(Nclx),
    // Clockwise quarter turns already converted from `irot`'s
    // counter-clockwise angle.
    Rotation(u8),
    // `imir` axis: true = mirror about the vertical axis.
    Mirror(bool),
    AuxAlpha,
    Other,
}

#[derive(Clone, Debug, Default)]
struct Item {
    item_type: Option<String>,
    construction_method: u16,
    extents: Vec<(u64, u64)>,
}

pub(crate) struct AvifFile<'a> {
    items: HashMap<ItemId, Item>,
    properties: Vec<Property>,
    associations: HashMap<ItemId, Vec<usize>>,
    /// (from item, reference type, referenced items)
    references: Vec<(ItemId, [u8; 4], Vec<ItemId>)>,
    primary: Option<ItemId>,
    idat: &'a [u8],
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .ok_or(AvifError::Malformed("unexpected end of box"))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize) -> Result<()> {
        self.take(len).map(|_| ())
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    /// Big-endian integer of 0, 4 or 8 bytes, as used by `iloc` fields.
    fn be_uint(&mut self, bytes: u8) -> Result<u64> {
        let mut value = 0u64;
        for byte in self.take(bytes as usize)? {
            value = (value << 8) | *byte as u64;
        }
        Ok(value)
    }

    fn fourcc(&mut self) -> Result<[u8; 4]> {
        Ok(self.take(4)?.try_into().unwrap())
    }
}

/// One parsed box: its type and the payload range within the input.
struct RawBox {
    typ: [u8; 4],
    payload: Range<usize>,
}

fn read_boxes(data: &[u8], mut pos: usize, end: usize) -> Result<Vec<RawBox>> {
    let mut boxes = Vec::new();
    while pos + 8 <= end {
        let mut reader = Reader {
            data: &data[pos..end],
            pos: 0,
        };
        let size32 = reader.u32()?;
        let typ = reader.fourcc()?;
        let (header, size) = match size32 {
            1 => (
                16,
                u64::from_be_bytes(reader.take(8)?.try_into().unwrap()) as usize,
            ),
            0 => (8, end - pos),
            n => (8, n as usize),
        };
        if size < header || pos + size > end {
            return Err(AvifError::Malformed("box size out of bounds"));
        }
        boxes.push(RawBox {
            typ,
            payload: (pos + header)..(pos + size),
        });
        pos += size;
    }
    Ok(boxes)
}

pub(crate) fn has_avif_brand(data: &[u8]) -> bool {
    let Ok(boxes) = read_boxes(data, 0, data.len()) else {
        return false;
    };
    let Some(ftyp) = boxes.first().filter(|b| &b.typ == b"ftyp") else {
        return false;
    };
    let payload = &data[ftyp.payload.clone()];
    if payload.len() < 8 {
        return false;
    }
    let is_avif = |brand: &[u8]| brand == b"avif" || brand == b"avis";
    if is_avif(&payload[0..4]) {
        return true;
    }
    payload[8..]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|brand| is_avif(brand))
}

impl<'a> AvifFile<'a> {
    pub(crate) fn parse(data: &'a [u8]) -> Result<Self> {
        if !has_avif_brand(data) {
            return Err(AvifError::NotAvif);
        }
        let top = read_boxes(data, 0, data.len())?;
        let meta = top
            .iter()
            .find(|b| &b.typ == b"meta")
            .ok_or(AvifError::Malformed("missing meta box"))?;
        // `meta` is a full box: skip version/flags before its children.
        let children = read_boxes(data, meta.payload.start + 4, meta.payload.end)?;
        let mut file = AvifFile {
            items: HashMap::new(),
            properties: Vec::new(),
            associations: HashMap::new(),
            references: Vec::new(),
            primary: None,
            idat: &[],
        };
        for child in &children {
            let payload = &data[child.payload.clone()];
            match &child.typ {
                b"pitm" => file.parse_pitm(payload)?,
                b"iloc" => file.parse_iloc(payload)?,
                b"iinf" => file.parse_iinf(data, child)?,
                b"iref" => file.parse_iref(data, child)?,
                b"iprp" => file.parse_iprp(data, child)?,
                b"idat" => file.idat = payload,
                _ => {},
            }
        }
        Ok(file)
    }

    fn parse_pitm(&mut self, payload: &[u8]) -> Result<()> {
        let mut reader = Reader::new(payload);
        let version = reader.u8()?;
        reader.skip(3)?;
        self.primary = Some(if version == 0 {
            reader.u16()? as ItemId
        } else {
            reader.u32()?
        });
        Ok(())
    }

    fn parse_iloc(&mut self, payload: &[u8]) -> Result<()> {
        let mut reader = Reader::new(payload);
        let version = reader.u8()?;
        reader.skip(3)?;
        let sizes = reader.u8()?;
        let (offset_size, length_size) = (sizes >> 4, sizes & 0xf);
        let sizes = reader.u8()?;
        let (base_offset_size, index_size) = (sizes >> 4, sizes & 0xf);
        let item_count = match version {
            0 | 1 => reader.u16()? as usize,
            2 => reader.u32()? as usize,
            _ => return Err(AvifError::Unsupported("iloc version")),
        };
        if item_count > MAX_ITEMS {
            return Err(AvifError::Malformed("too many items"));
        }
        for _ in 0..item_count {
            let item_id: ItemId = match version {
                2 => reader.u32()?,
                _ => reader.u16()? as ItemId,
            };
            let construction_method = if version == 1 || version == 2 {
                reader.u16()? & 0xf
            } else {
                0
            };
            reader.skip(2)?; // data_reference_index (0 = this file)
            let base_offset = reader.be_uint(base_offset_size)?;
            let extent_count = reader.u16()? as usize;
            if extent_count > 4096 {
                return Err(AvifError::Malformed("too many extents"));
            }
            let mut extents = Vec::with_capacity(extent_count);
            for _ in 0..extent_count {
                if (version == 1 || version == 2) && index_size > 0 {
                    reader.be_uint(index_size)?; // extent_index, unused
                }
                let offset = base_offset
                    .checked_add(reader.be_uint(offset_size)?)
                    .ok_or(AvifError::Malformed("extent offset overflow"))?;
                let length = reader.be_uint(length_size)?;
                extents.push((offset, length));
            }
            let item = self.items.entry(item_id).or_default();
            item.construction_method = construction_method;
            item.extents = extents;
        }
        Ok(())
    }

    fn parse_iinf(&mut self, data: &'a [u8], iinf: &RawBox) -> Result<()> {
        let mut reader = Reader::new(&data[iinf.payload.clone()]);
        let version = reader.u8()?;
        reader.skip(3)?;
        let entry_count = if version == 0 {
            reader.u16()? as usize
        } else {
            reader.u32()? as usize
        };
        let children_start = iinf.payload.start + reader.pos;
        let children = read_boxes(data, children_start, iinf.payload.end)?;
        for child in children
            .iter()
            .filter(|b| &b.typ == b"infe")
            .take(entry_count)
        {
            let mut reader = Reader::new(&data[child.payload.clone()]);
            let version = reader.u8()?;
            reader.skip(3)?;
            if version >= 2 {
                let item_id: ItemId = if version == 2 {
                    reader.u16()? as ItemId
                } else {
                    reader.u32()?
                };
                reader.skip(2)?; // item_protection_index
                let item_type = reader.fourcc()?;
                self.items.entry(item_id).or_default().item_type =
                    Some(String::from_utf8_lossy(&item_type).into_owned());
            }
        }
        Ok(())
    }

    fn parse_iref(&mut self, data: &'a [u8], iref: &RawBox) -> Result<()> {
        let version = data
            .get(iref.payload.start)
            .copied()
            .ok_or(AvifError::Malformed("truncated iref"))?;
        let children = read_boxes(data, iref.payload.start + 4, iref.payload.end)?;
        for child in &children {
            let mut reader = Reader::new(&data[child.payload.clone()]);
            let from: ItemId = if version == 0 {
                reader.u16()? as ItemId
            } else {
                reader.u32()?
            };
            let count = reader.u16()? as usize;
            let mut referenced = Vec::with_capacity(count);
            for _ in 0..count {
                referenced.push(if version == 0 {
                    reader.u16()? as ItemId
                } else {
                    reader.u32()?
                });
            }
            self.references.push((from, child.typ, referenced));
        }
        Ok(())
    }

    fn parse_iprp(&mut self, data: &'a [u8], iprp: &RawBox) -> Result<()> {
        let children = read_boxes(data, iprp.payload.start, iprp.payload.end)?;
        for child in &children {
            match &child.typ {
                b"ipco" => {
                    let properties = read_boxes(data, child.payload.start, child.payload.end)?;
                    if properties.len() > MAX_PROPERTIES {
                        return Err(AvifError::Malformed("too many item properties"));
                    }
                    for property in &properties {
                        self.properties
                            .push(parse_property(property, &data[property.payload.clone()]));
                    }
                },
                b"ipma" => self.parse_ipma(&data[child.payload.clone()])?,
                _ => {},
            }
        }
        Ok(())
    }

    fn parse_ipma(&mut self, payload: &[u8]) -> Result<()> {
        let mut reader = Reader::new(payload);
        let version = reader.u8()?;
        let flags = reader.be_uint(3)? as u32;
        let large_indices = flags & 1 == 1;
        let entry_count = reader.u32()? as usize;
        if entry_count > MAX_ITEMS {
            return Err(AvifError::Malformed("too many ipma entries"));
        }
        for _ in 0..entry_count {
            let item_id: ItemId = if version < 1 {
                reader.u16()? as ItemId
            } else {
                reader.u32()?
            };
            let association_count = reader.u8()? as usize;
            let mut associations = Vec::with_capacity(association_count);
            for _ in 0..association_count {
                // Top bit is the "essential" flag; the rest is the 1-based
                // property index (7 or 15 bits).
                let raw = if large_indices {
                    reader.u16()? as usize
                } else {
                    reader.u8()? as usize
                };
                let index = raw & if large_indices { 0x7fff } else { 0x7f };
                if index > 0 && index <= self.properties.len() {
                    // Stored 0-based for direct indexing.
                    associations.push(index - 1);
                }
            }
            self.associations.insert(item_id, associations);
        }
        Ok(())
    }

    pub(crate) fn primary_item_id(&self) -> Result<ItemId> {
        self.primary.ok_or(AvifError::Unsupported(
            "no primary item (sequence-only file)",
        ))
    }

    pub(crate) fn item_type(&self, item: ItemId) -> Option<String> {
        self.items
            .get(&item)
            .and_then(|item| item.item_type.clone())
    }

    /// Concatenate an item's extents into its payload bytes.
    pub(crate) fn item_data(&self, data: &[u8], item: ItemId) -> Result<Vec<u8>> {
        let item = self
            .items
            .get(&item)
            .ok_or(AvifError::Malformed("unknown item in iloc reference"))?;
        let source = match item.construction_method {
            0 => data,
            1 => self.idat,
            _ => return Err(AvifError::Unsupported("iloc construction method")),
        };
        let total: u64 = item.extents.iter().map(|(_, len)| *len).sum();
        if total > (1 << 31) {
            return Err(AvifError::Malformed("item data too large"));
        }
        let mut payload = Vec::with_capacity(total as usize);
        for (offset, length) in &item.extents {
            let range = (*offset as usize)
                .checked_add(*length as usize)
                .filter(|end| *end <= source.len())
                .map(|end| *offset as usize..end)
                .ok_or(AvifError::Malformed("extent out of bounds"))?;
            payload.extend_from_slice(&source[range]);
        }
        Ok(payload)
    }

    fn properties_of(&self, item: ItemId) -> impl Iterator<Item = &Property> {
        self.associations
            .get(&item)
            .into_iter()
            .flatten()
            .map(|index| &self.properties[*index])
    }

    pub(crate) fn config_obus(&self, item: ItemId) -> &[u8] {
        for property in self.properties_of(item) {
            if let Property::Av1ConfigObus(obus) = property {
                return obus;
            }
        }
        &[]
    }

    pub(crate) fn nclx_color(&self, item: ItemId) -> Option<crate::color::ColorInfo> {
        for property in self.properties_of(item) {
            if let Property::Nclx(nclx) = property {
                return Some(crate::color::ColorInfo {
                    primaries: nclx.primaries,
                    transfer: nclx.transfer,
                    matrix: nclx.matrix,
                    full_range: nclx.full_range,
                });
            }
        }
        None
    }

    pub(crate) fn orientation(&self, item: ItemId) -> (u8, Option<bool>) {
        let mut quarter_turns = 0u8;
        let mut mirrored = None;
        for property in self.properties_of(item) {
            match property {
                Property::Rotation(turns) => quarter_turns = *turns,
                Property::Mirror(vertical_axis) => mirrored = Some(*vertical_axis),
                _ => {},
            }
        }
        (quarter_turns, mirrored)
    }

    /// The alpha auxiliary item for `master`, if any. `auxl` references run
    /// from the auxiliary item to the master item.
    pub(crate) fn alpha_item_id(&self, master: ItemId) -> Option<ItemId> {
        self.references
            .iter()
            .find(|(_, typ, referenced)| typ == b"auxl" && referenced.contains(&master))
            .map(|(from, _, _)| *from)
            .filter(|alpha| {
                self.properties_of(*alpha)
                    .any(|property| matches!(property, Property::AuxAlpha))
            })
    }

    /// The tile items of a derived (`grid`) image, in order.
    pub(crate) fn derived_image_items(&self, item: ItemId) -> Vec<ItemId> {
        self.references
            .iter()
            .find(|(from, typ, _)| *from == item && typ == b"dimg")
            .map(|(_, _, referenced)| referenced.clone())
            .unwrap_or_default()
    }
}

fn parse_property(raw: &RawBox, payload: &[u8]) -> Property {
    match &raw.typ {
        // The first four bytes are AV1CodecConfigurationRecord bitfields;
        // the rest of the box is the configuration OBUs.
        b"av1C" if payload.len() >= 4 => Property::Av1ConfigObus(payload[4..].to_vec()),
        b"colr" if payload.len() >= 11 && &payload[0..4] == b"nclx" => Property::Nclx(Nclx {
            primaries: u16::from_be_bytes(payload[4..6].try_into().unwrap()),
            transfer: u16::from_be_bytes(payload[6..8].try_into().unwrap()),
            matrix: u16::from_be_bytes(payload[8..10].try_into().unwrap()),
            full_range: payload[10] & 0x80 != 0,
        }),
        b"irot" if !payload.is_empty() => {
            // `irot` counts counter-clockwise quarter turns.
            Property::Rotation((4 - (payload[0] & 0x3)) % 4)
        },
        b"imir" if !payload.is_empty() => Property::Mirror(payload[0] & 0x1 == 0),
        b"auxC" => {
            let text = String::from_utf8_lossy(payload);
            if text.contains("auxiliary:alpha") {
                Property::AuxAlpha
            } else {
                Property::Other
            }
        },
        _ => Property::Other,
    }
}
