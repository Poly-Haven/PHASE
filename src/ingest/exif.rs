//! A deliberately small TIFF/EXIF reader: camera make, model, and the orientation hint,
//! plus — for sorting — the handful of capture settings in the Exif and GPS IFDs.
//!
//! The scan needs a camera name from a 64 KB header read without decoding anything, and
//! the JPEG/TIFF thumbnail path needs the orientation tag (rawler already hands us the
//! equivalent for RAW). Sorting additionally needs when a frame was taken, how it was
//! exposed and where, which live one pointer away from IFD0. No preview extraction, no
//! maker notes, no pixel data.
//!
//! Every offset here comes out of a file that may be corrupt or hostile, so nothing is
//! trusted: offsets and lengths are bounds-checked before use, `count * size` is computed
//! in `u64`, string lengths are clamped, and visited IFD offsets are tracked so a
//! self-referential chain terminates instead of looping. There is no indexing that can
//! panic.

use std::collections::HashSet;

/// How much of a file's head is worth reading to find IFD0 and its string values.
/// IFD0 sits at the very start and its values follow immediately; 64 KB is generous.
pub const HEADER_BYTES: usize = 64 * 1024;

const TAG_MAKE: u16 = 0x010F;
const TAG_MODEL: u16 = 0x0110;
const TAG_ORIENTATION: u16 = 0x0112;

/// A model string longer than this is not a model string.
const MAX_STRING_BYTES: u64 = 256;

/// Guards against a corrupt entry count claiming more entries than any real file has.
const MAX_ENTRIES: u16 = 512;

/// How many IFDs we are willing to walk before deciding the file is playing games.
const MAX_IFDS: usize = 16;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Header {
    pub make: Option<String>,
    pub model: Option<String>,
    /// EXIF orientation (1-8) as stored; `None` when absent or out of range.
    pub orientation: Option<u16>,
}

impl Header {
    pub fn is_empty(&self) -> bool {
        self.make.is_none() && self.model.is_none() && self.orientation.is_none()
    }

    /// The camera as a person would write it, if the file says at all.
    pub fn camera(&self) -> Option<String> {
        let model = self.model.as_deref().unwrap_or_default();
        let make = self.make.as_deref().unwrap_or_default();
        if model.is_empty() && make.is_empty() {
            return None;
        }
        Some(super::format_camera(make, model))
    }
}

/// Smallest plausible camera RAW. Real files are megabytes; anything under this is a stub,
/// a truncated transfer, or not a RAW at all.
const MIN_RAW_BYTES: usize = 64 * 1024;

/// Whether these bytes open with a container a RAW decoder should be allowed to touch.
///
/// This gate exists because rawler will sniff unrecognised bytes into *some* format and
/// then trust the dimensions it reads there: handed 4 KB of zeroes it allocated its way
/// past 6 GB before we killed it. An out-of-memory abort is not something `catch_unwind`
/// can save us from, so the cheapest real protection is to never let obvious nonsense
/// reach the decoder. Every RAW format we ingest is one of these containers.
pub fn looks_like_raw(bytes: &[u8]) -> bool {
    if bytes.len() < MIN_RAW_BYTES {
        return false;
    }
    let starts_with = |magic: &[u8]| bytes.starts_with(magic);
    let at = |offset: usize, magic: &[u8]| {
        bytes
            .get(offset..offset.saturating_add(magic.len()))
            .is_some_and(|slice| slice == magic)
    };

    // TIFF, little- and big-endian: NEF, CR2, ARW, DNG, ORF, RW2, PEF, SRW, 3FR, IIQ,
    // KDC, MEF, MOS, ERF, NRW, RWL, SR2, DCR — the overwhelming majority.
    starts_with(b"II\x2a\x00")
        || starts_with(b"MM\x00\x2a")
        // Panasonic RW2 and Olympus ORF use their own TIFF-ish version numbers.
        || starts_with(b"IIU\x00")
        || starts_with(b"IIR\x00")
        || starts_with(b"MMOR")
        // Fujifilm RAF.
        || starts_with(b"FUJIFILM")
        // Sigma X3F.
        || starts_with(b"FOVb")
        // Minolta MRW.
        || starts_with(b"\x00MRM")
        // Canon CR3 is ISO base media, Canon CRW has its own signature.
        || at(4, b"ftyp")
        || at(6, b"HEAPCCDR")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, bytes: [u8; 2]) -> u16 {
        match self {
            Endian::Little => u16::from_le_bytes(bytes),
            Endian::Big => u16::from_be_bytes(bytes),
        }
    }

    fn u32(self, bytes: [u8; 4]) -> u32 {
        match self {
            Endian::Little => u32::from_le_bytes(bytes),
            Endian::Big => u32::from_be_bytes(bytes),
        }
    }
}

/// Read the header tags from the first bytes of a file.
///
/// Returns an empty [`Header`] rather than an error for anything unparseable: a file we
/// cannot read metadata from is not a problem worth failing an ingest over.
pub fn parse(bytes: &[u8]) -> Header {
    // A bare TIFF (every RAW format we handle is one), or JPEG's APP1 Exif segment, whose
    // TIFF block has its own byte order and its own offset origin.
    if let Some(header) = tiff_at(bytes, 0) {
        return header;
    }
    match jpeg_exif_offset(bytes) {
        Some(offset) => tiff_at(bytes, offset).unwrap_or_default(),
        None => Header::default(),
    }
}

/// Byte offset of the TIFF header inside a JPEG's `APP1`/`Exif\0\0` segment.
fn jpeg_exif_offset(bytes: &[u8]) -> Option<usize> {
    if bytes.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut cursor = 2usize;
    loop {
        // Segments may be preceded by fill bytes.
        while bytes.get(cursor) == Some(&0xFF) && bytes.get(cursor + 1) == Some(&0xFF) {
            cursor += 1;
        }
        if bytes.get(cursor)? != &0xFF {
            return None;
        }
        let marker = *bytes.get(cursor + 1)?;
        // Start of scan or end of image: no metadata beyond here.
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let length = u16::from_be_bytes([*bytes.get(cursor + 2)?, *bytes.get(cursor + 3)?]) as usize;
        if length < 2 {
            return None;
        }
        let payload = cursor.checked_add(4)?;
        if marker == 0xE1 && bytes.get(payload..payload.checked_add(6)?)? == b"Exif\0\0" {
            return payload.checked_add(6);
        }
        cursor = cursor.checked_add(2)?.checked_add(length)?;
    }
}

/// Parse a TIFF header and its IFD0 chain, with `base` as the origin all offsets are
/// relative to.
fn tiff_at(bytes: &[u8], base: usize) -> Option<Header> {
    let header = bytes.get(base..base.checked_add(8)?)?;
    let endian = match &header[..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => return None,
    };
    if endian.u16([header[2], header[3]]) != 42 {
        return None;
    }
    let first_ifd = endian.u32([header[4], header[5], header[6], header[7]]) as usize;

    let mut result = Header::default();
    let mut visited = HashSet::new();
    let mut next = first_ifd;
    for _ in 0..MAX_IFDS {
        if next == 0 || !visited.insert(next) {
            break;
        }
        match read_ifd(bytes, base, next, endian, &mut result) {
            Some(following) => next = following,
            None => break,
        }
        // IFD0 carries everything we want; later IFDs describe the thumbnail. Stop as
        // soon as we have what we came for.
        if result.make.is_some() && result.model.is_some() && result.orientation.is_some() {
            break;
        }
    }
    Some(result)
}

/// Read one IFD into `out`, returning the offset of the next one.
fn read_ifd(
    bytes: &[u8],
    base: usize,
    offset: usize,
    endian: Endian,
    out: &mut Header,
) -> Option<usize> {
    let start = base.checked_add(offset)?;
    let count_bytes = bytes.get(start..start.checked_add(2)?)?;
    let entries = endian.u16([count_bytes[0], count_bytes[1]]);
    if entries == 0 || entries > MAX_ENTRIES {
        return None;
    }
    // The whole entry table plus the next-IFD pointer must actually be present.
    let table_len = 2usize.checked_add(12usize.checked_mul(entries as usize)?)?;
    let table_end = start.checked_add(table_len)?;
    bytes.get(start..table_end)?;

    for index in 0..entries as usize {
        let entry_at = start.checked_add(2)?.checked_add(index.checked_mul(12)?)?;
        let entry = match bytes.get(entry_at..entry_at.checked_add(12)?) {
            Some(entry) => entry,
            None => break,
        };
        let tag = endian.u16([entry[0], entry[1]]);
        if !matches!(tag, TAG_MAKE | TAG_MODEL | TAG_ORIENTATION) {
            continue;
        }
        let kind = endian.u16([entry[2], entry[3]]);
        let count = endian.u32([entry[4], entry[5], entry[6], entry[7]]) as u64;
        let value_field = [entry[8], entry[9], entry[10], entry[11]];

        match tag {
            TAG_ORIENTATION => {
                // SHORT, count 1 — always inline, in the first two bytes of the field.
                if kind == 3 && count == 1 {
                    let value = endian.u16([value_field[0], value_field[1]]);
                    if (1..=8).contains(&value) {
                        out.orientation.get_or_insert(value);
                    }
                }
            }
            _ => {
                // ASCII.
                if kind != 2 {
                    continue;
                }
                let Some(text) = read_string(bytes, base, endian, count, value_field, entry_at)
                else {
                    continue;
                };
                let slot = if tag == TAG_MAKE {
                    &mut out.make
                } else {
                    &mut out.model
                };
                if slot.is_none() {
                    *slot = Some(text);
                }
            }
        }
    }

    let next = bytes.get(table_end.checked_sub(4)?..table_end)?;
    Some(endian.u32([next[0], next[1], next[2], next[3]]) as usize)
}

/// Read an ASCII tag value, which lives inline when it fits in the 4-byte value field and
/// at an offset otherwise.
fn read_string(
    bytes: &[u8],
    base: usize,
    endian: Endian,
    count: u64,
    value_field: [u8; 4],
    entry_at: usize,
) -> Option<String> {
    if count == 0 || count > MAX_STRING_BYTES {
        return None;
    }
    let len = count as usize;
    let slice = if count <= 4 {
        // Inline: the bytes are the value field itself.
        bytes.get(entry_at.checked_add(8)?..entry_at.checked_add(8)?.checked_add(len)?)?
    } else {
        let offset = endian.u32(value_field) as usize;
        let start = base.checked_add(offset)?;
        bytes.get(start..start.checked_add(len)?)?
    };
    let text = slice
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .map(char::from)
        .collect::<String>();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

// ── Capture settings, for sorting ────────────────────────────────────────────────────────

const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_GPS_IFD: u16 = 0x8825;
const TAG_EXPOSURE_TIME: u16 = 0x829A;
const TAG_F_NUMBER: u16 = 0x829D;
const TAG_ISO: u16 = 0x8827;
const TAG_DATE_TIME_ORIGINAL: u16 = 0x9003;
const TAG_OFFSET_TIME_ORIGINAL: u16 = 0x9011;
const TAG_SUBSEC_TIME_ORIGINAL: u16 = 0x9291;
const TAG_EXPOSURE_BIAS: u16 = 0x9204;
const TAG_BODY_SERIAL: u16 = 0xA431;
const TAG_GPS_LATITUDE_REF: u16 = 0x0001;
const TAG_GPS_LATITUDE: u16 = 0x0002;
const TAG_GPS_LONGITUDE_REF: u16 = 0x0003;
const TAG_GPS_LONGITUDE: u16 = 0x0004;
const TAG_GPS_ALTITUDE_REF: u16 = 0x0005;
const TAG_GPS_ALTITUDE: u16 = 0x0006;

/// How much of a file is read up front when looking for capture settings. Measured on the
/// four cameras of the first trip: the Exif IFD sat within 13 KB of the start in every
/// file (Nikon 12.9 KB, Sony 4.6 KB, DJI about 1 KB). Anything further is fetched with one
/// extra read at the offset it lives at, rather than reading more of every file.
pub const SHOT_HEAD_BYTES: usize = 32 * 1024;

/// Size of the follow-up read when a directory lies beyond the head. An IFD's entry table
/// and the short values it points at sit together, so one window almost always covers both.
const SHOT_WINDOW_BYTES: usize = 4096;

/// A hostile file could chain pointers so that every lookup lands somewhere new. Beyond a
/// handful of extra reads the metadata is not worth having.
const MAX_EXTRA_READS: usize = 8;

/// When, how and where a frame was taken — everything sorting groups and matches on.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Shot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// `YYYY:MM:DD HH:MM:SS`, the camera's own wall clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_time_original: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsec: Option<String>,
    /// `+02:00`, when the camera records its zone at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<String>,
    /// Seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_time: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f_number: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_bias: Option<f64>,
    /// Signed decimal degrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    /// Metres; negative below sea level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altitude: Option<f64>,
}

/// Capture settings from a buffer holding (at least the start of) a file.
#[cfg(test)]
pub fn parse_shot(bytes: &[u8]) -> Shot {
    let mut read_at = |offset: u64, len: usize| -> Option<Vec<u8>> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(len)?.min(bytes.len());
        (start < end).then(|| bytes[start..end].to_vec())
    };
    parse_shot_from(&mut read_at)
}

/// Capture settings from a file, reading [`SHOT_HEAD_BYTES`] and then only the few small
/// windows the directories point into.
pub fn read_shot(path: &std::path::Path) -> std::io::Result<Shot> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let mut read_at = |offset: u64, len: usize| -> Option<Vec<u8>> {
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut buffer = Vec::with_capacity(len);
        (&mut file).take(len as u64).read_to_end(&mut buffer).ok()?;
        (!buffer.is_empty()).then_some(buffer)
    };
    Ok(parse_shot_from(&mut read_at))
}

/// Reads byte ranges on demand, keeping what it has already fetched.
struct Source<'a> {
    windows: Vec<(u64, Vec<u8>)>,
    read_at: &'a mut dyn FnMut(u64, usize) -> Option<Vec<u8>>,
    extra_reads: usize,
}

impl Source<'_> {
    fn bytes(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        let end = offset.checked_add(len as u64)?;
        for (start, data) in &self.windows {
            let data_end = start + data.len() as u64;
            if offset >= *start && end <= data_end {
                let from = (offset - start) as usize;
                return Some(data[from..from + len].to_vec());
            }
        }
        if self.extra_reads >= MAX_EXTRA_READS {
            return None;
        }
        self.extra_reads += 1;
        let data = (self.read_at)(offset, len.max(SHOT_WINDOW_BYTES))?;
        if data.len() < len {
            return None;
        }
        let slice = data[..len].to_vec();
        self.windows.push((offset, data));
        Some(slice)
    }
}

/// One IFD entry, as found.
struct RawEntry {
    tag: u16,
    kind: u16,
    count: u32,
    /// Absolute position of the 4-byte value field.
    field_at: u64,
    field: [u8; 4],
}

fn parse_shot_from(read_at: &mut dyn FnMut(u64, usize) -> Option<Vec<u8>>) -> Shot {
    let Some(head) = read_at(0, SHOT_HEAD_BYTES) else {
        return Shot::default();
    };
    // A bare TIFF, or JPEG's APP1 Exif segment with its own offset origin.
    let base = if head.starts_with(b"II") || head.starts_with(b"MM") {
        0
    } else {
        match jpeg_exif_offset(&head) {
            Some(offset) => offset as u64,
            None => return Shot::default(),
        }
    };
    let mut source = Source {
        windows: vec![(0, head)],
        read_at,
        extra_reads: 0,
    };
    shot_from_tiff(&mut source, base).unwrap_or_default()
}

fn shot_from_tiff(source: &mut Source, base: u64) -> Option<Shot> {
    let header = source.bytes(base, 8)?;
    let endian = match &header[..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => return None,
    };
    if endian.u16([header[2], header[3]]) != 42 {
        return None;
    }
    let ifd0 = endian.u32([header[4], header[5], header[6], header[7]]) as u64;

    let mut shot = Shot::default();
    let mut exif_ifd = None;
    let mut gps_ifd = None;
    for entry in read_entries(source, base, ifd0, endian) {
        match entry.tag {
            TAG_MAKE => shot.make = read_ascii(source, base, endian, &entry),
            TAG_MODEL => shot.model = read_ascii(source, base, endian, &entry),
            TAG_EXIF_IFD => exif_ifd = Some(endian.u32(entry.field) as u64),
            TAG_GPS_IFD => gps_ifd = Some(endian.u32(entry.field) as u64),
            _ => {}
        }
    }
    if let Some(offset) = exif_ifd.filter(|offset| *offset != ifd0) {
        for entry in read_entries(source, base, offset, endian) {
            match entry.tag {
                TAG_EXPOSURE_TIME => shot.exposure_time = read_rational(source, base, endian, &entry, 0),
                TAG_F_NUMBER => shot.f_number = read_rational(source, base, endian, &entry, 0),
                TAG_EXPOSURE_BIAS => shot.exposure_bias = read_rational(source, base, endian, &entry, 0),
                TAG_ISO => shot.iso = read_short_or_long(endian, &entry),
                TAG_DATE_TIME_ORIGINAL => shot.date_time_original = read_ascii(source, base, endian, &entry),
                TAG_OFFSET_TIME_ORIGINAL => shot.offset = read_ascii(source, base, endian, &entry),
                TAG_SUBSEC_TIME_ORIGINAL => shot.subsec = read_ascii(source, base, endian, &entry),
                TAG_BODY_SERIAL => shot.serial = read_ascii(source, base, endian, &entry),
                _ => {}
            }
        }
    }
    if let Some(offset) = gps_ifd.filter(|offset| *offset != ifd0) {
        let (mut lat_ref, mut lon_ref, mut alt_below) = (None, None, false);
        let (mut lat, mut lon, mut alt) = (None, None, None);
        for entry in read_entries(source, base, offset, endian) {
            match entry.tag {
                TAG_GPS_LATITUDE_REF => lat_ref = read_ascii(source, base, endian, &entry),
                TAG_GPS_LONGITUDE_REF => lon_ref = read_ascii(source, base, endian, &entry),
                TAG_GPS_LATITUDE => lat = read_degrees(source, base, endian, &entry),
                TAG_GPS_LONGITUDE => lon = read_degrees(source, base, endian, &entry),
                TAG_GPS_ALTITUDE => alt = read_rational(source, base, endian, &entry, 0),
                // BYTE, inline: 1 means below sea level.
                TAG_GPS_ALTITUDE_REF => alt_below = entry.field[0] == 1,
                _ => {}
            }
        }
        let signed = |value: Option<f64>, reference: Option<String>, negative: &str| {
            value.map(|v| if reference.as_deref() == Some(negative) { -v } else { v })
        };
        let lat = signed(lat, lat_ref, "S");
        let lon = signed(lon, lon_ref, "W");
        // A receiver with no fix writes zeros, which is a real place in the Gulf of Guinea
        // and nowhere anyone shot this.
        if let (Some(lat), Some(lon)) = (lat, lon) {
            let plausible = lat.abs() <= 90.0 && lon.abs() <= 180.0 && (lat.abs() > 1e-6 || lon.abs() > 1e-6);
            if plausible {
                shot.latitude = Some(lat);
                shot.longitude = Some(lon);
                shot.altitude = alt.map(|a| if alt_below { -a } else { a });
            }
        }
    }
    Some(shot)
}

fn read_entries(source: &mut Source, base: u64, offset: u64, endian: Endian) -> Vec<RawEntry> {
    let Some(start) = base.checked_add(offset) else {
        return Vec::new();
    };
    let Some(count_bytes) = source.bytes(start, 2) else {
        return Vec::new();
    };
    let entries = endian.u16([count_bytes[0], count_bytes[1]]);
    if entries == 0 || entries > MAX_ENTRIES {
        return Vec::new();
    }
    let Some(table) = source.bytes(start + 2, 12 * entries as usize) else {
        return Vec::new();
    };
    table
        .chunks_exact(12)
        .enumerate()
        .map(|(index, entry)| RawEntry {
            tag: endian.u16([entry[0], entry[1]]),
            kind: endian.u16([entry[2], entry[3]]),
            count: endian.u32([entry[4], entry[5], entry[6], entry[7]]),
            field_at: start + 2 + 12 * index as u64 + 8,
            field: [entry[8], entry[9], entry[10], entry[11]],
        })
        .collect()
}

/// Size in bytes of one value of a TIFF field type we read.
fn type_size(kind: u16) -> Option<u64> {
    match kind {
        1 | 2 | 7 => Some(1),
        3 => Some(2),
        4 | 9 | 13 => Some(4),
        5 | 10 => Some(8),
        _ => None,
    }
}

/// The bytes of an entry's value, inline or at its offset.
fn value_bytes(source: &mut Source, base: u64, endian: Endian, entry: &RawEntry) -> Option<Vec<u8>> {
    let len = type_size(entry.kind)?.checked_mul(entry.count as u64)?;
    if len == 0 || len > MAX_STRING_BYTES.max(64) {
        return None;
    }
    if len <= 4 {
        return source.bytes(entry.field_at, len as usize);
    }
    let offset = base.checked_add(endian.u32(entry.field) as u64)?;
    source.bytes(offset, len as usize)
}

fn read_ascii(source: &mut Source, base: u64, endian: Endian, entry: &RawEntry) -> Option<String> {
    if entry.kind != 2 || entry.count as u64 > MAX_STRING_BYTES {
        return None;
    }
    let bytes = value_bytes(source, base, endian, entry)?;
    let text: String = bytes
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .filter(|byte| byte.is_ascii())
        .map(char::from)
        .collect();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The `index`th RATIONAL/SRATIONAL of an entry, as a float.
fn read_rational(source: &mut Source, base: u64, endian: Endian, entry: &RawEntry, index: usize) -> Option<f64> {
    if !matches!(entry.kind, 5 | 10) || (entry.count as usize) <= index {
        return None;
    }
    let bytes = value_bytes(source, base, endian, entry)?;
    let at = index * 8;
    let pair = bytes.get(at..at + 8)?;
    let (num, den) = if entry.kind == 5 {
        (
            endian.u32([pair[0], pair[1], pair[2], pair[3]]) as f64,
            endian.u32([pair[4], pair[5], pair[6], pair[7]]) as f64,
        )
    } else {
        (
            endian.u32([pair[0], pair[1], pair[2], pair[3]]) as i32 as f64,
            endian.u32([pair[4], pair[5], pair[6], pair[7]]) as i32 as f64,
        )
    };
    (den != 0.0).then(|| num / den).filter(|value| value.is_finite())
}

/// Degrees, minutes and seconds (three RATIONALs) as decimal degrees.
fn read_degrees(source: &mut Source, base: u64, endian: Endian, entry: &RawEntry) -> Option<f64> {
    if entry.count < 3 {
        return None;
    }
    let degrees = read_rational(source, base, endian, entry, 0)?;
    let minutes = read_rational(source, base, endian, entry, 1).unwrap_or(0.0);
    let seconds = read_rational(source, base, endian, entry, 2).unwrap_or(0.0);
    Some(degrees + minutes / 60.0 + seconds / 3600.0)
}

fn read_short_or_long(endian: Endian, entry: &RawEntry) -> Option<u32> {
    match entry.kind {
        3 => Some(endian.u16([entry.field[0], entry.field[1]]) as u32),
        4 => Some(endian.u32(entry.field)),
        _ => None,
    }
    .filter(|value| *value > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal little-endian TIFF with the given IFD0 entries.
    fn tiff(entries: &[(u16, u16, u32, [u8; 4])], trailing: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(value);
        }
        out.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        out.extend_from_slice(trailing);
        out
    }

    #[test]
    fn reads_make_model_and_orientation() {
        // "NIKON Z 7" is 10 bytes with its NUL, so it lives at an offset; orientation is
        // inline.
        let value_offset = (8 + 2 + 3 * 12 + 4) as u32;
        let bytes = tiff(
            &[
                (TAG_MAKE, 2, 6, value_offset.to_le_bytes()),
                (TAG_MODEL, 2, 10, (value_offset + 6).to_le_bytes()),
                (TAG_ORIENTATION, 3, 1, [6, 0, 0, 0]),
            ],
            b"NIKON\0NIKON Z 7\0",
        );
        let header = parse(&bytes);
        assert_eq!(header.make.as_deref(), Some("NIKON"));
        assert_eq!(header.model.as_deref(), Some("NIKON Z 7"));
        assert_eq!(header.orientation, Some(6));
        assert_eq!(header.camera().as_deref(), Some("Nikon Z 7"));
    }

    #[test]
    fn reads_short_strings_stored_inline() {
        // "ILC" + NUL is 4 bytes, so it sits in the value field rather than at an offset.
        let bytes = tiff(&[(TAG_MODEL, 2, 4, *b"ILC\0")], b"");
        assert_eq!(parse(&bytes).model.as_deref(), Some("ILC"));
    }

    #[test]
    fn big_endian_files_parse_too() {
        let mut out = Vec::new();
        out.extend_from_slice(b"MM");
        out.extend_from_slice(&42u16.to_be_bytes());
        out.extend_from_slice(&8u32.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&TAG_ORIENTATION.to_be_bytes());
        out.extend_from_slice(&3u16.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&[0, 8, 0, 0]);
        out.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(parse(&out).orientation, Some(8));
    }

    #[test]
    fn malformed_input_yields_nothing_rather_than_panicking() {
        // Truncated at every length, including mid-header and mid-entry.
        let full = tiff(
            &[(TAG_MODEL, 2, 10, 46u32.to_le_bytes())],
            b"NIKON Z 7\0",
        );
        for len in 0..full.len() {
            let _ = parse(&full[..len]);
        }

        // Absurd counts must not allocate or index out of bounds.
        assert!(parse(&tiff(&[(TAG_MODEL, 2, u32::MAX, [0; 4])], b"")).is_empty());
        assert!(parse(&tiff(&[(TAG_MAKE, 2, 999_999, [8, 0, 0, 0])], b"")).is_empty());

        // An offset pointing past the end of what we read is normal, not fatal.
        assert!(parse(&tiff(&[(TAG_MODEL, 2, 10, u32::MAX.to_le_bytes())], b"")).is_empty());

        // Entry count larger than the file can hold.
        let mut bogus = Vec::new();
        bogus.extend_from_slice(b"II");
        bogus.extend_from_slice(&42u16.to_le_bytes());
        bogus.extend_from_slice(&8u32.to_le_bytes());
        bogus.extend_from_slice(&u16::MAX.to_le_bytes());
        assert!(parse(&bogus).is_empty());

        // Not a TIFF or a JPEG at all.
        assert!(parse(&[0u8; 1024]).is_empty());
        assert!(parse(&[0xFFu8; 1024]).is_empty());
        assert!(parse(b"").is_empty());
    }

    #[test]
    fn a_self_referential_ifd_chain_terminates() {
        // next-IFD points back at IFD0; the visited set must stop the walk.
        let mut bytes = tiff(&[(TAG_ORIENTATION, 3, 1, [1, 0, 0, 0])], b"");
        let next_at = bytes.len() - 4;
        bytes[next_at..next_at + 4].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(parse(&bytes).orientation, Some(1));
    }

    #[test]
    fn out_of_range_orientation_is_ignored() {
        assert_eq!(parse(&tiff(&[(TAG_ORIENTATION, 3, 1, [0, 0, 0, 0])], b"")).orientation, None);
        assert_eq!(parse(&tiff(&[(TAG_ORIENTATION, 3, 1, [9, 0, 0, 0])], b"")).orientation, None);
    }

    #[test]
    fn finds_exif_inside_a_jpeg_app1_segment() {
        let inner = tiff(&[(TAG_MODEL, 2, 4, *b"X-T\0")], b"");
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&((inner.len() + 8) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&inner);
        jpeg.extend_from_slice(&[0xFF, 0xDA]);
        assert_eq!(parse(&jpeg).model.as_deref(), Some("X-T"));
    }

    #[test]
    fn a_jpeg_without_exif_is_simply_empty() {
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02];
        assert!(parse(&jpeg).is_empty());
        // A JPEG whose segment length runs off the end must not loop forever.
        let truncated = vec![0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xFF];
        assert!(parse(&truncated).is_empty());
    }

    /// A little-endian TIFF laid out the way cameras write one: IFD0 pointing at an Exif
    /// IFD and a GPS IFD, each followed by the values that do not fit inline.
    struct TiffBuilder {
        big_endian: bool,
        exif_at: u32,
    }

    impl TiffBuilder {
        fn build(&self) -> Vec<u8> {
            let w16 = |v: u16| if self.big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
            let w32 = |v: u32| if self.big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
            let entry = |out: &mut Vec<u8>, tag: u16, kind: u16, count: u32, field: [u8; 4]| {
                out.extend_from_slice(&w16(tag));
                out.extend_from_slice(&w16(kind));
                out.extend_from_slice(&w32(count));
                out.extend_from_slice(&field);
            };
            let rational = |out: &mut Vec<u8>, num: u32, den: u32| {
                out.extend_from_slice(&w32(num));
                out.extend_from_slice(&w32(den));
            };
            let gps_at: u32 = 200;
            let mut out = Vec::new();
            out.extend_from_slice(if self.big_endian { b"MM" } else { b"II" });
            out.extend_from_slice(&w16(42));
            out.extend_from_slice(&w32(8));
            // IFD0: Model, ExifIFD, GPS.
            out.extend_from_slice(&w16(3));
            entry(&mut out, TAG_MODEL, 2, 4, *b"Z 7\0");
            entry(&mut out, TAG_EXIF_IFD, 4, 1, w32(self.exif_at));
            entry(&mut out, TAG_GPS_IFD, 4, 1, w32(gps_at));
            out.extend_from_slice(&w32(0));

            // GPS IFD at 200: lat/lon refs inline, degrees at 300.
            out.resize(gps_at as usize, 0);
            out.extend_from_slice(&w16(4));
            entry(&mut out, TAG_GPS_LATITUDE_REF, 2, 2, *b"S\0\0\0");
            entry(&mut out, TAG_GPS_LATITUDE, 5, 3, w32(300));
            entry(&mut out, TAG_GPS_LONGITUDE_REF, 2, 2, *b"E\0\0\0");
            entry(&mut out, TAG_GPS_LONGITUDE, 5, 3, w32(324));
            out.extend_from_slice(&w32(0));
            out.resize(300, 0);
            // 32° 21' 5.62" S, 18° 59' 18.47" E
            rational(&mut out, 32, 1);
            rational(&mut out, 21, 1);
            rational(&mut out, 562, 100);
            rational(&mut out, 18, 1);
            rational(&mut out, 59, 1);
            rational(&mut out, 1847, 100);

            // Exif IFD, wherever the test put it.
            out.resize(self.exif_at as usize, 0);
            let values_at = self.exif_at + 2 + 12 * 6 + 4;
            out.extend_from_slice(&w16(6));
            entry(&mut out, TAG_EXPOSURE_TIME, 5, 1, w32(values_at));
            entry(&mut out, TAG_F_NUMBER, 5, 1, w32(values_at + 8));
            entry(&mut out, TAG_EXPOSURE_BIAS, 10, 1, w32(values_at + 16));
            let mut iso = [0u8; 4];
            iso[..2].copy_from_slice(&w16(64));
            entry(&mut out, TAG_ISO, 3, 1, iso);
            entry(&mut out, TAG_DATE_TIME_ORIGINAL, 2, 20, w32(values_at + 24));
            entry(&mut out, TAG_SUBSEC_TIME_ORIGINAL, 2, 3, *b"85\0\0");
            out.extend_from_slice(&w32(0));
            rational(&mut out, 1, 8000);
            rational(&mut out, 28, 10);
            // -2/3 EV as an SRATIONAL.
            out.extend_from_slice(&w32((-2i32) as u32));
            out.extend_from_slice(&w32(3));
            out.extend_from_slice(b"2026:09:09 06:37:10\0");
            out
        }
    }

    fn assert_nikon_like(shot: &Shot) {
        assert_eq!(shot.model.as_deref(), Some("Z 7"));
        assert_eq!(shot.exposure_time, Some(1.0 / 8000.0));
        assert_eq!(shot.f_number, Some(2.8));
        assert!((shot.exposure_bias.unwrap() + 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(shot.iso, Some(64));
        assert_eq!(shot.date_time_original.as_deref(), Some("2026:09:09 06:37:10"));
        assert_eq!(shot.subsec.as_deref(), Some("85"));
        assert!((shot.latitude.unwrap() + (32.0 + 21.0 / 60.0 + 5.62 / 3600.0)).abs() < 1e-9);
        assert!((shot.longitude.unwrap() - (18.0 + 59.0 / 60.0 + 18.47 / 3600.0)).abs() < 1e-9);
    }

    #[test]
    fn reads_capture_settings_from_the_exif_and_gps_directories() {
        let little = TiffBuilder { big_endian: false, exif_at: 600 }.build();
        assert_nikon_like(&parse_shot(&little));
        let big = TiffBuilder { big_endian: true, exif_at: 600 }.build();
        assert_nikon_like(&parse_shot(&big));
    }

    #[test]
    fn an_exif_directory_past_the_head_is_fetched_rather_than_missed() {
        // Written 100 KB in, the way a Nikon puts its GPS directory: beyond the head read,
        // so it takes a second, targeted read.
        let bytes = TiffBuilder { big_endian: false, exif_at: 100 * 1024 }.build();
        let reads = std::cell::Cell::new(0);
        let mut read_at = |offset: u64, len: usize| -> Option<Vec<u8>> {
            reads.set(reads.get() + 1);
            let start = offset as usize;
            let end = (start + len).min(bytes.len());
            (start < end).then(|| bytes[start..end].to_vec())
        };
        let shot = parse_shot_from(&mut read_at);
        assert_nikon_like(&shot);
        assert_eq!(reads.get(), 2, "one head read plus one window");
    }

    #[test]
    fn a_receiver_without_a_fix_is_no_position_at_all() {
        let mut bytes = TiffBuilder { big_endian: false, exif_at: 600 }.build();
        // Zero both coordinates' degree numerators and their minutes and seconds.
        for byte in &mut bytes[300..348] {
            *byte = 0;
        }
        // Denominators of zero would be skipped too; give them 1 so only the zero fix is
        // being tested.
        for pair in 0..6 {
            bytes[300 + pair * 8 + 4] = 1;
        }
        let shot = parse_shot(&bytes);
        assert_eq!(shot.latitude, None);
        assert_eq!(shot.longitude, None);
        assert_eq!(shot.iso, Some(64), "the rest of the shot is still read");
    }

    #[test]
    fn capture_settings_are_found_inside_a_jpeg() {
        let inner = TiffBuilder { big_endian: false, exif_at: 600 }.build();
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&((inner.len() + 8) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&inner);
        assert_nikon_like(&parse_shot(&jpeg));
    }

    #[test]
    fn malformed_capture_settings_never_panic() {
        let full = TiffBuilder { big_endian: false, exif_at: 600 }.build();
        for len in 0..full.len() {
            let _ = parse_shot(&full[..len]);
        }
        // Every byte flipped in turn: pointers into nowhere, absurd counts, bad types.
        for index in 0..full.len() {
            let mut damaged = full.clone();
            damaged[index] ^= 0xFF;
            let _ = parse_shot(&damaged);
        }
        assert_eq!(parse_shot(b""), Shot::default());
        assert_eq!(parse_shot(&[0u8; 64]), Shot::default());
    }

    #[test]
    fn an_exif_pointer_back_at_ifd0_is_not_followed() {
        let mut bytes = TiffBuilder { big_endian: false, exif_at: 600 }.build();
        // IFD0's second entry is the Exif pointer; aim it at IFD0 itself.
        let field = 8 + 2 + 12 + 8;
        bytes[field..field + 4].copy_from_slice(&8u32.to_le_bytes());
        let shot = parse_shot(&bytes);
        assert_eq!(shot.model.as_deref(), Some("Z 7"));
        assert_eq!(shot.exposure_time, None);
    }
}
