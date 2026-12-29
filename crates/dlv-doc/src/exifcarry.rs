//! The EXIF a saved JPEG carries over from its source: what took the picture,
//! when, where and how — **written fresh**, never copied.
//!
//! The source's own block cannot be copied. A camera JPEG's APP1 is close,
//! but it holds the camera's thumbnail, its maker note, and an orientation the
//! bake has already turned into the pixels. A CR2's EXIF *is* the file's
//! IFD0, whose offsets point at megabytes of sensor data and a maker note the
//! new file does not have. So the source is read with `kamadak-exif` — the
//! reader the orientation and the `i` panel already use — and a short list of
//! fields is written out again as a new little-endian TIFF block: IFD0, the
//! Exif IFD and the GPS IFD, sorted, word-aligned, and nothing else.
//!
//! What never comes across is anything that points at bytes the new file does
//! not have, or that describes the old file rather than the picture: the maker
//! note, the thumbnail IFD, PrintIM, the interop IFD, the XMP and IPTC
//! pointers, serial numbers and the user comment. Four fields are *written*
//! rather than carried, because the old values would now be wrong:
//! Orientation is 1 (the bake turned the pixels), `Software` is the viewer,
//! the pixel dimensions are the saved size, and the color space is sRGB,
//! because sRGB is what the encoder was handed.
//!
//! A source that cannot be read, or has nothing worth carrying, carries
//! nothing — [`carry`] says `None` and the save goes ahead without it, byte
//! for byte the file it would have written anyway.

use std::io::{BufRead, Seek};
use std::path::Path;

use exif::{Context, Exif, In, Tag, Value};

/// The most TIFF one APP1 segment holds: its 16-bit length counts itself (2),
/// and `Exif\0\0` (6) comes before the TIFF header.
pub const MAX_TIFF: usize = 0xFFFF - 2 - 6;

/// What `Software` says in every file the viewer writes.
pub const SOFTWARE: &str = "delightviewer";

/// When the source names no Exif version of its own. 2.3 is the version that
/// has every field [`EXIF_IFD`] carries except the time offsets, and a source
/// with those has a version of its own to carry.
const DEFAULT_EXIF_VERSION: &[u8; 4] = b"0230";

// TIFF 6.0 field types.
const BYTE: u16 = 1;
const ASCII: u16 = 2;
const SHORT: u16 = 3;
const LONG: u16 = 4;
const RATIONAL: u16 = 5;
const SBYTE: u16 = 6;
const UNDEFINED: u16 = 7;
const SSHORT: u16 = 8;
const SLONG: u16 = 9;
const SRATIONAL: u16 = 10;
const FLOAT: u16 = 11;
const DOUBLE: u16 = 12;

/// What a carried field's value must be to be carried at all. A malformed
/// file's `Make` stored as a rational is dropped, not copied into a file that
/// would then be malformed in the same way.
#[derive(Clone, Copy)]
enum Kind {
    Ascii,
    /// SHORT or LONG, whichever the source used.
    Uint,
    Rational,
    SRational,
}

/// IFD0, beyond the fields written rather than carried (Orientation,
/// `Software`, the resolution — see [`block`]).
const IFD0: &[(Tag, Kind)] = &[
    (Tag::Make, Kind::Ascii),
    (Tag::Model, Kind::Ascii),
    (Tag::DateTime, Kind::Ascii),
    (Tag::Artist, Kind::Ascii),
    (Tag::Copyright, Kind::Ascii),
];

/// The Exif IFD, beyond its version, the color space and the pixel size.
/// `BodySerialNumber` and `LensSerialNumber` are deliberately absent: a
/// picture posted somewhere should not say which camera it came out of.
const EXIF_IFD: &[(Tag, Kind)] = &[
    (Tag::ExposureTime, Kind::Rational),
    (Tag::FNumber, Kind::Rational),
    (Tag::ExposureProgram, Kind::Uint),
    (Tag::PhotographicSensitivity, Kind::Uint),
    (Tag::DateTimeOriginal, Kind::Ascii),
    (Tag::DateTimeDigitized, Kind::Ascii),
    (Tag::OffsetTime, Kind::Ascii),
    (Tag::OffsetTimeOriginal, Kind::Ascii),
    (Tag::OffsetTimeDigitized, Kind::Ascii),
    (Tag::ShutterSpeedValue, Kind::SRational),
    (Tag::ApertureValue, Kind::Rational),
    (Tag::ExposureBiasValue, Kind::SRational),
    (Tag::MaxApertureValue, Kind::Rational),
    (Tag::MeteringMode, Kind::Uint),
    (Tag::Flash, Kind::Uint),
    (Tag::FocalLength, Kind::Rational),
    (Tag::SubSecTime, Kind::Ascii),
    (Tag::SubSecTimeOriginal, Kind::Ascii),
    (Tag::SubSecTimeDigitized, Kind::Ascii),
    (Tag::ExposureMode, Kind::Uint),
    (Tag::WhiteBalance, Kind::Uint),
    (Tag::FocalLengthIn35mmFilm, Kind::Uint),
    (Tag::SceneCaptureType, Kind::Uint),
    (Tag::CameraOwnerName, Kind::Ascii),
    (Tag::LensSpecification, Kind::Rational),
    (Tag::LensMake, Kind::Ascii),
    (Tag::LensModel, Kind::Ascii),
];

/// The GPS IFD is carried whole, and "whole" is the tags the Exif standard
/// defines for it, `GPSVersionID` (0) to `GPSHPositioningError` (0x1f). A
/// number past that is somebody's private field, and nothing says what it is.
const GPS_LAST: u16 = 0x1f;

/// The TIFF block to put in a JPEG saved from `source` at `width` × `height`
/// (the *saved* size, after the crop), or `None` when there is nothing to put
/// there: the file has no EXIF, the reader could not make sense of it, or what
/// it has is none of the fields this module carries.
///
/// Never fails the save and never panics — a file is only ever as well-formed
/// as whoever wrote it.
pub fn carry(source: &Path, width: u32, height: u32) -> Option<Vec<u8>> {
    let file = std::fs::File::open(source).ok()?;
    carry_from(&mut std::io::BufReader::new(file), width, height)
}

/// [`carry`], from anything `kamadak-exif` can read a container out of: a
/// JPEG, a TIFF or a TIFF-shaped RAW (CR2, DNG, NEF, ARW…), PNG's `eXIf`,
/// HEIF, WebP.
pub fn carry_from<R: BufRead + Seek>(reader: &mut R, width: u32, height: u32) -> Option<Vec<u8>> {
    // The reader is a parser of whatever is on disk. It has no business
    // panicking, but a save is not the place to find out that it can.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        carried(reader, width, height)
    }))
    .ok()
    .flatten()
}

/// [`carry_from`] without the net under it, so a test can see a panic.
pub(crate) fn carried<R: BufRead + Seek>(
    reader: &mut R,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    block(&read(reader)?, width, height)
}

/// Read leniently: a broken thumbnail IFD or a maker note pointing past the
/// end of the file costs those fields, not the camera's name and the
/// exposure.
fn read<R: BufRead + Seek>(reader: &mut R) -> Option<Exif> {
    match exif::Reader::new()
        .continue_on_error(true)
        .read_from_container(reader)
    {
        Ok(exif) => Some(exif),
        Err(e) => e.distill_partial_result(|_| {}).ok(),
    }
}

/// The block itself, from fields already read. `None` when `exif` has
/// nothing this module carries — a file whose only EXIF is an orientation
/// tag saves exactly as it did before EXIF was carried at all.
pub fn block(exif: &Exif, width: u32, height: u32) -> Option<Vec<u8>> {
    let primary = |tag: Tag| exif.get_field(tag, In::PRIMARY).map(|f| &f.value);
    let mut carried = 0usize;

    let mut ifd0 = vec![
        essential(Entry::short(Tag::Orientation, 1)),
        essential(Entry::ascii(Tag::Software, SOFTWARE.as_bytes())),
    ];
    ifd0.extend(resolution(
        primary(Tag::XResolution),
        primary(Tag::YResolution),
        primary(Tag::ResolutionUnit),
    ));
    for &(tag, kind) in IFD0 {
        if let Some(entry) = primary(tag).and_then(|v| carried_entry(tag, kind, v)) {
            ifd0.push(entry);
            carried += 1;
        }
    }

    let version = match primary(Tag::ExifVersion) {
        Some(Value::Undefined(v, _)) if v.len() == 4 && v.iter().all(u8::is_ascii_digit) => {
            v.as_slice()
        }
        _ => DEFAULT_EXIF_VERSION.as_slice(),
    };
    let mut exif_ifd = vec![
        essential(Entry::new(Tag::ExifVersion, UNDEFINED, 4, version.to_vec())),
        essential(Entry::short(Tag::ColorSpace, 1)),
        essential(Entry::long(Tag::PixelXDimension, width)),
        essential(Entry::long(Tag::PixelYDimension, height)),
    ];
    for &(tag, kind) in EXIF_IFD {
        if let Some(entry) = primary(tag).and_then(|v| carried_entry(tag, kind, v)) {
            exif_ifd.push(entry);
            carried += 1;
        }
    }

    let mut gps: Vec<Entry> = Vec::new();
    for field in exif.fields() {
        let tag = field.tag;
        if field.ifd_num != In::PRIMARY
            || tag.context() != Context::Gps
            || tag.number() > GPS_LAST
            || gps.iter().any(|e| e.tag == tag.number())
        {
            continue;
        }
        if let Some(entry) = Entry::of(tag, &field.value) {
            gps.push(entry);
        }
    }

    if carried == 0 && gps.is_empty() {
        return None;
    }
    fit(ifd0, exif_ifd, gps)
}

/// One field as it will be written: the tag number, the TIFF type, the
/// count, and the value already in little-endian bytes.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Entry {
    tag: u16,
    ty: u16,
    count: u32,
    data: Vec<u8>,
    /// Written whatever the size — the fields a block is not well-formed, or
    /// not truthful, without. Everything else may be dropped to fit.
    essential: bool,
}

fn essential(entry: Entry) -> Entry {
    Entry {
        essential: true,
        ..entry
    }
}

impl Entry {
    fn new(tag: Tag, ty: u16, count: u32, data: Vec<u8>) -> Entry {
        Entry {
            tag: tag.number(),
            ty,
            count,
            data,
            essential: false,
        }
    }

    fn short(tag: Tag, v: u16) -> Entry {
        Entry::new(tag, SHORT, 1, v.to_le_bytes().to_vec())
    }

    fn long(tag: Tag, v: u32) -> Entry {
        Entry::new(tag, LONG, 1, v.to_le_bytes().to_vec())
    }

    fn rational(tag: Tag, num: u32, denom: u32) -> Entry {
        let mut data = num.to_le_bytes().to_vec();
        data.extend_from_slice(&denom.to_le_bytes());
        Entry::new(tag, RATIONAL, 1, data)
    }

    fn ascii(tag: Tag, s: &[u8]) -> Entry {
        let mut data = s.to_vec();
        data.push(0);
        Entry::new(tag, ASCII, data.len() as u32, data)
    }

    /// Any value `kamadak-exif` read, in its own type, re-encoded
    /// little-endian. `None` for an empty one and for a type the reader did
    /// not recognize, which has no bytes it could hand back.
    fn of(tag: Tag, value: &Value) -> Option<Entry> {
        fn le<T: Copy, const N: usize>(v: &[T], f: fn(T) -> [u8; N]) -> Vec<u8> {
            v.iter().flat_map(|x| f(*x)).collect()
        }
        let (ty, count, data) = match value {
            Value::Byte(v) => (BYTE, v.len(), v.clone()),
            Value::Ascii(v) => {
                let text = ascii_text(v)?;
                return Some(Entry::ascii(tag, text));
            }
            Value::Short(v) => (SHORT, v.len(), le(v, u16::to_le_bytes)),
            Value::Long(v) => (LONG, v.len(), le(v, u32::to_le_bytes)),
            Value::Rational(v) => (
                RATIONAL,
                v.len(),
                v.iter()
                    .flat_map(|r| r.num.to_le_bytes().into_iter().chain(r.denom.to_le_bytes()))
                    .collect(),
            ),
            Value::SByte(v) => (SBYTE, v.len(), le(v, i8::to_le_bytes)),
            Value::Undefined(v, _) => (UNDEFINED, v.len(), v.clone()),
            Value::SShort(v) => (SSHORT, v.len(), le(v, i16::to_le_bytes)),
            Value::SLong(v) => (SLONG, v.len(), le(v, i32::to_le_bytes)),
            Value::SRational(v) => (
                SRATIONAL,
                v.len(),
                v.iter()
                    .flat_map(|r| r.num.to_le_bytes().into_iter().chain(r.denom.to_le_bytes()))
                    .collect(),
            ),
            Value::Float(v) => (FLOAT, v.len(), le(v, f32::to_le_bytes)),
            Value::Double(v) => (DOUBLE, v.len(), le(v, f64::to_le_bytes)),
            Value::Unknown(..) => return None,
        };
        if count == 0 {
            return None;
        }
        Some(Entry::new(tag, ty, u32::try_from(count).ok()?, data))
    }
}

/// The text of an ASCII field: the first string in it with anything to say,
/// trailing padding trimmed. A camera that leaves `Artist` blank writes it
/// anyway, as spaces or as nothing, and a blank field is not worth carrying.
fn ascii_text(strings: &[Vec<u8>]) -> Option<&[u8]> {
    strings.iter().find_map(|s| {
        let end = s.iter().rposition(|b| !matches!(b, b' ' | 0))?;
        Some(&s[..=end])
    })
}

/// A field from the carry lists, if the source's value is of the kind the
/// field is.
fn carried_entry(tag: Tag, kind: Kind, value: &Value) -> Option<Entry> {
    let fits = matches!(
        (kind, value),
        (Kind::Ascii, Value::Ascii(_))
            | (Kind::Uint, Value::Short(_) | Value::Long(_))
            | (Kind::Rational, Value::Rational(_))
            | (Kind::SRational, Value::SRational(_))
    );
    if fits {
        Entry::of(tag, value)
    } else {
        None
    }
}

/// X and Y resolution with their unit: the source's when both resolutions
/// are there and sane, else 72 dpi, which is what every reader assumes of a
/// file that does not say. Carried or not, the three go together — a 300
/// from the file over a unit made up here would be a number nobody wrote.
fn resolution(x: Option<&Value>, y: Option<&Value>, unit: Option<&Value>) -> [Entry; 3] {
    let one = |v: Option<&Value>| match v {
        Some(Value::Rational(r)) if r.len() == 1 && r[0].num > 0 && r[0].denom > 0 => {
            Some((r[0].num, r[0].denom))
        }
        _ => None,
    };
    let ((xn, xd), (yn, yd), unit) = match (one(x), one(y)) {
        (Some(x), Some(y)) => {
            let unit = match unit {
                Some(Value::Short(u)) if matches!(u.first(), Some(1..=3)) => u[0],
                _ => 2,
            };
            (x, y, unit)
        }
        _ => ((72, 1), (72, 1), 2),
    };
    [
        essential(Entry::rational(Tag::XResolution, xn, xd)),
        essential(Entry::rational(Tag::YResolution, yn, yd)),
        essential(Entry::short(Tag::ResolutionUnit, unit)),
    ]
}

/// Assemble, and if the block will not fit in one APP1 segment, give up the
/// GPS IFD first and then the largest optional field at a time until it does.
/// Real files never get here — every field carried is a short — but a TIFF
/// can hold a megabyte of `Copyright`, and the JPEG cannot.
fn fit(mut ifd0: Vec<Entry>, mut exif_ifd: Vec<Entry>, mut gps: Vec<Entry>) -> Option<Vec<u8>> {
    loop {
        let tiff = assemble(&ifd0, &exif_ifd, &gps);
        if tiff.len() <= MAX_TIFF {
            return Some(tiff);
        }
        if !gps.is_empty() {
            gps.clear();
            continue;
        }
        let largest = |list: &[Entry]| {
            list.iter()
                .enumerate()
                .filter(|(_, e)| !e.essential)
                .max_by_key(|(_, e)| e.data.len())
                .map(|(i, e)| (i, e.data.len()))
        };
        match (largest(&ifd0), largest(&exif_ifd)) {
            (Some((i, a)), Some((_, b))) if a >= b => ifd0.remove(i),
            (_, Some((i, _))) => exif_ifd.remove(i),
            (Some((i, _)), None) => ifd0.remove(i),
            (None, None) => return None,
        };
    }
}

/// Bytes an IFD takes: the count, twelve per entry, the next-IFD offset, and
/// every value too big to sit in its entry, each padded to a word.
fn ifd_len(entries: &[Entry]) -> usize {
    2 + 12 * entries.len() + 4 + entries.iter().map(outside_len).sum::<usize>()
}

fn outside_len(entry: &Entry) -> usize {
    match entry.data.len() {
        0..=4 => 0,
        n => n + n % 2,
    }
}

/// The TIFF: header, IFD0, the Exif IFD, the GPS IFD when there is one, each
/// IFD followed by its own values, every offset counted from the header.
fn assemble(ifd0: &[Entry], exif_ifd: &[Entry], gps: &[Entry]) -> Vec<u8> {
    const HEADER: usize = 8;
    let pointers = 1 + usize::from(!gps.is_empty());
    let exif_at = HEADER + ifd_len(ifd0) + 12 * pointers;
    let gps_at = exif_at + ifd_len(exif_ifd);

    let mut ifd0 = ifd0.to_vec();
    ifd0.push(Entry::long(Tag::ExifIFDPointer, exif_at as u32));
    if !gps.is_empty() {
        ifd0.push(Entry::long(Tag::GPSInfoIFDPointer, gps_at as u32));
    }

    let mut out = Vec::with_capacity(gps_at + ifd_len(gps));
    out.extend_from_slice(b"II*\0");
    out.extend_from_slice(&(HEADER as u32).to_le_bytes());
    write_ifd(&mut out, ifd0);
    debug_assert_eq!(out.len(), exif_at);
    write_ifd(&mut out, exif_ifd.to_vec());
    if !gps.is_empty() {
        debug_assert_eq!(out.len(), gps_at);
        write_ifd(&mut out, gps.to_vec());
    }
    out
}

/// One IFD at the end of `out`, sorted by tag as TIFF requires, with no IFD
/// after it — which is what keeps a thumbnail IFD from ever being implied.
fn write_ifd(out: &mut Vec<u8>, mut entries: Vec<Entry>) {
    entries.sort_by_key(|e| e.tag);
    let start = out.len();
    let mut outside_at = start + 2 + 12 * entries.len() + 4;
    let mut outside = Vec::new();
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for e in &entries {
        out.extend_from_slice(&e.tag.to_le_bytes());
        out.extend_from_slice(&e.ty.to_le_bytes());
        out.extend_from_slice(&e.count.to_le_bytes());
        if e.data.len() <= 4 {
            out.extend_from_slice(&e.data);
            out.resize(out.len() + 4 - e.data.len(), 0);
        } else {
            out.extend_from_slice(&(outside_at as u32).to_le_bytes());
            outside.extend_from_slice(&e.data);
            if e.data.len() % 2 == 1 {
                outside.push(0);
            }
            outside_at += outside_len(e);
        }
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&outside);
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use exif::experimental::Writer;
    use exif::{Field, Rational, SRational};

    fn ascii(s: &str) -> Value {
        Value::Ascii(vec![s.as_bytes().to_vec()])
    }

    fn rational(num: u32, denom: u32) -> Value {
        Value::Rational(vec![Rational { num, denom }])
    }

    fn field(tag: Tag, value: Value) -> Field {
        Field {
            tag,
            ifd_num: In::PRIMARY,
            value,
        }
    }

    /// Everything a camera writes, and then some: every field this module
    /// carries, every one it must not (maker note, serials, user comment,
    /// PrintIM, XMP, interop, a thumbnail IFD), and the four it overwrites
    /// set to the wrong answer.
    pub(crate) fn camera_fields() -> Vec<Field> {
        vec![
            // IFD0.
            field(Tag::ImageDescription, ascii("not carried")),
            field(Tag::Make, ascii("Canon")),
            field(Tag::Model, ascii("Canon EOS 60D")),
            field(Tag::Orientation, Value::Short(vec![6])),
            field(Tag::XResolution, rational(300, 1)),
            field(Tag::YResolution, rational(300, 1)),
            field(Tag::ResolutionUnit, Value::Short(vec![2])),
            field(Tag::Software, ascii("Firmware 1.1.1")),
            field(Tag::DateTime, ascii("2026:11:15 17:51:42")),
            field(Tag::Artist, ascii("A. Photographer")),
            field(Tag::Copyright, ascii("(c) A. Photographer")),
            field(
                Tag(Context::Tiff, 0x02bc),
                Value::Byte(b"<x:xmpmeta/>".to_vec()),
            ),
            field(
                Tag(Context::Tiff, 0x83bb),
                Value::Undefined(vec![0x1c; 16], 0),
            ),
            field(
                Tag(Context::Tiff, 0xc4a5),
                Value::Undefined(b"PrintIM\x000300".to_vec(), 0),
            ),
            // Exif IFD.
            field(Tag::ExposureTime, rational(1, 500)),
            field(Tag::FNumber, rational(18, 10)),
            field(Tag::ExposureProgram, Value::Short(vec![3])),
            field(Tag::PhotographicSensitivity, Value::Short(vec![100])),
            field(Tag::ExifVersion, Value::Undefined(b"0231".to_vec(), 0)),
            field(Tag::DateTimeOriginal, ascii("2026:11:15 17:51:42")),
            field(Tag::DateTimeDigitized, ascii("2026:11:15 17:51:43")),
            field(Tag::OffsetTime, ascii("+01:00")),
            field(Tag::OffsetTimeOriginal, ascii("+01:00")),
            field(Tag::OffsetTimeDigitized, ascii("+01:00")),
            field(
                Tag::ShutterSpeedValue,
                Value::SRational(vec![SRational { num: 9, denom: 1 }]),
            ),
            field(Tag::ApertureValue, rational(17, 10)),
            field(
                Tag::ExposureBiasValue,
                Value::SRational(vec![SRational { num: -1, denom: 3 }]),
            ),
            field(Tag::MaxApertureValue, rational(17, 10)),
            field(Tag::MeteringMode, Value::Short(vec![5])),
            field(Tag::Flash, Value::Short(vec![16])),
            field(Tag::FocalLength, rational(50, 1)),
            field(Tag::MakerNote, Value::Undefined(vec![0xAB; 2048], 0)),
            field(
                Tag::UserComment,
                Value::Undefined(b"ASCII\0\0\0hello".to_vec(), 0),
            ),
            field(Tag::SubSecTime, ascii("81")),
            field(Tag::SubSecTimeOriginal, ascii("81")),
            field(Tag::SubSecTimeDigitized, ascii("82")),
            field(Tag::ColorSpace, Value::Short(vec![0xFFFF])),
            field(Tag::PixelXDimension, Value::Long(vec![5184])),
            field(Tag::PixelYDimension, Value::Long(vec![3456])),
            field(Tag::ExposureMode, Value::Short(vec![0])),
            field(Tag::WhiteBalance, Value::Short(vec![1])),
            field(Tag::FocalLengthIn35mmFilm, Value::Short(vec![80])),
            field(Tag::SceneCaptureType, Value::Short(vec![0])),
            field(Tag::CameraOwnerName, ascii("A. Photographer")),
            field(Tag::BodySerialNumber, ascii("0520303978")),
            field(
                Tag::LensSpecification,
                Value::Rational(vec![
                    Rational { num: 50, denom: 1 },
                    Rational { num: 50, denom: 1 },
                    Rational { num: 0, denom: 0 },
                    Rational { num: 0, denom: 0 },
                ]),
            ),
            field(Tag::LensMake, ascii("Canon")),
            field(Tag::LensModel, ascii("EF50mm f/1.8 II")),
            field(Tag::LensSerialNumber, ascii("0000000000")),
            // GPS IFD.
            field(Tag::GPSVersionID, Value::Byte(vec![2, 3, 0, 0])),
            field(Tag::GPSLatitudeRef, ascii("N")),
            field(
                Tag::GPSLatitude,
                Value::Rational(vec![
                    Rational { num: 47, denom: 1 },
                    Rational { num: 36, denom: 1 },
                    Rational {
                        num: 1234,
                        denom: 100,
                    },
                ]),
            ),
            field(Tag::GPSLongitudeRef, ascii("W")),
            field(
                Tag::GPSLongitude,
                Value::Rational(vec![
                    Rational { num: 122, denom: 1 },
                    Rational { num: 19, denom: 1 },
                    Rational { num: 5, denom: 1 },
                ]),
            ),
            field(Tag::GPSAltitudeRef, Value::Byte(vec![0])),
            field(Tag::GPSAltitude, rational(5600, 100)),
            field(
                Tag::GPSTimeStamp,
                Value::Rational(vec![
                    Rational { num: 1, denom: 1 },
                    Rational { num: 51, denom: 1 },
                    Rational { num: 42, denom: 1 },
                ]),
            ),
            field(
                Tag::GPSProcessingMethod,
                Value::Undefined(b"ASCII\0\0\0GPS".to_vec(), 0),
            ),
            field(Tag::GPSDateStamp, ascii("2026:11:15")),
            // Interop IFD.
            field(Tag::InteroperabilityIndex, ascii("R98")),
        ]
    }

    /// The carried tags, by IFD, for checking a block against its source.
    fn carried_tags() -> Vec<Tag> {
        IFD0.iter()
            .chain(EXIF_IFD)
            .map(|(t, _)| *t)
            .chain([
                Tag::XResolution,
                Tag::YResolution,
                Tag::ResolutionUnit,
                Tag::ExifVersion,
            ])
            .chain(
                camera_fields()
                    .iter()
                    .filter(|f| f.tag.context() == Context::Gps)
                    .map(|f| f.tag),
            )
            .collect()
    }

    /// `fields` as a TIFF, by `kamadak-exif`'s own writer — a second
    /// implementation, so the fixture does not share this module's mistakes.
    /// `strips` stands in for a RAW's sensor data, and `thumbnail` for the
    /// camera's IFD1.
    pub(crate) fn tiff_of(fields: &[Field], big_endian: bool, strips: Option<&[u8]>) -> Vec<u8> {
        let strip_list: Vec<&[u8]> = strips.into_iter().collect();
        let mut writer = Writer::new();
        for f in fields {
            writer.push_field(f);
        }
        if strips.is_some() {
            writer.set_strips(&strip_list, In::PRIMARY);
        }
        writer.set_jpeg(b"\xFF\xD8thumbnail\xFF\xD9", In::THUMBNAIL);
        let mut out = std::io::Cursor::new(Vec::new());
        writer.write(&mut out, !big_endian).unwrap();
        out.into_inner()
    }

    /// A RAW-shaped file: big-endian, as a NEF or a PEF is, with sensor data
    /// IFD0 points at — more than an APP1 could ever hold.
    pub(crate) fn camera_tiff() -> Vec<u8> {
        let sensor = vec![0x5A; 100_000];
        tiff_of(&camera_fields(), true, Some(&sensor))
    }

    /// A camera JPEG: SOI, its APP1, then a picture.
    pub(crate) fn camera_jpeg(width: u32, height: u32) -> Vec<u8> {
        use image::ImageEncoder;
        let tiff = tiff_of(&camera_fields(), false, None);
        let rgb = vec![128u8; width as usize * height as usize * 3];
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
        enc.set_exif_metadata(tiff).unwrap();
        enc.write_image(&rgb, width, height, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    fn parse(tiff: &[u8]) -> Exif {
        // Strictly: a block this module wrote must not need forgiving.
        exif::Reader::new().read_raw(tiff.to_vec()).unwrap()
    }

    fn get(exif: &Exif, tag: Tag) -> Option<Entry> {
        exif.get_field(tag, In::PRIMARY)
            .and_then(|f| Entry::of(tag, &f.value))
    }

    /// Walk an IFD by hand: its tags in order, and every offset it holds.
    fn walk(tiff: &[u8], at: usize) -> (Vec<u16>, Vec<usize>, u32) {
        let u16_at = |i: usize| u16::from_le_bytes([tiff[i], tiff[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes(tiff[i..i + 4].try_into().unwrap());
        let n = u16_at(at) as usize;
        let mut tags = Vec::new();
        let mut offsets = vec![at];
        for k in 0..n {
            let e = at + 2 + 12 * k;
            tags.push(u16_at(e));
            let size = match u16_at(e + 2) {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                _ => 8,
            } * u32_at(e + 4) as usize;
            if size > 4 {
                offsets.push(u32_at(e + 8) as usize);
                assert!(
                    u32_at(e + 8) as usize + size <= tiff.len(),
                    "value past the end"
                );
            }
        }
        (tags, offsets, u32_at(at + 2 + 12 * n))
    }

    /// The round trip: build a block from a camera's EXIF, read it back, and
    /// find every carried field as it was, every written one as it should be,
    /// and nothing else.
    #[test]
    fn a_block_reads_back_as_the_fields_it_carries() {
        let source = parse_lenient(&tiff_of(&camera_fields(), true, None));
        let tiff = block(&source, 1200, 800).unwrap();
        assert!(tiff.len() <= MAX_TIFF);
        assert_eq!(&tiff[..8], b"II*\0\x08\0\0\0");
        let back = parse(&tiff);

        for tag in carried_tags() {
            let want = get(&source, tag).unwrap_or_else(|| panic!("{tag} not in fixture"));
            assert_eq!(get(&back, tag), Some(want), "{tag}");
        }
        assert_eq!(
            get(&back, Tag::Orientation),
            Some(Entry::short(Tag::Orientation, 1))
        );
        assert_eq!(
            get(&back, Tag::Software),
            Some(Entry::ascii(Tag::Software, b"delightviewer"))
        );
        assert_eq!(
            get(&back, Tag::ColorSpace),
            Some(Entry::short(Tag::ColorSpace, 1))
        );
        assert_eq!(
            get(&back, Tag::PixelXDimension),
            Some(Entry::long(Tag::PixelXDimension, 1200))
        );
        assert_eq!(
            get(&back, Tag::PixelYDimension),
            Some(Entry::long(Tag::PixelYDimension, 800))
        );
        for tag in [
            Tag::MakerNote,
            Tag::UserComment,
            Tag::BodySerialNumber,
            Tag::LensSerialNumber,
            Tag::ImageDescription,
            Tag::InteropIFDPointer,
            Tag::InteroperabilityIndex,
            Tag(Context::Tiff, 0x02bc),
            Tag(Context::Tiff, 0x83bb),
            Tag(Context::Tiff, 0xc4a5),
        ] {
            assert!(get(&back, tag).is_none(), "{tag} was carried");
        }
        assert!(
            back.fields().all(|f| f.ifd_num == In::PRIMARY),
            "an IFD1 came across"
        );
        assert!(back.fields().all(|f| f.tag.context() != Context::Interop));

        // Structure, by hand: sorted, word-aligned, no IFD after IFD0.
        let (tags0, offs0, next) = walk(&tiff, 8);
        assert_eq!(next, 0, "IFD0 links to an IFD1");
        // The reader follows the two pointers without reporting them.
        let pointer = |tag: Tag| {
            let k = tags0.iter().position(|t| *t == tag.number()).unwrap();
            let e = 8 + 2 + 12 * k + 8;
            u32::from_le_bytes(tiff[e..e + 4].try_into().unwrap()) as usize
        };
        let (tags1, offs1, _) = walk(&tiff, pointer(Tag::ExifIFDPointer));
        let (tags2, offs2, _) = walk(&tiff, pointer(Tag::GPSInfoIFDPointer));
        assert!(tags1.contains(&Tag::ExposureTime.number()));
        assert!(tags2.contains(&Tag::GPSLatitude.number()));
        for tags in [&tags0, &tags1, &tags2] {
            assert!(tags.windows(2).all(|w| w[0] < w[1]), "{tags:x?}");
        }
        for off in offs0.iter().chain(&offs1).chain(&offs2) {
            assert_eq!(off % 2, 0, "odd offset {off}");
        }
    }

    fn parse_lenient(tiff: &[u8]) -> Exif {
        read(&mut std::io::Cursor::new(tiff)).unwrap()
    }

    /// Nothing worth carrying is no block at all — which is what keeps a
    /// file whose EXIF only ever said "turn me" saving as it did before.
    #[test]
    fn a_source_with_nothing_to_carry_carries_nothing() {
        let only_turn = tiff_of(
            &[field(Tag::Orientation, Value::Short(vec![6]))],
            false,
            None,
        );
        assert_eq!(
            carry_from(&mut std::io::Cursor::new(&only_turn), 10, 10),
            None
        );
        // The right tag with the wrong kind of value is no tag.
        let odd = tiff_of(
            &[
                field(Tag::Make, rational(1, 1)),
                field(Tag::Artist, ascii("   ")),
            ],
            false,
            None,
        );
        assert_eq!(carry_from(&mut std::io::Cursor::new(&odd), 10, 10), None);
        assert_eq!(
            carry_from(&mut std::io::Cursor::new(b"not a picture"), 10, 10),
            None
        );
    }

    /// A file that says nothing about resolution gets 72 dpi; one that says
    /// half of it is not believed about the other half.
    #[test]
    fn resolution_defaults_to_seventy_two_dpi() {
        let make = field(Tag::Make, ascii("Canon"));
        let bare = parse(
            &block(
                &parse_lenient(&tiff_of(std::slice::from_ref(&make), false, None)),
                4,
                4,
            )
            .unwrap(),
        );
        let half = parse(
            &block(
                &parse_lenient(&tiff_of(
                    &[
                        make,
                        field(Tag::XResolution, rational(300, 1)),
                        field(Tag::ResolutionUnit, Value::Short(vec![3])),
                    ],
                    false,
                    None,
                )),
                4,
                4,
            )
            .unwrap(),
        );
        for back in [bare, half] {
            assert_eq!(
                get(&back, Tag::XResolution),
                Some(Entry::rational(Tag::XResolution, 72, 1))
            );
            assert_eq!(
                get(&back, Tag::YResolution),
                Some(Entry::rational(Tag::YResolution, 72, 1))
            );
            assert_eq!(
                get(&back, Tag::ResolutionUnit),
                Some(Entry::short(Tag::ResolutionUnit, 2))
            );
            assert_eq!(
                get(&back, Tag::ExifVersion),
                Some(Entry::new(Tag::ExifVersion, UNDEFINED, 4, b"0230".to_vec()))
            );
        }
    }

    /// A block too big for one APP1 gives up the GPS IFD before anything
    /// else, then the largest optional field, and never what it must say.
    #[test]
    fn an_oversized_block_drops_gps_then_the_largest_field() {
        let long_note = "x".repeat(40_000);
        let long_copyright = "c".repeat(30_000);
        let fields = vec![
            field(Tag::Make, ascii("Canon")),
            field(Tag::Copyright, ascii(&long_copyright)),
            field(Tag::GPSLatitudeRef, ascii("N")),
            field(
                Tag::GPSProcessingMethod,
                Value::Undefined(long_note.into_bytes(), 0),
            ),
        ];
        let source = parse_lenient(&tiff_of(&fields, false, None));
        let tiff = block(&source, 4, 4).unwrap();
        assert!(tiff.len() <= MAX_TIFF, "{}", tiff.len());
        let back = parse(&tiff);
        assert!(
            get(&back, Tag::GPSLatitudeRef).is_none(),
            "GPS should go first"
        );
        assert!(
            get(&back, Tag::Copyright).is_some(),
            "the copyright fits without GPS"
        );

        let huge = "c".repeat(70_000);
        let fields = vec![
            field(Tag::Make, ascii("Canon")),
            field(Tag::Copyright, ascii(&huge)),
        ];
        let back = parse(&block(&parse_lenient(&tiff_of(&fields, false, None)), 4, 4).unwrap());
        assert!(get(&back, Tag::Copyright).is_none());
        assert_eq!(
            get(&back, Tag::Make),
            Some(Entry::ascii(Tag::Make, b"Canon"))
        );
        assert_eq!(
            get(&back, Tag::Orientation),
            Some(Entry::short(Tag::Orientation, 1))
        );
    }

    /// A camera JPEG's APP1 and a RAW's IFD0 are both sources.
    #[test]
    fn jpeg_and_tiff_sources_both_carry() {
        for (name, bytes) in [("jpeg", camera_jpeg(16, 8)), ("tiff", camera_tiff())] {
            let tiff = carry_from(&mut std::io::Cursor::new(&bytes), 16, 8)
                .unwrap_or_else(|| panic!("{name}: nothing carried"));
            let back = parse(&tiff);
            assert_eq!(
                get(&back, Tag::Model),
                Some(Entry::ascii(Tag::Model, b"Canon EOS 60D")),
                "{name}"
            );
            assert!(get(&back, Tag::GPSLatitude).is_some(), "{name}");
            assert!(get(&back, Tag::MakerNote).is_none(), "{name}");
            assert!(tiff.len() < 2048, "{name}: {} bytes", tiff.len());
        }
    }

    /// Truncated and corrupted sources: never a panic, and whatever comes out
    /// is a block a strict reader accepts.
    #[test]
    fn malformed_sources_never_panic_and_never_emit_a_broken_block() {
        let check = |bytes: &[u8]| {
            if let Some(tiff) = carried(&mut std::io::Cursor::new(bytes), 7, 5) {
                assert!(tiff.len() <= MAX_TIFF);
                let back = parse(&tiff);
                assert_eq!(
                    get(&back, Tag::Orientation),
                    Some(Entry::short(Tag::Orientation, 1))
                );
            }
        };
        let jpeg = camera_jpeg(8, 8);
        for len in 0..jpeg.len() {
            check(&jpeg[..len]);
        }
        let tiff = tiff_of(&camera_fields(), true, None);
        for len in 0..tiff.len() {
            check(&tiff[..len]);
        }
        // Every byte of the IFDs and their values, set to the worst value it
        // could hold — counts and offsets become huge, types become nonsense.
        for i in 0..tiff.len() {
            for v in [0x00, 0xFF, 0x80] {
                let mut bad = tiff.clone();
                bad[i] = v;
                check(&bad);
            }
        }
    }
}
