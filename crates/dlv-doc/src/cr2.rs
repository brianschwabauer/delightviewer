//! Canon CR2, read far enough to develop: the sensor data, and the handful of
//! numbers from the maker note that say what the sensor data means.
//!
//! [`crate::raw`] shows a RAW's embedded JPEG and nothing else. This module is
//! the other half for one family — Canon's CR2, the format EOS bodies wrote
//! from 2004 until CR3 replaced it in 2018 — and it stops at the sensor: the
//! demosaic and the colour live in [`crate::rawdev`], which is the only caller.
//!
//! **Hand-written, no libraw**, for the same reason `raw.rs` is: what a CR2
//! needs is one TIFF walk, one maker-note walk and one lossless JPEG decoder,
//! three small parsers against layouts that stopped changing when Canon moved
//! to CR3. Four pieces, in the order a decode meets them:
//!
//! - **The container.** A little-endian TIFF with `CR` and a version at byte
//!   8 and the raw IFD's offset at byte 12. IFD0 carries the make, the model
//!   and the orientation; its EXIF IFD carries the maker note.
//! - **The maker note** (Canon's own IFD). `ModelID` (0x0010) picks the body
//!   out of [`BODIES`] — by number rather than by name, because the same
//!   camera is a "600D", a "Rebel T3i" or a "Kiss X5" depending on where it
//!   was sold. `SensorInfo` (0x00E0) says where the picture is on the sensor,
//!   and `ColorData` (0x4001) carries the as-shot white balance and, on most
//!   bodies, the black and white levels — at offsets that move with every
//!   revision of the block, which is why [`color_data`] is a table.
//! - **The lossless JPEG** (ITU T.81 process 14, Huffman, predictor 1 in
//!   every CR2). [`ljpeg`] decodes it into one flat run of samples.
//! - **The slices** (tag 0xC640). Canon's encoder wrote the sensor as a few
//!   vertical strips, each top to bottom, so the run of samples is not in
//!   raster order until it has been cut back into columns.
//!
//! What is refused, in a sentence rather than an error code
//! ([`DocError::Refused`]), so the viewer can say why it is still showing the
//! camera's preview: anything that is not a CR2, a CR2 from a body missing
//! from [`BODIES`], and the sRAW/mRAW variants, whose samples are YCbCr at
//! reduced chroma resolution rather than a Bayer mosaic.
//!
//! Every offset and length below is a number the file chose. Each one is
//! checked against the bytes actually read before anything is indexed, and
//! every sum of them that could overflow is a checked one: a malformed CR2 is
//! an `Err`, never a panic and never an allocation the file talked us into.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::still::Orientation;
use crate::{DocError, Result};

/// The largest file this module will read into memory. The biggest CR2 any
/// body writes (the 5DS's 50 MP) is under 80 MB; past this, the file is not a
/// CR2 whatever its header says.
const MAX_FILE: u64 = 512 << 20;

/// How many samples the lossless JPEG may declare: 67.1 M. The 5DS's sensor,
/// the largest any CR2 body has, is 52.7 M photosites, so this is room for
/// every CR2 and little more — every sample becomes a `u16` in the frame, the
/// sensor, and four more in the demosaiced picture, so headroom here is
/// memory a crafted header can ask for. A frame header claiming more is
/// refused before anything is allocated for it.
const MAX_SAMPLES: usize = 1 << 26;

/// The widest and tallest sensor frame accepted, after the frame has been
/// reshaped into sensor rows. The 5DS's is 8896 × 5920.
const MAX_SIDE: usize = 16384;

/// The colour of each photosite in a 2 × 2 block, indexed
/// `(row & 1) * 2 + (col & 1)` **in full-sensor coordinates** — from the
/// first photosite of the raw IFD's frame, masked border and all: 0 red, 1
/// green, 2 blue.
///
/// Which of the two a body has is a fact about its sensor readout, not
/// something the picture's offset can say on its own. dcraw and LibRaw place
/// red-green-green-blue at the corner of each body's crop in LibRaw's
/// `canon[]` size table (`src/metadata/identify.cpp`), and a crop whose top row
/// is odd therefore puts a green-blue row first on the sensor. [`Body::cfa`]
/// is that parity, body by body. The picture's own phase then follows from
/// where `SensorInfo` puts it: the 60D is green-blue from the sensor's first
/// row and its picture starts at row 56, column 152 — both even — so its
/// picture starts green-blue too, which is what the raw IFD's own
/// `CR2CFAPattern` (0xC5E0, value 3) says and what the green photosites'
/// statistics show.
pub const RGGB: [u8; 4] = [0, 1, 1, 2];
/// See [`RGGB`].
pub const GBRG: [u8; 4] = [1, 2, 0, 1];

/// One Canon body this module will develop: the number its maker note gives
/// it, the colour matrix that number selects, and the white level to fall
/// back on when its `ColorData` block does not state one.
///
/// The matrices are Adobe's `ColorMatrix2` (D65), XYZ → camera, × 10000, as
/// LibRaw's `adobe_coeff` table carries them (`src/tables/colordata.cpp`,
/// <https://github.com/LibRaw/LibRaw>, fetched November 2026). `white` is the
/// same table's `maximum` column; 0 means it has none, and the sensor's bit
/// depth sets the ceiling instead. The model numbers are Canon's own, as both
/// LibRaw (`libraw_cameraids.h`) and ExifTool (`Canon.pm`, `%canonModelID`)
/// list them.
#[derive(Debug, Clone, Copy)]
pub struct Body {
    /// The maker note's `ModelID` (0x0010).
    pub id: u32,
    /// The name the matrix table knows it by. Two bodies share an id — the
    /// astrophotography 20Da and 60Da — and are told apart by this name
    /// appearing in the file's own model string.
    pub name: &'static str,
    /// The colour filter pattern from the sensor's first photosite, [`RGGB`]
    /// or [`GBRG`].
    pub cfa: [u8; 4],
    /// The table's white level, or 0 for none.
    pub white: u16,
    /// XYZ → camera RGB, × 10000, rows R, G, B.
    pub xyz_to_cam: [i16; 9],
}

const fn body(id: u32, name: &'static str, cfa: [u8; 4], white: u16, xyz_to_cam: [i16; 9]) -> Body {
    Body {
        id,
        name,
        cfa,
        white,
        xyz_to_cam,
    }
}

/// Every EOS body that writes CR2. Bodies that wrote CRW or TIFF before it
/// (D30, D60, 10D, 300D, 1D, 1Ds) and every body that writes CR3 (M50 and
/// everything after it) are deliberately absent: neither kind of file
/// reaches this table.
#[rustfmt::skip]
pub const BODIES: &[Body] = &[
    // The 1-series.
    body(0x8000_0174, "EOS-1D Mark II", RGGB, 0xe80, [6264, -582, -724, -8312, 15948, 2504, -1744, 1919, 8664]),
    body(0x8000_0188, "EOS-1Ds Mark II", GBRG, 0xe80, [6517, -602, -867, -8180, 15926, 2378, -1618, 1771, 7633]),
    body(0x8000_0232, "EOS-1D Mark II N", RGGB, 0xe80, [6240, -466, -822, -8180, 15825, 2500, -1801, 1938, 8042]),
    body(0x8000_0169, "EOS-1D Mark III", RGGB, 0x3bb0, [6291, -540, -976, -8350, 16145, 2311, -1714, 1858, 7326]),
    body(0x8000_0215, "EOS-1Ds Mark III", RGGB, 0x3bb0, [5859, -211, -930, -8255, 16017, 2353, -1732, 1887, 7448]),
    body(0x8000_0281, "EOS-1D Mark IV", GBRG, 0x3bb0, [6014, -220, -795, -4109, 12014, 2361, -561, 1824, 5787]),
    body(0x8000_0269, "EOS-1D X", RGGB, 0x3c4e, [6847, -614, -1014, -4669, 12737, 2139, -1197, 2488, 6846]),
    body(0x8000_0324, "EOS-1D C", RGGB, 0x3c4e, [6847, -614, -1014, -4669, 12737, 2139, -1197, 2488, 6846]),
    body(0x8000_0328, "EOS-1D X Mark II", RGGB, 0x3c4e, [7596, -978, -967, -4808, 12571, 2503, -1398, 2567, 5752]),
    // The 5D and 6D lines.
    body(0x8000_0213, "EOS 5D", RGGB, 0xe6c, [6347, -479, -972, -8297, 15954, 2480, -1968, 2131, 7649]),
    body(0x8000_0218, "EOS 5D Mark II", GBRG, 0x3cf0, [4716, 603, -830, -7798, 15474, 2480, -1496, 1937, 6651]),
    body(0x8000_0285, "EOS 5D Mark III", RGGB, 0x3c80, [6722, -635, -963, -4287, 12460, 2028, -908, 2162, 5668]),
    body(0x8000_0349, "EOS 5D Mark IV", RGGB, 0, [6446, -366, -864, -4436, 12204, 2513, -952, 2496, 6348]),
    body(0x8000_0382, "EOS 5DS", RGGB, 0x3c96, [6250, -711, -808, -5153, 12794, 2636, -1249, 2198, 5610]),
    body(0x8000_0401, "EOS 5DS R", RGGB, 0x3c96, [6250, -711, -808, -5153, 12794, 2636, -1249, 2198, 5610]),
    body(0x8000_0302, "EOS 6D", RGGB, 0x3c82, [7034, -804, -1014, -4420, 12564, 2058, -851, 1994, 5758]),
    body(0x8000_0406, "EOS 6D Mark II", RGGB, 0x38de, [6875, -970, -932, -4691, 12459, 2501, -874, 1953, 5809]),
    // The two-digit and 7D lines.
    body(0x8000_0175, "EOS 20D", RGGB, 0xfff, [6599, -537, -891, -8071, 15783, 2424, -1983, 2234, 7462]),
    body(0x8000_0175, "EOS 20Da", RGGB, 0, [14155, -5065, -1382, -6550, 14633, 2039, -1623, 1824, 6561]),
    body(0x8000_0234, "EOS 30D", RGGB, 0, [6257, -303, -1000, -7880, 15621, 2396, -1714, 1904, 7046]),
    body(0x8000_0190, "EOS 40D", RGGB, 0x3f60, [6071, -747, -856, -7653, 15365, 2441, -2025, 2553, 7315]),
    body(0x8000_0261, "EOS 50D", GBRG, 0x3d93, [4920, 616, -593, -6493, 13964, 2784, -1774, 3178, 7005]),
    body(0x8000_0287, "EOS 60D", GBRG, 0x2ff7, [6719, -994, -925, -4408, 12426, 2211, -887, 2129, 6051]),
    body(0x8000_0287, "EOS 60Da", GBRG, 0x2ff7, [17492, -7240, -2023, -1791, 10323, 1701, -186, 1329, 5406]),
    body(0x8000_0325, "EOS 70D", RGGB, 0x3bc7, [7034, -804, -1014, -4420, 12564, 2058, -851, 1994, 5758]),
    body(0x8000_0350, "EOS 80D", RGGB, 0, [7457, -671, -937, -4849, 12495, 2643, -1213, 2354, 5492]),
    body(0x8000_0408, "EOS 77D", RGGB, 0, [7377, -742, -998, -4235, 11981, 2549, -673, 1918, 5538]),
    body(0x8000_0250, "EOS 7D", GBRG, 0x3510, [6844, -996, -856, -3876, 11761, 2396, -593, 1772, 6198]),
    body(0x8000_0289, "EOS 7D Mark II", RGGB, 0x3510, [7268, -1082, -969, -4186, 11839, 2663, -825, 2029, 5839]),
    // The three- and four-digit lines (Rebel / Kiss).
    body(0x8000_0189, "EOS 350D", RGGB, 0xfff, [6018, -617, -965, -8645, 15881, 2975, -1530, 1719, 7642]),
    body(0x8000_0236, "EOS 400D", RGGB, 0xe8e, [7054, -1501, -990, -8156, 15544, 2812, -1278, 1414, 7796]),
    body(0x8000_0176, "EOS 450D", RGGB, 0x390d, [5784, -262, -821, -7539, 15064, 2672, -1982, 2681, 7427]),
    body(0x8000_0252, "EOS 500D", RGGB, 0x3479, [4763, 712, -646, -6821, 14399, 2640, -1921, 3276, 6561]),
    body(0x8000_0270, "EOS 550D", GBRG, 0x3dd7, [6941, -1164, -857, -3825, 11597, 2534, -416, 1540, 6039]),
    body(0x8000_0286, "EOS 600D", GBRG, 0x3510, [6461, -907, -882, -4300, 12184, 2378, -819, 1944, 5931]),
    body(0x8000_0301, "EOS 650D", RGGB, 0x354d, [6602, -841, -939, -4472, 12458, 2247, -975, 2039, 6148]),
    body(0x8000_0326, "EOS 700D", RGGB, 0x3c00, [6602, -841, -939, -4472, 12458, 2247, -975, 2039, 6148]),
    body(0x8000_0393, "EOS 750D", RGGB, 0x3c00, [6362, -823, -847, -4426, 12109, 2616, -743, 1857, 5635]),
    body(0x8000_0347, "EOS 760D", RGGB, 0x3c00, [6362, -823, -847, -4426, 12109, 2616, -743, 1857, 5635]),
    body(0x8000_0405, "EOS 800D", RGGB, 0, [6970, -512, -968, -4425, 12161, 2553, -739, 1982, 5601]),
    body(0x8000_0346, "EOS 100D", RGGB, 0x350f, [6602, -841, -939, -4472, 12458, 2247, -975, 2039, 6148]),
    body(0x8000_0417, "EOS 200D", RGGB, 0, [7377, -742, -998, -4235, 11981, 2549, -673, 1918, 5538]),
    body(0x8000_0254, "EOS 1000D", RGGB, 0xe43, [6771, -1139, -977, -7818, 15123, 2928, -1244, 1437, 7533]),
    body(0x8000_0288, "EOS 1100D", RGGB, 0x3510, [6444, -904, -893, -4563, 12308, 2535, -903, 2016, 6728]),
    body(0x8000_0327, "EOS 1200D", GBRG, 0x37c2, [6461, -907, -882, -4300, 12184, 2378, -819, 1944, 5931]),
    body(0x8000_0404, "EOS 1300D", GBRG, 0x37c2, [6939, -1016, -866, -4428, 12473, 2177, -1175, 2178, 6162]),
    body(0x8000_0432, "EOS 1500D", GBRG, 0, [8300, -2110, -1120, -4917, 12694, 2482, -938, 2141, 5666]),
    body(0x8000_0422, "EOS 3000D", GBRG, 0, [6939, -1016, -866, -4428, 12473, 2177, -1175, 2178, 6162]),
    // The mirrorless bodies that still wrote CR2.
    body(0x8000_0331, "EOS M", RGGB, 0, [6602, -841, -939, -4472, 12458, 2247, -975, 2039, 6148]),
    body(0x8000_0355, "EOS M2", RGGB, 0, [6400, -480, -888, -5294, 13416, 2047, -1296, 2203, 6137]),
    body(0x0374_0000, "EOS M3", RGGB, 0, [6362, -823, -847, -4426, 12109, 2616, -743, 1857, 5635]),
    body(0x0384_0000, "EOS M10", RGGB, 0, [6400, -480, -888, -5294, 13416, 2047, -1296, 2203, 6137]),
    body(0x0394_0000, "EOS M5", RGGB, 0, [8532, -701, -1167, -4095, 11879, 2508, -797, 2424, 7010]),
    body(0x0398_0000, "EOS M100", RGGB, 0, [8532, -701, -1167, -4095, 11879, 2508, -797, 2424, 7010]),
    body(0x0407_0000, "EOS M6", RGGB, 0, [8532, -701, -1167, -4095, 11879, 2508, -797, 2424, 7010]),
];

/// The body a maker note's `ModelID` names. Where two entries share the id
/// (20D/20Da, 60D/60Da), the one whose name is the longest match inside the
/// file's own model string wins, and the plain body is the fallback.
pub fn find_body(id: u32, model: &str) -> Option<&'static Body> {
    let mut best: Option<&'static Body> = None;
    for b in BODIES.iter().filter(|b| b.id == id) {
        let named = model.contains(b.name);
        let better = match best {
            None => true,
            Some(cur) => named && (!model.contains(cur.name) || b.name.len() > cur.name.len()),
        };
        if better {
            best = Some(b);
        }
    }
    best
}

/// A rectangle on the sensor, in photosites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

/// A CR2's sensor data and what it means.
pub struct Cr2 {
    /// The whole sensor frame as the file stores it, masked borders included.
    pub raw_width: u32,
    pub raw_height: u32,
    /// `raw_width × raw_height` samples, raster order, as the ADC wrote them.
    pub raw: Vec<u16>,
    /// Where the picture is inside the frame (`SensorInfo`). The camera's own
    /// JPEG is exactly this size.
    pub active: Area,
    /// The colour at each 2 × 2 position, full-sensor coordinates — see
    /// [`RGGB`].
    pub cfa: [u8; 4],
    /// The black level of each 2 × 2 position, same indexing as `cfa`: the
    /// mean of the optical-black columns left of the picture (see
    /// [`masked_black`] for why these and not the maker note's).
    pub black: [f32; 4],
    /// What the maker note itself says the black is, same indexing, where
    /// its `ColorData` revision records it. Reported, not used.
    pub black_makernote: Option<[u16; 4]>,
    /// The sensor's clipping point: the maker note's specular white level
    /// where it states one, else [`Body::white`], else the bit depth's
    /// ceiling.
    pub white: u16,
    /// The maker note's (normal, specular) white levels, where stated.
    pub white_makernote: Option<(u16, u16)>,
    /// As-shot white balance multipliers for R, G, B, scaled so G = 1.
    pub wb_as_shot: [f32; 3],
    /// The `ColorData` block's length in `u16`s and the revision number at
    /// its head — together, which layout [`color_data`] read.
    pub color_data: (usize, i16),
    /// IFD0's model string, as written ("Canon EOS 60D").
    pub model: String,
    pub body: &'static Body,
    /// IFD0's orientation tag.
    pub orientation: Orientation,
    /// The lossless JPEG's sample precision.
    pub bits: u8,
    /// The EXIF ISO speed (`ISOSpeedRatings`, 0x8827), where the file states
    /// a positive one. What the noise model in [`crate::rawdev`] scales the
    /// shot noise by.
    pub iso: Option<u32>,
    /// The standard deviation of each 2 × 2 position over the same masked
    /// columns [`black`](Self::black) is the mean of, in ADC counts: this
    /// exposure's read noise, measured rather than looked up (see
    /// [`masked_noise`]).
    pub black_sigma: [f32; 4],
}

/// Read and decode the CR2 at `path`.
pub fn read(path: &Path) -> Result<Cr2> {
    read_cancellable(path, &|| false)
}

/// [`read`], asking `cancelled` once the file is in memory and again once
/// its sensor data is decoded, and stopping with [`DocError::Cancelled`] at
/// the first that says yes — the two points past which the rest is seconds
/// of work for a develop nobody may want any more.
pub fn read_cancellable(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<Cr2> {
    // A FIFO or a device named `.CR2` would block, or read without end; and
    // a file still growing can be longer by the time it is read than when it
    // was measured, so the read itself stops one byte past the limit.
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(refused(path, "is not a regular file"));
    }
    if meta.len() > MAX_FILE {
        return Err(refused(path, "is far larger than any CR2"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(refused(path, "is far larger than any CR2"));
    }
    if cancelled() {
        return Err(DocError::Cancelled);
    }
    parse_cancellable(&bytes, cancelled).map_err(|e| match e {
        DocError::Refused(why) => DocError::Refused(format!("{}: {why}", path.display())),
        other => other,
    })
}

fn refused(path: &Path, why: &str) -> DocError {
    DocError::Refused(format!("{}: {why}", path.display()))
}

/// The sentence every "cannot develop" refusal ends with, so the viewer's
/// message says what it is showing instead.
const SHOWING_PREVIEW: &str = "it cannot be developed, so the camera's own preview is shown";

fn cannot_develop(what: &str) -> DocError {
    DocError::Refused(format!("{what}; {SHOWING_PREVIEW}"))
}

fn malformed(what: &str) -> DocError {
    DocError::Decode(format!("malformed CR2: {what}"))
}

/// Decode a CR2 held in memory. [`read`] is this plus the file.
pub fn parse(bytes: &[u8]) -> Result<Cr2> {
    parse_cancellable(bytes, &|| false)
}

/// [`parse`], asking `cancelled` once the lossless JPEG is decoded.
fn parse_cancellable(bytes: &[u8], cancelled: &dyn Fn() -> bool) -> Result<Cr2> {
    let tiff = Tiff::new(bytes)?;

    // ── IFD0: make, model, orientation, and the way to the maker note.
    let ifd0 = tiff.ifd(tiff.first_ifd)?;
    let make = tiff.ascii(&ifd0, tag::MAKE).unwrap_or_default();
    if !make.starts_with("Canon") {
        return Err(cannot_develop("this is not a Canon CR2"));
    }
    let model = tiff.ascii(&ifd0, tag::MODEL).unwrap_or_default();
    let orientation = tiff
        .uint(&ifd0, tag::ORIENTATION)
        .map(|v| Orientation::from_exif(v as u16))
        .unwrap_or_default();

    let exif_at = tiff
        .uint(&ifd0, tag::EXIF_IFD)
        .ok_or_else(|| malformed("no EXIF directory"))?;
    let exif = tiff.ifd(exif_at)?;
    let iso = tiff
        .uint(&exif, tag::ISO)
        .filter(|&v| v > 0)
        .map(|v| v.min(u32::MAX as u64) as u32);
    let note_at = exif
        .iter()
        .find(|e| e.tag == tag::MAKER_NOTE)
        .map(|e| tiff.value_offset(e))
        .ok_or_else(|| malformed("no maker note"))?;
    let note = tiff.ifd(note_at)?;

    let model_id = tiff
        .uint(&note, mn::MODEL_ID)
        .ok_or_else(|| malformed("no camera model number"))? as u32;
    let body = find_body(model_id, &model).ok_or_else(|| {
        cannot_develop(&format!(
            "the {} (Canon model {model_id:#010x}) has no colour matrix here",
            if model.is_empty() { "camera" } else { &model }
        ))
    })?;

    let sensor = tiff
        .u16s(&note, mn::SENSOR_INFO)
        .ok_or_else(|| malformed("no SensorInfo"))?;
    let cdata = tiff
        .u16s(&note, mn::COLOR_DATA)
        .ok_or_else(|| malformed("no ColorData"))?;
    let colour = color_data(&cdata)?;

    // ── The raw IFD: the strip, and how it is sliced.
    let raw_ifd = tiff.ifd(tiff.raw_ifd)?;
    let strip_at = tiff
        .uint(&raw_ifd, tag::STRIP_OFFSETS)
        .ok_or_else(|| malformed("the raw IFD has no strip"))?;
    let strip_len = tiff
        .uint(&raw_ifd, tag::STRIP_BYTE_COUNTS)
        .ok_or_else(|| malformed("the raw IFD has no strip length"))?;
    let strip = slice(bytes, strip_at, strip_len)
        .ok_or_else(|| malformed("the strip runs past the file"))?;
    // A slice tag that is there but cannot be read is a damaged file, not an
    // unsliced one: read as raster order, its samples would come out sheared.
    let slices = match Tiff::find(&raw_ifd, tag::CR2_SLICE) {
        None => None,
        Some(_) => Some(
            tiff.u16s(&raw_ifd, tag::CR2_SLICE)
                .ok_or_else(|| malformed("the slice tag runs past the file"))?,
        ),
    };

    let frame = ljpeg::decode(strip, MAX_SAMPLES)?;
    if cancelled() {
        return Err(DocError::Cancelled);
    }
    if frame.components != 2 && frame.components != 4 {
        return Err(cannot_develop(&format!(
            "a CR2 whose sensor data has {} components is not a Bayer mosaic",
            frame.components
        )));
    }

    let (raw_width, raw_height) = sensor_shape(frame.width, frame.height, frame.components)?;
    let raw = unslice(&frame.samples, raw_width, raw_height, slices.as_deref())?;

    let active = active_area(&sensor, raw_width as u32, raw_height as u32)?;
    let black = masked_black(&raw, raw_width, active)?;
    let black_sigma = masked_noise(&raw, raw_width, active, black);

    // Levels a 12-bit body states on a 14-bit scale come down to the data's
    // own — LibRaw's `open.cpp` does the same, for the same bodies.
    let ceiling = ((1u32 << frame.bits) - 1) as u16;
    let mut black_mn = colour.black;
    let mut white_mn = colour.white;
    if frame.bits < 14 {
        if let Some((_, specular)) = white_mn {
            if specular > ceiling {
                let div = 1u16 << (14 - frame.bits);
                white_mn = white_mn.map(|(n, s)| (n / div, s / div));
                black_mn = black_mn.map(|b| b.map(|v| v / div));
            }
        }
    }
    let white = match white_mn {
        Some((_, specular)) if specular > 0 => specular,
        _ if body.white > 0 => body.white,
        _ => ceiling,
    };
    if black.iter().any(|&b| b >= white as f32) {
        return Err(malformed("the black level is above the white level"));
    }

    Ok(Cr2 {
        raw_width: raw_width as u32,
        raw_height: raw_height as u32,
        raw,
        active,
        cfa: body.cfa,
        black,
        black_makernote: black_mn.map(|b| rggb_to_cfa(b, body.cfa)),
        white,
        white_makernote: white_mn,
        wb_as_shot: colour.wb,
        color_data: (cdata.len(), colour.version),
        model,
        body,
        orientation,
        bits: frame.bits,
        iso,
        black_sigma,
    })
}

/// The sensor's width and height from the lossless JPEG's frame, read the way
/// dcraw reads it: components side by side make one sensor row, and a frame
/// more than four times wider than it is tall is two sensor rows to the frame
/// row. Either side past [`MAX_SIDE`] is refused.
fn sensor_shape(width: u32, height: u32, components: u8) -> Result<(usize, usize)> {
    let mut raw_width = (width as usize)
        .checked_mul(components as usize)
        .ok_or_else(|| malformed("frame width overflows"))?;
    let mut raw_height = height as usize;
    if raw_width > 4 * raw_height {
        raw_width /= 2;
        raw_height *= 2;
    }
    if raw_width > MAX_SIDE || raw_height > MAX_SIDE {
        return Err(malformed("the sensor is larger than any camera's"));
    }
    Ok((raw_width, raw_height))
}

/// A maker note's R, G1, G2, B quadruple, put in [`Cr2::cfa`]'s order. The
/// first green is the one sharing a row with red, as Canon writes it.
fn rggb_to_cfa(v: [u16; 4], cfa: [u8; 4]) -> [u16; 4] {
    let mut out = [0u16; 4];
    let mut greens = 0;
    for (pos, &c) in cfa.iter().enumerate() {
        out[pos] = match c {
            0 => v[0],
            2 => v[3],
            _ => {
                // The green in red's row (position 0 or 1) is G1.
                let red_row = cfa[pos & 2] == 0 || cfa[(pos & 2) + 1] == 0;
                greens += 1;
                if red_row {
                    v[1]
                } else {
                    v[2]
                }
            }
        };
    }
    debug_assert_eq!(greens, 2);
    out
}

/// The picture's rectangle, from `SensorInfo` (ExifTool's `Canon::SensorInfo`):
/// `u16`s at index 1 and 2 are the sensor's size, and 5–8 the picture's left,
/// top, right and bottom edges, **inclusive**.
fn active_area(sensor: &[u16], raw_width: u32, raw_height: u32) -> Result<Area> {
    let get = |i: usize| {
        sensor
            .get(i)
            .map(|&v| v as u32)
            .ok_or_else(|| malformed("short SensorInfo"))
    };
    let (left, top, right, bottom) = (get(5)?, get(6)?, get(7)?, get(8)?);
    if right < left || bottom < top || right >= raw_width || bottom >= raw_height {
        return Err(malformed("SensorInfo's picture is not inside the sensor"));
    }
    let area = Area {
        left,
        top,
        width: right - left + 1,
        height: bottom - top + 1,
    };
    // The demosaic mirrors two photosites past each edge.
    if area.width < 3 || area.height < 3 {
        return Err(malformed("the picture is smaller than 3 × 3"));
    }
    Ok(area)
}

/// How far left of the picture the masked columns stop. The photosites just
/// outside the picture are not fully shielded — their mean climbs toward the
/// picture's — so the black is read only from columns that sit well inside
/// the mask.
const MASK_INNER_GAP: u32 = 12;
/// The sensor's first columns, which on some bodies read high; LibRaw skips
/// two.
const MASK_OUTER_SKIP: u32 = 2;
/// The fewest masked columns a black level is computed from.
const MASK_MIN_COLUMNS: u32 = 8;

/// The black level of each 2 × 2 position: the mean of the masked columns
/// left of the picture, over the picture's rows.
///
/// **Why the mask and not the maker note.** LibRaw reads the black from the
/// same masked columns for every CR2 body it knows the borders of (its
/// `crop_masked_pixels`), and uses the maker note's `PerChannelBlackLevel`
/// only for bodies it does not. The two agree to within a count or two on the
/// 60D, but the mask is measured on *this* exposure — it tracks the sensor's
/// temperature and the long-exposure drift the maker note's fixed numbers do
/// not — and it is what the LibRaw comparison expects.
pub fn masked_black(raw: &[u16], raw_width: usize, active: Area) -> Result<[f32; 4]> {
    let stop = active.left.saturating_sub(MASK_INNER_GAP);
    if stop < MASK_OUTER_SKIP + MASK_MIN_COLUMNS {
        return Err(cannot_develop(
            "this CR2 has no masked border to read its black level from",
        ));
    }
    let mut sum = [0u64; 4];
    let mut count = [0u64; 4];
    for row in active.top..active.top + active.height {
        let line = &raw[row as usize * raw_width..][..raw_width];
        for col in MASK_OUTER_SKIP..stop {
            let pos = ((row & 1) * 2 + (col & 1)) as usize;
            sum[pos] += line[col as usize] as u64;
            count[pos] += 1;
        }
    }
    Ok(std::array::from_fn(|i| {
        sum[i] as f32 / count[i].max(1) as f32
    }))
}

/// The standard deviation of each 2 × 2 position over [`masked_black`]'s
/// columns, about `mean` (its answer): the read noise of this exposure, in
/// ADC counts. A border too narrow to have a black level has no noise either;
/// [`masked_black`] has already refused it by the time this is called.
///
/// It includes whatever row and column pattern the sensor adds in the dark,
/// which is right for its one use — scaling the denoise's model of read noise
/// from the ISO it was fitted at to this file's (`rawdev::noise_model`).
pub fn masked_noise(raw: &[u16], raw_width: usize, active: Area, mean: [f32; 4]) -> [f32; 4] {
    let stop = active.left.saturating_sub(MASK_INNER_GAP);
    let mut sum = [0f64; 4];
    let mut count = [0u64; 4];
    for row in active.top..active.top + active.height {
        let line = &raw[row as usize * raw_width..][..raw_width];
        for col in MASK_OUTER_SKIP..stop {
            let pos = ((row & 1) * 2 + (col & 1)) as usize;
            let d = line[col as usize] as f64 - mean[pos] as f64;
            sum[pos] += d * d;
            count[pos] += 1;
        }
    }
    std::array::from_fn(|i| (sum[i] / count[i].max(1) as f64).sqrt() as f32)
}

// ── ColorData (maker note 0x4001) ───────────────────────────────────────────

/// What the `ColorData` block says, whichever revision of it this is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorData {
    /// The revision number at the block's head (ExifTool's
    /// `ColorDataVersion`, LibRaw's `ColorDataSubVer`).
    pub version: i16,
    /// As-shot multipliers R, G, B with G = 1.
    pub wb: [f32; 3],
    /// `PerChannelBlackLevel`, R G1 G2 B, where this revision records it.
    pub black: Option<[u16; 4]>,
    /// (`NormalWhiteLevel`, `SpecularWhiteLevel`), where recorded.
    pub white: Option<(u16, u16)>,
}

/// Read a `ColorData` block. The layout is chosen by the block's **length**
/// and then by the revision number in its first `u16` — both exactly as
/// LibRaw's `canon.cpp` does, offsets in `u16`s, cross-checked against
/// ExifTool's `Canon::ColorData1`…`ColorData8` tables:
///
/// | length | block | bodies | as-shot | black | white |
/// |---|---|---|---|---|---|
/// | 582 | 1 | 20D, 350D | 0x19 | — | — |
/// | 653 | 2 | 1D/1Ds Mark II | 0x22 | — | — |
/// | 796 | 3 | 1D Mark II N, 5D, 30D, 400D | 0x3f | 0xc4 | — |
/// | 674…1346 | 4, rev 4–5 | 1Ds Mark III, 450D, 1000D | 0x3f | 0x2b4 | 0x2b8 |
/// | | 4, rev 6–7 | 5D Mark II, 50D, 500D, 550D, 7D, 1D Mark IV | 0x3f | 0x2cb | 0x2cf |
/// | | 4, rev 9 | 60D, 1100D | 0x3f | 0x2cf | 0x2d3 |
/// | | 4, rev 2–3 | 1D Mark III, 40D | 0x3f | — | — |
/// | 5120 | 5, rev −4 | M5, M6, M100 | 0x47 | 0x14d | 0x569 |
/// | | 5, rev −3 | M3, M10 | 0x47 | 0x108 | — |
/// | 1273, 1275 | 6 | 600D, 1200D | 0x3f | 0x1df | 0x1e3 |
/// | 1312…1506 | 7, rev 10 | 1D X, 5D Mark III, 6D, 70D, 100D, 650D, 700D, M, M2 | 0x3f | 0x1f8 | 0x1fc |
/// | | 7, rev 11 | 7D Mark II, 750D, 760D | 0x3f | 0x2d8 | 0x2dc |
/// | 1353…1602 | 8, rev 14 | 1300D, 1500D, 3000D | 0x3f | 0x22c | 0x230 |
/// | | 8, other | 5DS, 5D Mark IV, 80D, 1D X Mark II, 6D Mark II, 77D, 200D, 800D | 0x3f | 0x30a | 0x30e |
///
/// The white levels are two `u16`s, normal then specular. Revisions 2 and 3
/// of block 4 have black levels at 0xe7 in LibRaw, but ExifTool reads that
/// field as an *average* and neither records a white; they are reported as
/// "not stated". Blocks 9 and later belong to CR3 bodies and are refused.
pub fn color_data(cd: &[u16]) -> Result<ColorData> {
    let version = cd.first().map(|&v| v as i16).unwrap_or(0);
    let (as_shot, black, white): (usize, Option<usize>, Option<usize>) = match cd.len() {
        582 => (0x19, None, None),
        653 => (0x22, None, None),
        796 => (0x3f, Some(0xc4), None),
        674 | 692 | 702 | 1227 | 1250 | 1251 | 1337 | 1338 | 1346 => match version {
            4 | 5 => (0x3f, Some(0x2b4), Some(0x2b8)),
            6 | 7 => (0x3f, Some(0x2cb), Some(0x2cf)),
            9 => (0x3f, Some(0x2cf), Some(0x2d3)),
            _ => (0x3f, None, None),
        },
        5120 => match version {
            -4 => (0x47, Some(0x14d), Some(0x569)),
            -3 => (0x47, Some(0x108), None),
            _ => {
                return Err(cannot_develop(
                    "this CR2's colour data is a revision not known here",
                ))
            }
        },
        1273 | 1275 => (0x3f, Some(0x1df), Some(0x1e3)),
        1312 | 1313 | 1316 | 1506 => match version {
            10 => (0x3f, Some(0x1f8), Some(0x1fc)),
            11 => (0x3f, Some(0x2d8), Some(0x2dc)),
            _ => {
                return Err(cannot_develop(
                    "this CR2's colour data is a revision not known here",
                ))
            }
        },
        1353 | 1560 | 1592 | 1602 => match version {
            14 => (0x3f, Some(0x22c), Some(0x230)),
            _ => (0x3f, Some(0x30a), Some(0x30e)),
        },
        _ => {
            return Err(cannot_develop(
                "this CR2's colour data is a layout not known here",
            ))
        }
    };

    let four = |at: usize| -> Result<[u16; 4]> {
        cd.get(at..at + 4)
            .map(|s| [s[0], s[1], s[2], s[3]])
            .ok_or_else(|| malformed("ColorData is shorter than its layout"))
    };
    let rggb = four(as_shot)?;
    let g = (rggb[1] as f32 + rggb[2] as f32) / 2.0;
    if rggb[0] == 0 || rggb[3] == 0 || g <= 0.0 || (rggb[0] as i16) < 0 || (rggb[3] as i16) < 0 {
        return Err(malformed("the as-shot white balance is not positive"));
    }
    let wb = [rggb[0] as f32 / g, 1.0, rggb[3] as f32 / g];

    let black = black.map(four).transpose()?;
    let white = match white {
        Some(at) => match cd.get(at..at + 2) {
            Some(s) if s[1] > 0 => Some((s[0], s[1])),
            Some(_) => None,
            None => return Err(malformed("ColorData is shorter than its layout")),
        },
        None => None,
    };
    Ok(ColorData {
        version,
        wb,
        black,
        white,
    })
}

// ── Slices (raw IFD 0xC640) ─────────────────────────────────────────────────

/// Put the lossless JPEG's run of samples back into raster order.
///
/// `slices` is the CR2 slice tag's `[n, width, last_width]`: the sensor was
/// written as `n` vertical strips `width` wide and one more `last_width`
/// wide, each strip complete from the top row to the bottom before the next
/// begins. No tag means one strip as wide as the sensor, which is raster
/// order already.
fn unslice(
    samples: &[u16],
    raw_width: usize,
    raw_height: usize,
    slices: Option<&[u16]>,
) -> Result<Vec<u16>> {
    let total = raw_width
        .checked_mul(raw_height)
        .ok_or_else(|| malformed("sensor size overflows"))?;
    if samples.len() != total {
        return Err(malformed("the lossless JPEG's size is not the sensor's"));
    }
    let widths: Vec<usize> = match slices {
        None => vec![raw_width],
        Some(s) if s.len() >= 3 && s[0] == 0 => vec![raw_width],
        Some(s) if s.len() >= 3 => {
            let (n, w, last) = (s[0] as usize, s[1] as usize, s[2] as usize);
            let sum = n.checked_mul(w).and_then(|v| v.checked_add(last));
            if w == 0 || last == 0 || sum != Some(raw_width) {
                return Err(malformed("the slice widths do not add up to the sensor's"));
            }
            let mut v = vec![w; n];
            v.push(last);
            v
        }
        Some(_) => return Err(malformed("short slice tag")),
    };

    let mut raw = vec![0u16; total];
    let mut at = 0usize;
    let mut left = 0usize;
    for &w in &widths {
        for row in 0..raw_height {
            let dst = row * raw_width + left;
            raw[dst..dst + w].copy_from_slice(&samples[at..at + w]);
            at += w;
        }
        left += w;
    }

    // The 1D Mark III's encoder starts two samples late, so every sample sits
    // two places right of where it belongs — dcraw's `raw_width == 3984`
    // special case, which is the only way to recognise it.
    if raw_width == 3984 {
        raw.copy_within(2.., 0);
        let n = raw.len();
        raw[n - 2..].fill(0);
    }
    Ok(raw)
}

// ── The TIFF container ──────────────────────────────────────────────────────

/// TIFF tags read from IFD0, the EXIF IFD and the raw IFD.
mod tag {
    pub const MAKE: u16 = 0x010F;
    pub const MODEL: u16 = 0x0110;
    pub const STRIP_OFFSETS: u16 = 0x0111;
    pub const ORIENTATION: u16 = 0x0112;
    pub const STRIP_BYTE_COUNTS: u16 = 0x0117;
    pub const EXIF_IFD: u16 = 0x8769;
    pub const ISO: u16 = 0x8827;
    pub const MAKER_NOTE: u16 = 0x927C;
    pub const CR2_SLICE: u16 = 0xC640;
}

/// Canon maker-note tags.
mod mn {
    pub const MODEL_ID: u16 = 0x0010;
    pub const SENSOR_INFO: u16 = 0x00E0;
    pub const COLOR_DATA: u16 = 0x4001;
}

/// The bytes `len` long at `at`, if they are all inside `bytes`.
fn slice(bytes: &[u8], at: u64, len: u64) -> Option<&[u8]> {
    let start = usize::try_from(at).ok()?;
    let len = usize::try_from(len).ok()?;
    bytes.get(start..start.checked_add(len)?)
}

struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    /// The four value bytes — the value when it fits, its offset when not.
    inline: [u8; 4],
}

/// A CR2's TIFF structure, over the whole file in memory. CR2 is always
/// little-endian, and every offset in it — the maker note's included — is
/// from the start of the file.
struct Tiff<'a> {
    bytes: &'a [u8],
    first_ifd: u64,
    raw_ifd: u64,
}

impl<'a> Tiff<'a> {
    fn new(bytes: &'a [u8]) -> Result<Tiff<'a>> {
        if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
            return Err(cannot_develop("this is a CR3, not a CR2"));
        }
        if bytes.len() < 16 || &bytes[0..4] != b"II*\0" || &bytes[8..10] != b"CR" || bytes[10] != 2
        {
            return Err(cannot_develop("this is not a Canon CR2"));
        }
        Ok(Tiff {
            bytes,
            first_ifd: le32(&bytes[4..8]) as u64,
            raw_ifd: le32(&bytes[12..16]) as u64,
        })
    }

    fn ifd(&self, at: u64) -> Result<Vec<Entry>> {
        let head = slice(self.bytes, at, 2)
            .ok_or_else(|| malformed("a directory offset is outside the file"))?;
        let count = le16(head) as u64;
        let body = slice(self.bytes, at + 2, count * 12)
            .ok_or_else(|| malformed("a directory runs past the end of the file"))?;
        Ok(body
            .as_chunks::<12>()
            .0
            .iter()
            .map(|e| Entry {
                tag: le16(&e[0..2]),
                kind: le16(&e[2..4]),
                count: le32(&e[4..8]),
                inline: [e[8], e[9], e[10], e[11]],
            })
            .collect())
    }

    fn value_offset(&self, e: &Entry) -> u64 {
        le32(&e.inline) as u64
    }

    fn find(entries: &[Entry], t: u16) -> Option<&Entry> {
        entries.iter().find(|e| e.tag == t)
    }

    /// The first value of an integer tag, whatever its width.
    fn uint(&self, entries: &[Entry], t: u16) -> Option<u64> {
        let e = Self::find(entries, t)?;
        let width = match e.kind {
            1 | 7 => 1,
            3 => 2,
            4 | 13 => 4,
            _ => return None,
        };
        if e.count == 0 {
            return None;
        }
        let first = if (width as u64).checked_mul(e.count as u64)? <= 4 {
            &e.inline[..width]
        } else {
            slice(self.bytes, self.value_offset(e), width as u64)?
        };
        Some(match width {
            1 => first[0] as u64,
            2 => le16(first) as u64,
            _ => le32(first) as u64,
        })
    }

    /// An ASCII tag, up to its first NUL, trimmed.
    fn ascii(&self, entries: &[Entry], t: u16) -> Option<String> {
        let e = Self::find(entries, t)?;
        if e.kind != 2 {
            return None;
        }
        let raw: &[u8] = if e.count <= 4 {
            &e.inline[..e.count as usize]
        } else {
            slice(self.bytes, self.value_offset(e), e.count as u64)?
        };
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        Some(String::from_utf8_lossy(&raw[..end]).trim().to_string())
    }

    /// A tag's values as `u16`s — SHORT and SSHORT read as stored, and
    /// UNDEFINED blocks (which is how some writers type a maker-note array)
    /// read as little-endian pairs.
    fn u16s(&self, entries: &[Entry], t: u16) -> Option<Vec<u16>> {
        let e = Self::find(entries, t)?;
        let bytes: &[u8] = match e.kind {
            3 | 8 => {
                let total = 2u64.checked_mul(e.count as u64)?;
                if total <= 4 {
                    return Some(
                        e.inline[..total as usize]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|b| u16::from_le_bytes(*b))
                            .collect(),
                    );
                }
                slice(self.bytes, self.value_offset(e), total)?
            }
            7 => {
                if e.count <= 4 {
                    return Some(
                        e.inline[..e.count as usize]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|b| u16::from_le_bytes(*b))
                            .collect(),
                    );
                }
                slice(self.bytes, self.value_offset(e), e.count as u64)?
            }
            _ => return None,
        };
        Some(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes(*b))
                .collect(),
        )
    }
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

// ── Lossless JPEG (ITU T.81, process 14) ────────────────────────────────────

/// The lossless JPEG Canon wraps a CR2's sensor data in: Huffman-coded
/// differences from a predicted neighbour, one scan, no restart markers.
///
/// Only what a CR2 can contain is accepted — a lossless frame (SOF3) with
/// every component sampled 1 × 1 and all of them in one interleaved scan —
/// and everything else is an error rather than a guess. Within that, all
/// seven predictors and the point transform are honoured, because they cost
/// one `match` and the standard defines them.
pub mod ljpeg {
    use crate::{DocError, Result};

    /// A decoded frame: `height` lines of `width` samples per component,
    /// components interleaved within the line.
    pub struct Frame {
        pub width: u32,
        pub height: u32,
        pub components: u8,
        pub bits: u8,
        /// `width × height × components` samples, in coding order.
        pub samples: Vec<u16>,
    }

    fn bad(what: &str) -> DocError {
        DocError::Decode(format!("lossless JPEG: {what}"))
    }

    /// A Huffman table as one lookup over the next 16 bits of the stream:
    /// each entry is `(code length, symbol)`, length 0 for "no such code".
    struct Huffman {
        lut: Vec<(u8, u8)>,
    }

    impl Huffman {
        fn new(counts: &[u8; 16], symbols: &[u8]) -> Result<Huffman> {
            let mut lut = vec![(0u8, 0u8); 1 << 16];
            let mut code: u32 = 0;
            let mut k = 0usize;
            for (i, &n) in counts.iter().enumerate() {
                let len = i as u32 + 1;
                for _ in 0..n {
                    let sym = *symbols
                        .get(k)
                        .ok_or_else(|| bad("Huffman table is short"))?;
                    if sym > 16 {
                        return Err(bad("difference category above 16"));
                    }
                    if code >= 1 << len {
                        return Err(bad("Huffman table overflows its code space"));
                    }
                    let shift = 16 - len;
                    let first = (code << shift) as usize;
                    lut[first..first + (1usize << shift)].fill((len as u8, sym));
                    code += 1;
                    k += 1;
                }
                code <<= 1;
            }
            Ok(Huffman { lut })
        }
    }

    /// The entropy-coded bits of a scan, with the `FF 00` stuffing removed
    /// and anything past the scan's end (a marker, or the end of the data)
    /// read as zeros — counted, so a stream that runs out is an error rather
    /// than a picture padded with garbage.
    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
        acc: u64,
        /// Valid bits at the top of `acc`.
        n: u32,
        /// How many of those `n` bits are padding past the scan's end.
        pad: u32,
        ended: bool,
    }

    impl<'a> Bits<'a> {
        fn new(data: &'a [u8]) -> Bits<'a> {
            Bits {
                data,
                pos: 0,
                acc: 0,
                n: 0,
                pad: 0,
                ended: false,
            }
        }

        #[inline(always)]
        fn refill(&mut self) {
            while self.n <= 56 {
                let mut byte = 0u8;
                if !self.ended {
                    match self.data.get(self.pos) {
                        Some(&0xFF) => match self.data.get(self.pos + 1) {
                            Some(0x00) => {
                                byte = 0xFF;
                                self.pos += 2;
                            }
                            _ => self.ended = true,
                        },
                        Some(&b) => {
                            byte = b;
                            self.pos += 1;
                        }
                        None => self.ended = true,
                    }
                }
                if self.ended {
                    self.pad = self.pad.saturating_add(8);
                }
                self.acc |= (byte as u64) << (56 - self.n);
                self.n += 8;
            }
        }

        #[inline(always)]
        fn peek16(&self) -> usize {
            (self.acc >> 48) as usize
        }

        #[inline(always)]
        fn consume(&mut self, k: u32) {
            self.acc <<= k;
            self.n -= k;
        }

        /// `k` bits (k ≤ 16) as an unsigned number. The caller has refilled.
        #[inline(always)]
        fn take(&mut self, k: u32) -> u32 {
            if k == 0 {
                return 0;
            }
            let v = (self.acc >> (64 - k)) as u32;
            self.consume(k);
            v
        }

        /// Has decoding eaten into the padding past the scan's end?
        fn overran(&self) -> bool {
            self.n < self.pad
        }
    }

    /// One Huffman-coded difference (T.81 F.2.2.1, with H.1.2.2's category
    /// 16, which carries no extra bits and means 32768).
    #[inline(always)]
    fn diff(bits: &mut Bits, table: &Huffman) -> Result<i32> {
        bits.refill();
        let (len, s) = table.lut[bits.peek16()];
        if len == 0 {
            return Err(bad("a code that is not in the Huffman table"));
        }
        bits.consume(len as u32);
        Ok(match s {
            0 => 0,
            16 => 32768,
            s => {
                let v = bits.take(s as u32) as i32;
                if v < 1 << (s - 1) {
                    v - (1 << s) + 1
                } else {
                    v
                }
            }
        })
    }

    /// Decode the lossless JPEG in `data`, refusing a frame of more than
    /// `max_samples` samples before allocating it.
    pub fn decode(data: &[u8], max_samples: usize) -> Result<Frame> {
        if data.get(0..2) != Some(&[0xFF, 0xD8]) {
            return Err(bad("no start-of-image marker"));
        }
        let mut at = 2usize;
        // Each slot's latest definition, as the DHT gave it: counts and
        // symbols. A lookup costs 128 KB to build, and a strip may define a
        // slot any number of times, so only the tables the scan names are
        // built, once, when the scan header has been read.
        let mut tables: [Option<([u8; 16], &[u8])>; 4] = [None; 4];
        let mut frame: Option<(u8, u32, u32, Vec<u8>)> = None;

        loop {
            // Markers may be padded with any number of FFs.
            while data.get(at) == Some(&0xFF) && data.get(at + 1) == Some(&0xFF) {
                at += 1;
            }
            let (Some(&0xFF), Some(&marker)) = (data.get(at), data.get(at + 1)) else {
                return Err(bad("expected a marker"));
            };
            at += 2;
            if marker == 0xD9 {
                return Err(bad("image ended before its scan"));
            }
            let seg_len = data
                .get(at..at + 2)
                .map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
                .ok_or_else(|| bad("truncated segment length"))?;
            if seg_len < 2 {
                return Err(bad("segment shorter than its own length field"));
            }
            let seg = data
                .get(at + 2..at + seg_len)
                .ok_or_else(|| bad("segment runs past the data"))?;
            at += seg_len;

            match marker {
                0xC4 => {
                    let mut p = 0usize;
                    while p < seg.len() {
                        let tc_th = seg[p];
                        let counts: [u8; 16] = seg
                            .get(p + 1..p + 17)
                            .and_then(|c| c.try_into().ok())
                            .ok_or_else(|| bad("truncated Huffman table"))?;
                        let total: usize = counts.iter().map(|&c| c as usize).sum();
                        let symbols = seg
                            .get(p + 17..p + 17 + total)
                            .ok_or_else(|| bad("truncated Huffman symbols"))?;
                        let slot = (tc_th & 0x0F) as usize;
                        if slot > 3 {
                            return Err(bad("Huffman table slot above 3"));
                        }
                        tables[slot] = Some((counts, symbols));
                        p += 17 + total;
                    }
                }
                0xC3 => {
                    let head = seg.get(0..6).ok_or_else(|| bad("truncated frame header"))?;
                    let bits = head[0];
                    let height = u16::from_be_bytes([head[1], head[2]]) as u32;
                    let width = u16::from_be_bytes([head[3], head[4]]) as u32;
                    let nf = head[5];
                    if !(2..=16).contains(&bits) {
                        return Err(bad("sample precision outside 2–16 bits"));
                    }
                    if !(1..=4).contains(&nf) || width == 0 || height == 0 {
                        return Err(bad("empty frame"));
                    }
                    let comps = seg
                        .get(6..6 + 3 * nf as usize)
                        .ok_or_else(|| bad("truncated component list"))?;
                    let mut ids = Vec::new();
                    for c in comps.as_chunks::<3>().0 {
                        if c[1] != 0x11 {
                            return Err(DocError::Refused(
                                "this CR2 is an sRAW or mRAW — its samples are subsampled colour, \
                                 not a sensor mosaic; it cannot be developed, so the camera's own \
                                 preview is shown"
                                    .into(),
                            ));
                        }
                        ids.push(c[0]);
                    }
                    frame = Some((bits, width, height, ids));
                }
                0xC0..=0xCF if marker != 0xC4 && marker != 0xC8 && marker != 0xCC => {
                    return Err(bad("not a lossless Huffman frame"));
                }
                0xDD => {
                    if seg.get(0..2) != Some(&[0, 0]) {
                        return Err(bad("restart intervals are not supported"));
                    }
                }
                0xDA => {
                    let (bits, width, height, ids) = frame
                        .take()
                        .ok_or_else(|| bad("scan before frame header"))?;
                    let ns = *seg.first().ok_or_else(|| bad("truncated scan header"))? as usize;
                    if ns != ids.len() {
                        return Err(bad("the scan does not carry every component"));
                    }
                    let list = seg
                        .get(1..1 + 2 * ns)
                        .ok_or_else(|| bad("truncated scan header"))?;
                    let tail = seg
                        .get(1 + 2 * ns..4 + 2 * ns)
                        .ok_or_else(|| bad("truncated scan header"))?;
                    let (predictor, pt) = (tail[0], tail[2] & 0x0F);
                    if !(1..=7).contains(&predictor) {
                        return Err(bad("predictor outside 1–7"));
                    }
                    if pt >= bits {
                        return Err(bad("point transform as wide as the samples"));
                    }
                    let mut built: [Option<Huffman>; 4] = [None, None, None, None];
                    let mut slots = Vec::with_capacity(ns);
                    for (i, c) in list.as_chunks::<2>().0.iter().enumerate() {
                        if c[0] != ids[i] {
                            return Err(bad("scan components out of frame order"));
                        }
                        let slot = (c[1] >> 4) as usize;
                        let (counts, symbols) =
                            tables.get(slot).copied().flatten().ok_or_else(|| {
                                bad("scan names a Huffman table that was never defined")
                            })?;
                        if built[slot].is_none() {
                            built[slot] = Some(Huffman::new(&counts, symbols)?);
                        }
                        slots.push(slot);
                    }
                    let huff: Vec<&Huffman> = slots
                        .iter()
                        .filter_map(|&slot| built[slot].as_ref())
                        .collect();
                    let entropy = data.get(at..).unwrap_or(&[]);
                    return scan(
                        entropy,
                        &huff,
                        bits,
                        pt,
                        predictor,
                        width,
                        height,
                        max_samples,
                    );
                }
                // APPn, COM, DQT and the rest carry nothing a lossless decode needs.
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan(
        entropy: &[u8],
        huff: &[&Huffman],
        bits: u8,
        pt: u8,
        predictor: u8,
        width: u32,
        height: u32,
        max_samples: usize,
    ) -> Result<Frame> {
        let nc = huff.len();
        let w = width as usize;
        let h = height as usize;
        let total = w
            .checked_mul(h)
            .and_then(|v| v.checked_mul(nc))
            .filter(|&t| t <= max_samples)
            .ok_or_else(|| bad("frame larger than any sensor"))?;
        // Every sample costs at least one bit, so a frame cannot hold more
        // samples than its entropy-coded data has bits. Checked before the
        // allocation, which is what this bound is for.
        if total / 8 > entropy.len() {
            return Err(bad("frame larger than its data"));
        }

        let mut out = vec![0u16; total];
        let mut bits_in = Bits::new(entropy);
        let initial = 1i32 << (bits - pt - 1);
        let line = w * nc;
        let mask = 0xFFFFu32;

        for row in 0..h {
            let (done, rest) = out.split_at_mut(row * line);
            let cur = &mut rest[..line];
            let prev = if row == 0 {
                None
            } else {
                Some(&done[(row - 1) * line..])
            };
            for col in 0..w {
                for (c, table) in huff.iter().enumerate() {
                    let i = col * nc + c;
                    let d = diff(&mut bits_in, table)?;
                    let pred: i32 = match (prev, col) {
                        (None, 0) => initial,
                        (None, _) => cur[i - nc] as i32,
                        (Some(p), 0) => p[i] as i32,
                        (Some(p), _) => {
                            let ra = cur[i - nc] as i32;
                            let rb = p[i] as i32;
                            let rc = p[i - nc] as i32;
                            match predictor {
                                1 => ra,
                                2 => rb,
                                3 => rc,
                                4 => ra + rb - rc,
                                5 => ra + ((rb - rc) >> 1),
                                6 => rb + ((ra - rc) >> 1),
                                _ => (ra + rb) >> 1,
                            }
                        }
                    };
                    cur[i] = ((pred + d) as u32 & mask) as u16;
                }
            }
            // Checked line by line: once the data has ended, the padding can
            // decode as valid samples for the rest of the frame, which is
            // work for nothing on a frame that is already an error.
            if bits_in.overran() {
                return Err(DocError::Decode(format!(
                    "lossless JPEG: the data ends before the frame does, at line {} of {h}",
                    row + 1
                )));
            }
        }
        if pt > 0 {
            for v in &mut out {
                *v <<= pt;
            }
        }
        Ok(Frame {
            width,
            height,
            components: nc as u8,
            bits,
            samples: out,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // ── A lossless JPEG encoder, just big enough to feed the decoder ────────

    /// A deterministic stream of numbers, so a test's "random" data is the
    /// same every run.
    pub(crate) struct Lcg(pub u64);

    impl Lcg {
        pub(crate) fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
    }

    /// Two Huffman tables covering every difference category 0–16, with
    /// different shapes so a scan that picks the wrong one decodes wrongly.
    const TABLES: [[u8; 16]; 2] = [
        [0, 1, 3, 3, 3, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [0, 0, 4, 4, 4, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ];

    /// The canonical codes a count list assigns to symbols 0, 1, 2, … in
    /// order: `(code, length)` per symbol.
    fn codes(counts: &[u8; 16]) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        let mut code = 0u32;
        for (i, &n) in counts.iter().enumerate() {
            for _ in 0..n {
                out.push((code, i as u32 + 1));
                code += 1;
            }
            code <<= 1;
        }
        out
    }

    struct BitWriter {
        out: Vec<u8>,
        acc: u32,
        n: u32,
    }

    impl BitWriter {
        fn put(&mut self, v: u32, k: u32) {
            for i in (0..k).rev() {
                self.acc = (self.acc << 1) | ((v >> i) & 1);
                self.n += 1;
                if self.n == 8 {
                    let b = self.acc as u8;
                    self.out.push(b);
                    if b == 0xFF {
                        self.out.push(0);
                    }
                    self.acc = 0;
                    self.n = 0;
                }
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.n > 0 {
                let k = 8 - self.n;
                self.put((1 << k) - 1, k);
            }
            self.out
        }
    }

    fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
        out.extend_from_slice(&[0xFF, marker]);
        out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(body);
    }

    /// A lossless JPEG of `samples` (`height` lines of `width × nc`
    /// interleaved samples), predictor 1, component `c` coded with table
    /// `c % 2`. `sampling` is every component's H/V byte — 0x11 for a CR2.
    pub(crate) fn encode(
        samples: &[u16],
        width: usize,
        height: usize,
        nc: usize,
        bits: u8,
        sampling: u8,
    ) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        let mut dht = Vec::new();
        for (slot, counts) in TABLES.iter().enumerate() {
            dht.push(slot as u8);
            dht.extend_from_slice(counts);
            let n: u8 = counts.iter().sum();
            dht.extend(0..n);
        }
        segment(&mut out, 0xC4, &dht);
        let mut sof = vec![bits];
        sof.extend_from_slice(&(height as u16).to_be_bytes());
        sof.extend_from_slice(&(width as u16).to_be_bytes());
        sof.push(nc as u8);
        for c in 0..nc {
            sof.extend_from_slice(&[c as u8 + 1, sampling, 0]);
        }
        segment(&mut out, 0xC3, &sof);
        let mut sos = vec![nc as u8];
        for c in 0..nc {
            sos.extend_from_slice(&[c as u8 + 1, ((c % 2) as u8) << 4]);
        }
        sos.extend_from_slice(&[1, 0, 0]);
        segment(&mut out, 0xDA, &sos);

        let tables = [codes(&TABLES[0]), codes(&TABLES[1])];
        let mut w = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        let line = width * nc;
        for row in 0..height {
            for col in 0..width {
                for c in 0..nc {
                    let i = row * line + col * nc + c;
                    let pred = match (row, col) {
                        (0, 0) => 1i32 << (bits - 1),
                        (_, 0) => samples[i - line] as i32,
                        _ => samples[i - nc] as i32,
                    };
                    // The difference modulo 2^16, as the signed number
                    // T.81 codes it.
                    let d = ((samples[i] as i32 - pred) as i16) as i32;
                    let (s, extra) = if d == -32768 {
                        (16u32, 0u32)
                    } else {
                        let s = 32 - d.unsigned_abs().leading_zeros();
                        let extra = if d >= 0 {
                            d as u32
                        } else {
                            (d + (1 << s) - 1) as u32
                        };
                        (s, extra)
                    };
                    let (code, len) = tables[c % 2][s as usize];
                    w.put(code, len);
                    if s > 0 && s < 16 {
                        w.put(extra, s);
                    }
                }
            }
        }
        out.extend_from_slice(&w.finish());
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    fn noise(n: usize, bits: u8, seed: u64) -> Vec<u16> {
        let mut rng = Lcg(seed);
        let top = (1u32 << bits) - 1;
        // Mostly smooth with occasional full-range jumps, so every
        // difference category gets exercised.
        let mut v = top / 2;
        (0..n)
            .map(|_| {
                let r = rng.next();
                v = if r.is_multiple_of(17) {
                    r % (top + 1)
                } else {
                    (v + r % 64).saturating_sub(32).min(top)
                };
                v as u16
            })
            .collect()
    }

    #[test]
    fn a_two_component_stream_round_trips() {
        let (w, h, nc) = (37, 23, 2);
        let samples = noise(w * h * nc, 14, 1);
        let frame =
            ljpeg::decode(&encode(&samples, w, h, nc, 14, 0x11), MAX_SAMPLES).expect("decode");
        assert_eq!(
            (frame.width, frame.height, frame.components, frame.bits),
            (37, 23, 2, 14)
        );
        assert_eq!(frame.samples, samples);
    }

    #[test]
    fn a_four_component_stream_round_trips() {
        let (w, h, nc) = (19, 31, 4);
        let samples = noise(w * h * nc, 12, 2);
        let frame =
            ljpeg::decode(&encode(&samples, w, h, nc, 12, 0x11), MAX_SAMPLES).expect("decode");
        assert_eq!(frame.components, 4);
        assert_eq!(frame.samples, samples);
    }

    /// 16-bit samples reach difference category 16 — the one with no extra
    /// bits — and wrap modulo 2^16, both of which a 14-bit CR2 never shows.
    #[test]
    fn sixteen_bit_samples_reach_category_sixteen() {
        let samples: Vec<u16> = vec![0, 32768, 0, 65535, 1, 65534, 32768, 0];
        let frame =
            ljpeg::decode(&encode(&samples, 4, 1, 2, 16, 0x11), MAX_SAMPLES).expect("decode");
        assert_eq!(frame.samples, samples);
    }

    /// Canon's slices: the sensor written as vertical strips, each top to
    /// bottom. Encoded that way and cut back, it is the raster again.
    #[test]
    fn canon_slices_reassemble_into_raster_order() {
        let (raw_w, raw_h) = (40usize, 6usize);
        let raster: Vec<u16> = (0..raw_w * raw_h).map(|i| i as u16).collect();
        let tag = [2u16, 16, 8];
        // The stream: strip 0 (cols 0..16) row by row, strip 1, then the last.
        let mut stream = Vec::new();
        for (left, w) in [(0usize, 16usize), (16, 16), (32, 8)] {
            for row in 0..raw_h {
                stream.extend_from_slice(&raster[row * raw_w + left..][..w]);
            }
        }
        // The JPEG frame is 2 components × 20 wide × 6 lines: the same
        // number of samples, in a shape that has nothing to do with the
        // strips.
        let jpeg = encode(&stream, 20, 6, 2, 14, 0x11);
        let frame = ljpeg::decode(&jpeg, MAX_SAMPLES).expect("decode");
        let raw = unslice(&frame.samples, raw_w, raw_h, Some(&tag)).expect("unslice");
        assert_eq!(raw, raster);

        // Widths that do not add up to the sensor are refused.
        assert!(unslice(&frame.samples, raw_w, raw_h, Some(&[2, 16, 9])).is_err());
        assert!(unslice(&frame.samples, raw_w, raw_h, Some(&[u16::MAX, u16::MAX, 8])).is_err());
    }

    #[test]
    fn a_truncated_stream_is_an_error() {
        let samples = noise(64 * 32 * 2, 14, 3);
        let jpeg = encode(&samples, 64, 32, 2, 14, 0x11);
        for cut in [0, 1, 2, 10, 40, jpeg.len() / 2, jpeg.len() - 40] {
            assert!(
                ljpeg::decode(&jpeg[..cut], MAX_SAMPLES).is_err(),
                "cut at {cut}"
            );
        }
        // The whole stream minus its EOI still decodes: the marker is not
        // data.
        assert!(ljpeg::decode(&jpeg[..jpeg.len() - 2], MAX_SAMPLES).is_ok());
    }

    #[test]
    fn garbage_is_an_error_and_never_a_panic() {
        let mut rng = Lcg(4);
        for len in [0usize, 3, 100, 5000] {
            let junk: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            assert!(ljpeg::decode(&junk, MAX_SAMPLES).is_err());
        }
        // A real header over entropy data whose last third is garbage:
        // decoded or refused, but never a panic. Here it is refused, and for
        // the reason garbage usually is: neither test table assigns the codes
        // that start with a run of ones, and these random bits reach one.
        let samples = noise(16 * 16 * 2, 14, 5);
        let mut jpeg = encode(&samples, 16, 16, 2, 14, 0x11);
        let header = jpeg.len() - 2 - (jpeg.len() / 3);
        for b in &mut jpeg[header..] {
            *b = rng.next() as u8;
        }
        let err = ljpeg::decode(&jpeg, MAX_SAMPLES).err().expect("refused");
        assert!(
            err.to_string().contains("not in the Huffman table"),
            "{err}"
        );
        // Every byte flipped in turn, header included.
        let clean = encode(&noise(8 * 8 * 2, 14, 6), 8, 8, 2, 14, 0x11);
        for i in 0..clean.len() {
            let mut bad = clean.clone();
            bad[i] ^= 0xA5;
            let _ = ljpeg::decode(&bad, MAX_SAMPLES);
        }
    }

    /// A frame header claiming far more samples than the data could hold is
    /// refused before anything is allocated for it: past the sample limit
    /// for its size alone, and under it for having fewer bits of data than
    /// samples.
    #[test]
    fn a_frame_larger_than_its_data_is_refused() {
        // SOF3's height and width follow its length and precision.
        let with_size = |jpeg: &[u8], height: u16, width: u16| -> Vec<u8> {
            let mut jpeg = jpeg.to_vec();
            let sof = jpeg
                .windows(2)
                .position(|w| w == [0xFF, 0xC3])
                .expect("sof");
            jpeg[sof + 5..sof + 7].copy_from_slice(&height.to_be_bytes());
            jpeg[sof + 7..sof + 9].copy_from_slice(&width.to_be_bytes());
            jpeg
        };
        let refusal = |jpeg: &[u8], max: usize| -> String {
            ljpeg::decode(jpeg, max).err().expect("refused").to_string()
        };

        // 65535 × 65535 × 2: past the limit.
        let jpeg = encode(&noise(8 * 8 * 2, 14, 7), 8, 8, 2, 14, 0x11);
        let why = refusal(&with_size(&jpeg, 0xFFFF, 0xFFFF), MAX_SAMPLES);
        assert!(why.contains("larger than any sensor"), "{why}");

        // 64 samples against a limit of 63.
        let small = encode(&noise(64, 14, 8), 8, 4, 2, 14, 0x11);
        let why = refusal(&small, 63);
        assert!(why.contains("larger than any sensor"), "{why}");

        // 4096 × 4096 × 2 is half the limit, but the stream under it
        // was coded for 64 samples: far less than a bit per sample.
        let why = refusal(&with_size(&small, 4096, 4096), MAX_SAMPLES);
        assert!(why.contains("larger than its data"), "{why}");
    }

    #[test]
    fn a_lossy_frame_is_not_lossless() {
        let mut jpeg = encode(&noise(16, 14, 9), 4, 2, 2, 14, 0x11);
        let sof = jpeg
            .windows(2)
            .position(|w| w == [0xFF, 0xC3])
            .expect("sof");
        jpeg[sof + 1] = 0xC0;
        assert!(matches!(
            ljpeg::decode(&jpeg, MAX_SAMPLES),
            Err(DocError::Decode(_))
        ));
    }

    #[test]
    fn subsampled_components_are_an_sraw_and_refused() {
        let jpeg = encode(&noise(16, 14, 10), 4, 2, 2, 14, 0x21);
        let err = ljpeg::decode(&jpeg, MAX_SAMPLES).err().expect("refused");
        assert!(matches!(err, DocError::Refused(_)), "{err:?}");
        assert!(err.to_string().contains("sRAW"), "{err}");
    }

    /// Everything a lossless JPEG has before its entropy-coded data — SOI,
    /// one Huffman table in slot 0, an SOF3 of `nc` components, and an SOS
    /// coding every component with that table — written out field by field.
    #[allow(clippy::too_many_arguments)]
    fn header(
        counts: &[u8; 16],
        symbols: &[u8],
        bits: u8,
        width: u16,
        height: u16,
        nc: u8,
        predictor: u8,
        pt: u8,
    ) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        let mut dht = vec![0x00];
        dht.extend_from_slice(counts);
        dht.extend_from_slice(symbols);
        segment(&mut out, 0xC4, &dht);
        let mut sof = vec![bits];
        sof.extend_from_slice(&height.to_be_bytes());
        sof.extend_from_slice(&width.to_be_bytes());
        sof.push(nc);
        for c in 0..nc {
            sof.extend_from_slice(&[c + 1, 0x11, 0]);
        }
        segment(&mut out, 0xC3, &sof);
        let mut sos = vec![nc];
        for c in 0..nc {
            sos.extend_from_slice(&[c + 1, 0x00]);
        }
        sos.extend_from_slice(&[predictor, 0, pt]);
        segment(&mut out, 0xDA, &sos);
        out
    }

    /// One code per difference category 0–6, all three bits long: the
    /// canonical assignment gives category `s` the code `s`, which is what
    /// makes a stream from this table easy to write out by hand.
    const THREE_BIT: [u8; 16] = [0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    const THREE_BIT_SYMBOLS: [u8; 7] = [0, 1, 2, 3, 4, 5, 6];

    /// The entropy-coded data for a list of differences (each within ±63)
    /// under [`THREE_BIT`], as T.81 F.1.2.1 codes them: the category's code,
    /// then the low `s` bits of the difference, less one when it is negative.
    fn coded(diffs: &[i32]) -> Vec<u8> {
        let mut w = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        for &d in diffs {
            let s = 32 - d.unsigned_abs().leading_zeros();
            assert!(s <= 6, "{d} is outside the table");
            w.put(s, 3);
            if s > 0 {
                let extra = if d >= 0 { d } else { d + (1 << s) - 1 };
                w.put(extra as u32, s);
            }
        }
        w.finish()
    }

    /// Predictor 1 against bytes assembled by hand: a 4 × 2 frame of 8-bit
    /// samples, one component, the [`THREE_BIT`] table.
    ///
    /// The samples are 130 127 127 140 / 125 126 100 99. The first is
    /// predicted by 2^(P − 1) = 128; the rest of the first line by the sample
    /// to the left, the first of the second line by the one above, and the
    /// rest of it by the left again (predictor 1). That makes the
    /// differences +2 −3 0 +13 / −5 +1 −26 −1, in categories 2 2 0 4 / 3 1 5
    /// 1, coded
    ///
    /// ```text
    /// 010 10 · 010 00 · 000 · 100 1101 · 011 010 · 001 1 · 101 00101 · 001 0
    /// ```
    ///
    /// — 42 bits, padded with ones to six bytes.
    #[test]
    fn predictor_one_decodes_a_hand_assembled_frame() {
        #[rustfmt::skip]
        let jpeg = [
            0xFF, 0xD8,
            // DHT: length 26, class 0 slot 0, seven codes of length 3, symbols 0–6.
            0xFF, 0xC4, 0x00, 0x1A, 0x00,
            0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 1, 2, 3, 4, 5, 6,
            // SOF3: length 11, 8 bits, 2 lines of 4, one component sampled 1 × 1.
            0xFF, 0xC3, 0x00, 0x0B, 8, 0x00, 0x02, 0x00, 0x04, 1, 1, 0x11, 0,
            // SOS: length 8, one component on table 0, predictor 1, Se 0, Pt 0.
            0xFF, 0xDA, 0x00, 0x08, 1, 1, 0x00, 1, 0, 0,
            0x52, 0x04, 0xD6, 0x8E, 0x94, 0xBF,
            0xFF, 0xD9,
        ];
        let frame = ljpeg::decode(&jpeg, MAX_SAMPLES).expect("decode");
        assert_eq!(
            (frame.width, frame.height, frame.components, frame.bits),
            (4, 2, 1, 8)
        );
        assert_eq!(frame.samples, [130, 127, 127, 140, 125, 126, 100, 99]);
    }

    /// The differences the predictor tests below code: a 3 × 3 frame, one
    /// component, 8 bits.
    const DIFFS_3X3: [i32; 9] = [2, 3, -1, 5, -4, 10, -6, 1, 0];

    /// Predictor 2 is the sample above (T.81 Table H.1, Px = Rb). The first
    /// line is still predicted from the left and each line's first sample
    /// from above, whatever the predictor:
    ///
    /// ```text
    /// 128+2=130  130+3=133  133−1=132
    /// 130+5=135  133−4=129  132+10=142
    /// 135−6=129  129+1=130  142+0=142
    /// ```
    #[test]
    fn predictor_two_is_the_sample_above() {
        let mut jpeg = header(&THREE_BIT, &THREE_BIT_SYMBOLS, 8, 3, 3, 1, 2, 0);
        jpeg.extend_from_slice(&coded(&DIFFS_3X3));
        let frame = ljpeg::decode(&jpeg, MAX_SAMPLES).expect("decode");
        assert_eq!(frame.samples, [130, 133, 132, 135, 129, 142, 129, 130, 142]);
    }

    /// Predictor 7 is the mean of left and above, rounded down
    /// (Px = (Ra + Rb) / 2); the last two predictions here have odd sums:
    ///
    /// ```text
    /// 130                 133                 132
    /// 135                 (135+133)/2=134−4   (130+132)/2=131+10
    ///                     =130                =141
    /// 129                 (129+130)/2=129+1   (130+141)/2=135+0
    ///                     =130                =135
    /// ```
    #[test]
    fn predictor_seven_is_the_mean_of_left_and_above() {
        let mut jpeg = header(&THREE_BIT, &THREE_BIT_SYMBOLS, 8, 3, 3, 1, 7, 0);
        jpeg.extend_from_slice(&coded(&DIFFS_3X3));
        let frame = ljpeg::decode(&jpeg, MAX_SAMPLES).expect("decode");
        assert_eq!(frame.samples, [130, 133, 132, 135, 130, 141, 129, 130, 135]);
    }

    /// A point transform of 2 on 8-bit samples: the samples
    /// are coded at 6 bits, so the first is predicted by 2^(8 − 2 − 1) = 32,
    /// and every decoded sample is shifted back up by 2. Predictor 1, 3 × 2:
    ///
    /// ```text
    /// 32+3=35   35−2=33   33+7=40     → 140 132 160
    /// 35−5=30   30+1=31   31+20=51    → 120 124 204
    /// ```
    #[test]
    fn a_point_transform_shifts_the_samples_back_up() {
        let mut jpeg = header(&THREE_BIT, &THREE_BIT_SYMBOLS, 8, 3, 2, 1, 1, 2);
        jpeg.extend_from_slice(&coded(&[3, -2, 7, -5, 1, 20]));
        let frame = ljpeg::decode(&jpeg, MAX_SAMPLES).expect("decode");
        assert_eq!(frame.bits, 8);
        assert_eq!(frame.samples, [140, 132, 160, 120, 124, 204]);
    }

    /// A single code, one bit long, for a difference of zero: a stream of
    /// zero bits — which is what the decoder reads past the end of the data
    /// — decodes under it as one valid sample per bit.
    const ONE_BIT: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    /// A frame 8192 samples past [`MAX_SAMPLES`] is refused for its size
    /// before its data is looked at; one exactly at the limit gets past that
    /// check, and here is refused for having no data instead.
    #[test]
    fn a_frame_past_the_sample_limit_is_refused() {
        let over = header(&ONE_BIT, &[0], 14, 8193, 4096, 2, 1, 0);
        assert_eq!(8193 * 4096 * 2, MAX_SAMPLES + 8192);
        let err = ljpeg::decode(&over, MAX_SAMPLES).err().expect("refused");
        assert!(err.to_string().contains("larger than any sensor"), "{err}");

        let at = header(&ONE_BIT, &[0], 14, 8192, 4096, 2, 1, 0);
        let err = ljpeg::decode(&at, MAX_SAMPLES).err().expect("refused");
        assert!(err.to_string().contains("larger than its data"), "{err}");
    }

    /// The sensor's sides are capped after the frame is reshaped, so a frame
    /// within the sample limit but taller than any sensor is still refused.
    #[test]
    fn a_sensor_taller_than_any_camera_is_refused() {
        assert_eq!(sensor_shape(2972, 3950, 2).ok(), Some((5944, 3950)));
        // A wide frame folds into twice the rows.
        assert_eq!(sensor_shape(8192, 1000, 2).ok(), Some((8192, 2000)));
        assert_eq!(sensor_shape(8, 16384, 2).ok(), Some((16, 16384)));
        assert!(sensor_shape(8, 16385, 2).is_err());
        assert!(sensor_shape(40000, 9000, 4).is_err());
    }

    /// Entropy-coded data that ends at once — an EOI straight after the scan
    /// header, then filler enough to pass the "every sample costs a bit"
    /// check — on a frame at the sample limit, with a 1-bit code for a zero
    /// difference, so the padding past the end decodes as valid samples
    /// for as long as the frame asks. It is refused at the end of the first
    /// line, which the error names, rather than after 67 M samples of
    /// padding.
    #[test]
    fn data_that_ends_at_once_is_refused_at_the_first_line() {
        let mut jpeg = header(&ONE_BIT, &[0], 14, 8192, 4096, 2, 1, 0);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg.resize(jpeg.len() + MAX_SAMPLES / 8, 0);
        let err = ljpeg::decode(&jpeg, MAX_SAMPLES).err().expect("refused");
        assert!(
            err.to_string()
                .contains("ends before the frame does, at line 1 of 4096"),
            "{err}"
        );
    }

    /// A strip that redefines its Huffman tables tens of thousands of times
    /// still decodes, and with the last definition of each slot: the decoys
    /// before it have the two tables swapped, which would decode every
    /// sample wrongly.
    #[test]
    fn the_last_of_many_huffman_definitions_is_used() {
        let (w, h, nc) = (16, 8, 2);
        let samples = noise(w * h * nc, 14, 12);
        let jpeg = encode(&samples, w, h, nc, 14, 0x11);
        let mut decoy = Vec::new();
        for (slot, counts) in [(0u8, &TABLES[1]), (1, &TABLES[0])] {
            decoy.push(slot);
            decoy.extend_from_slice(counts);
            let n: u8 = counts.iter().sum();
            decoy.extend(0..n);
        }
        let mut seg = Vec::new();
        segment(&mut seg, 0xC4, &decoy);
        let mut many = jpeg[..2].to_vec();
        for _ in 0..20_000 {
            many.extend_from_slice(&seg);
        }
        many.extend_from_slice(&jpeg[2..]);
        let frame = ljpeg::decode(&many, MAX_SAMPLES).expect("decode");
        assert_eq!(frame.samples, samples);
    }

    // ── A whole CR2, written by the test ────────────────────────────────────

    /// The parts of a synthetic CR2 a test might want to change.
    pub(crate) struct Spec {
        pub model_id: u32,
        pub model: &'static str,
        pub make: &'static str,
        pub sampling: u8,
    }

    impl Default for Spec {
        fn default() -> Spec {
            Spec {
                model_id: 0x8000_0287,
                model: "Canon EOS 60D",
                make: "Canon",
                sampling: 0x11,
            }
        }
    }

    pub(crate) const RAW_W: usize = 64;
    pub(crate) const RAW_H: usize = 24;
    /// SensorInfo's picture: left, top, right, bottom, inclusive.
    pub(crate) const PICTURE: [u16; 4] = [24, 2, 59, 21];
    pub(crate) const BLACK: u16 = 2048;
    pub(crate) const WHITE: u16 = 13500;

    /// The sensor the synthetic CR2 carries: black in the masked border,
    /// and in the picture a photosite value that encodes its own colour
    /// (R 3000, G 6000, B 9000 above black) plus a small ramp.
    pub(crate) fn sensor() -> Vec<u16> {
        let mut raw = vec![BLACK; RAW_W * RAW_H];
        let [l, t, r, b] = PICTURE.map(|v| v as usize);
        for row in t..=b {
            for col in l..=r {
                let c = GBRG[(row & 1) * 2 + (col & 1)];
                raw[row * RAW_W + col] = BLACK + 3000 * (c as u16 + 1) + (col - l) as u16;
            }
        }
        raw
    }

    /// A little-endian TIFF directory with its out-of-line values placed at
    /// `at + directory size`, returning the bytes to append at `at`.
    fn directory(at: usize, entries: &[(u16, u16, u32, Vec<u8>)], next: u32) -> Vec<u8> {
        let mut head = Vec::new();
        let mut tail = Vec::new();
        let tail_at = at + 2 + entries.len() * 12 + 4;
        head.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in entries {
            head.extend_from_slice(&tag.to_le_bytes());
            head.extend_from_slice(&kind.to_le_bytes());
            head.extend_from_slice(&count.to_le_bytes());
            if value.len() <= 4 {
                let mut v = value.clone();
                v.resize(4, 0);
                head.extend_from_slice(&v);
            } else {
                head.extend_from_slice(&((tail_at + tail.len()) as u32).to_le_bytes());
                tail.extend_from_slice(value);
                if tail.len() % 2 == 1 {
                    tail.push(0);
                }
            }
        }
        head.extend_from_slice(&next.to_le_bytes());
        head.extend_from_slice(&tail);
        head
    }

    fn shorts(v: &[u16]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn ascii(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }

    /// A CR2 the way Canon lays one out: header, IFD0 → EXIF → maker note,
    /// and the raw IFD the header points at, with the sensor in three
    /// slices.
    pub(crate) fn cr2_file(spec: &Spec) -> Vec<u8> {
        let raster = sensor();
        let slices = [2u16, 24, 16];
        let mut stream = Vec::new();
        for (left, w) in [(0usize, 24usize), (24, 24), (48, 16)] {
            for row in 0..RAW_H {
                stream.extend_from_slice(&raster[row * RAW_W + left..][..w]);
            }
        }
        let jpeg = encode(&stream, RAW_W / 2, RAW_H, 2, 14, spec.sampling);

        let mut colour = vec![0u16; 1346];
        colour[0] = 9;
        colour[0x3f..0x43].copy_from_slice(&[2000, 1024, 1024, 1500]);
        colour[0x2cf..0x2d3].copy_from_slice(&[BLACK - 1, BLACK, BLACK, BLACK + 1]);
        colour[0x2d3..0x2d5].copy_from_slice(&[WHITE - 500, WHITE]);
        let mut sensor_info = vec![0u16; 17];
        sensor_info[0] = 34;
        sensor_info[1] = RAW_W as u16;
        sensor_info[2] = RAW_H as u16;
        sensor_info[5..9].copy_from_slice(&PICTURE);

        let mut out = Vec::new();
        out.extend_from_slice(b"II*\0");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(b"CR\x02\x00");
        out.extend_from_slice(&0u32.to_le_bytes()); // raw IFD, patched below

        // The maker note and EXIF IFD go first so IFD0 can point at them.
        let note_at = out.len();
        let note = directory(
            note_at,
            &[
                (0x0010, 4, 1, spec.model_id.to_le_bytes().to_vec()),
                (0x00E0, 3, 17, shorts(&sensor_info)),
                (0x4001, 3, colour.len() as u32, shorts(&colour)),
            ],
            0,
        );
        out.extend_from_slice(&note);
        let exif_at = out.len();
        // The maker note's value is the note itself, already in the file, so
        // its entry carries the note's offset directly.
        let exif = directory(
            exif_at,
            &[
                (0x8827, 3, 1, 400u16.to_le_bytes().to_vec()),
                (
                    0x927C,
                    7,
                    note.len() as u32,
                    (note_at as u32).to_le_bytes().to_vec(),
                ),
            ],
            0,
        );
        out.extend_from_slice(&exif);
        let ifd0_at = out.len();
        let ifd0 = directory(
            ifd0_at,
            &[
                (0x010F, 2, spec.make.len() as u32 + 1, ascii(spec.make)),
                (0x0110, 2, spec.model.len() as u32 + 1, ascii(spec.model)),
                (0x0112, 3, 1, 8u16.to_le_bytes().to_vec()),
                (0x8769, 4, 1, (exif_at as u32).to_le_bytes().to_vec()),
            ],
            0,
        );
        out.extend_from_slice(&ifd0);
        let strip_at = out.len();
        out.extend_from_slice(&jpeg);
        if out.len() % 2 == 1 {
            out.push(0);
        }
        let raw_at = out.len();
        let raw_ifd = directory(
            raw_at,
            &[
                (0x0103, 3, 1, 6u16.to_le_bytes().to_vec()),
                (0x0111, 4, 1, (strip_at as u32).to_le_bytes().to_vec()),
                (0x0117, 4, 1, (jpeg.len() as u32).to_le_bytes().to_vec()),
                (0xC640, 3, 3, shorts(&slices)),
            ],
            0,
        );
        out.extend_from_slice(&raw_ifd);
        out[4..8].copy_from_slice(&(ifd0_at as u32).to_le_bytes());
        out[12..16].copy_from_slice(&(raw_at as u32).to_le_bytes());
        out
    }

    #[test]
    fn a_synthetic_cr2_parses_into_its_sensor_and_levels() {
        let cr2 = parse(&cr2_file(&Spec::default())).expect("parse");
        assert_eq!(
            (cr2.raw_width, cr2.raw_height),
            (RAW_W as u32, RAW_H as u32)
        );
        assert_eq!(cr2.raw, sensor(), "the slices are reassembled");
        assert_eq!(
            cr2.active,
            Area {
                left: 24,
                top: 2,
                width: 36,
                height: 20
            }
        );
        assert_eq!(
            cr2.black, [BLACK as f32; 4],
            "the masked columns are pure black"
        );
        // Written R, G1, G2, B; read back in the 60D's green-blue-first
        // order, where the first green is the one in blue's row (G2).
        assert_eq!(
            cr2.black_makernote,
            Some([BLACK, BLACK + 1, BLACK - 1, BLACK])
        );
        assert_eq!(cr2.white, WHITE, "the specular white level");
        assert_eq!(cr2.white_makernote, Some((WHITE - 500, WHITE)));
        assert_eq!(cr2.wb_as_shot, [2000.0 / 1024.0, 1.0, 1500.0 / 1024.0]);
        assert_eq!(cr2.color_data, (1346, 9));
        assert_eq!(cr2.model, "Canon EOS 60D");
        assert_eq!(cr2.body.name, "EOS 60D");
        assert_eq!(cr2.cfa, GBRG);
        assert_eq!(cr2.orientation, Orientation::Rotate270);
        assert_eq!(cr2.bits, 14);
        assert_eq!(cr2.iso, Some(400));
        assert_eq!(cr2.black_sigma, [0.0; 4], "a mask with no noise in it");
    }

    #[test]
    fn the_60da_is_told_from_the_60d_by_name() {
        assert_eq!(
            find_body(0x8000_0287, "Canon EOS 60D").map(|b| b.name),
            Some("EOS 60D")
        );
        assert_eq!(
            find_body(0x8000_0287, "Canon EOS 60Da").map(|b| b.name),
            Some("EOS 60Da")
        );
        assert_eq!(
            find_body(0x8000_0175, "Canon EOS 20D").map(|b| b.name),
            Some("EOS 20D")
        );
        assert_eq!(
            find_body(0x8000_0175, "Canon EOS 20Da").map(|b| b.name),
            Some("EOS 20Da")
        );
        assert_eq!(
            find_body(0x8000_0286, "Canon EOS REBEL T3i").map(|b| b.name),
            Some("EOS 600D")
        );
        assert!(
            find_body(0x8000_0424, "Canon EOS R").is_none(),
            "a CR3 body"
        );
    }

    #[test]
    fn what_cannot_be_developed_is_refused_in_a_sentence() {
        let refused = |bytes: &[u8]| match parse(bytes) {
            Err(DocError::Refused(why)) => why,
            Err(other) => panic!("not a refusal: {other:?}"),
            Ok(_) => panic!("parsed"),
        };
        let why = refused(&cr2_file(&Spec {
            model_id: 0x8000_9999,
            model: "Canon EOS Future",
            ..Spec::default()
        }));
        assert!(
            why.contains("EOS Future") && why.contains("preview"),
            "{why}"
        );

        let why = refused(&cr2_file(&Spec {
            sampling: 0x21,
            ..Spec::default()
        }));
        assert!(why.contains("sRAW"), "{why}");

        let why = refused(&cr2_file(&Spec {
            make: "NIKON CORPORATION",
            ..Spec::default()
        }));
        assert!(why.contains("not a Canon"), "{why}");

        let mut cr3 = vec![0, 0, 0, 24];
        cr3.extend_from_slice(b"ftypcrx ");
        cr3.resize(64, 0);
        assert!(refused(&cr3).contains("CR3"));

        // A TIFF-shaped raw from another maker — no `CR` at byte 8.
        let mut nef = cr2_file(&Spec::default());
        nef[8..10].copy_from_slice(b"\0\0");
        assert!(refused(&nef).contains("not a Canon CR2"));
    }

    /// Only a regular file is read: a folder or a device named like a CR2 is
    /// refused before it is opened, where `/dev/zero` would otherwise be read
    /// until memory ran out.
    #[test]
    fn only_a_regular_file_is_read() {
        let not_regular = |path: &Path| match read(path) {
            Err(DocError::Refused(why)) => assert!(why.contains("not a regular file"), "{why}"),
            Err(other) => panic!("not a refusal: {other:?}"),
            Ok(_) => panic!("read {}", path.display()),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("folder.CR2");
        std::fs::create_dir(&folder).expect("mkdir");
        not_regular(&folder);
        #[cfg(unix)]
        not_regular(Path::new("/dev/zero"));

        let file = dir.path().join("shot.CR2");
        std::fs::write(&file, cr2_file(&Spec::default())).expect("write");
        assert_eq!(read(&file).expect("read").raw, sensor());
    }

    /// Every prefix of a CR2, and the CR2 with every few bytes corrupted:
    /// each is an answer — almost always an `Err` — and never a panic.
    #[test]
    fn a_damaged_cr2_is_an_error_never_a_panic() {
        let clean = cr2_file(&Spec::default());
        for cut in (0..clean.len()).step_by(7) {
            assert!(parse(&clean[..cut]).is_err(), "cut at {cut}");
        }
        let mut rng = Lcg(11);
        for i in (0..clean.len()).step_by(3) {
            let mut bad = clean.clone();
            bad[i] = rng.next() as u8;
            let _ = parse(&bad);
        }
        // Offsets at the top of the address space.
        let mut huge = clean.clone();
        huge[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse(&huge).is_err());
        huge[4..8].copy_from_slice(&(u32::MAX - 1).to_le_bytes());
        assert!(parse(&huge).is_err());
    }

    #[test]
    fn every_colour_data_layout_reads_its_white_balance() {
        // (length, revision, as-shot at, black at, white at)
        type Layout = (usize, i16, usize, Option<usize>, Option<usize>);
        let layouts: &[Layout] = &[
            (582, 0, 0x19, None, None),
            (653, 0, 0x22, None, None),
            (796, 1, 0x3f, Some(0xc4), None),
            (692, 3, 0x3f, None, None),
            (1227, 5, 0x3f, Some(0x2b4), Some(0x2b8)),
            (1250, 6, 0x3f, Some(0x2cb), Some(0x2cf)),
            (1346, 9, 0x3f, Some(0x2cf), Some(0x2d3)),
            (5120, -4, 0x47, Some(0x14d), Some(0x569)),
            (5120, -3, 0x47, Some(0x108), None),
            (1273, 10, 0x3f, Some(0x1df), Some(0x1e3)),
            (1313, 10, 0x3f, Some(0x1f8), Some(0x1fc)),
            (1506, 11, 0x3f, Some(0x2d8), Some(0x2dc)),
            (1353, 14, 0x3f, Some(0x22c), Some(0x230)),
            (1602, 15, 0x3f, Some(0x30a), Some(0x30e)),
        ];
        for &(len, version, wb_at, black_at, white_at) in layouts {
            let mut cd = vec![0u16; len];
            cd[0] = version as u16;
            cd[wb_at..wb_at + 4].copy_from_slice(&[2048, 1024, 1024, 1536]);
            if let Some(at) = black_at {
                cd[at..at + 4].copy_from_slice(&[511, 512, 513, 514]);
            }
            if let Some(at) = white_at {
                cd[at..at + 2].copy_from_slice(&[15000, 16000]);
            }
            let read = color_data(&cd).unwrap_or_else(|e| panic!("{len}/{version}: {e}"));
            assert_eq!(read.wb, [2.0, 1.0, 1.5], "{len}/{version}");
            assert_eq!(
                read.black,
                black_at.map(|_| [511, 512, 513, 514]),
                "{len}/{version}"
            );
            assert_eq!(
                read.white,
                white_at.map(|_| (15000, 16000)),
                "{len}/{version}"
            );
        }
        // A CR3 body's block, and a length nobody writes.
        assert!(matches!(
            color_data(&vec![0u16; 1820]),
            Err(DocError::Refused(_))
        ));
        assert!(color_data(&[1, 2, 3]).is_err());
    }

    // ── Real files (`DLV_RAW_DIR`) ──────────────────────────────────────────

    /// The CR2s in `DLV_RAW_DIR`, sorted. Real camera files never live in
    /// this repository; these tests are `#[ignore]` and read them from
    /// wherever the person running them keeps theirs.
    pub(crate) fn real_files() -> Vec<std::path::PathBuf> {
        let dir =
            std::env::var_os("DLV_RAW_DIR").expect("set DLV_RAW_DIR to a directory of CR2 files");
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .expect("read DLV_RAW_DIR")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("cr2"))
            })
            .collect();
        files.sort();
        files
    }

    /// `exiftool -s3` of one tag, split into numbers.
    fn exiftool(path: &Path, tag: &str) -> Vec<f64> {
        let out = std::process::Command::new("exiftool")
            .args(["-s3", "-n", &format!("-{tag}")])
            .arg(path)
            .output()
            .expect("run exiftool");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect()
    }

    /// The maker note as this module reads it, against ExifTool's reading of
    /// the same file, on every tenth file.
    #[test]
    #[ignore = "needs DLV_RAW_DIR and exiftool"]
    fn the_maker_note_reads_as_exiftool_reads_it() {
        for path in real_files().iter().step_by(10) {
            let cr2 = read(path).expect("read");
            let rggb = exiftool(path, "WB_RGGBLevelsAsShot");
            let g = (rggb[1] + rggb[2]) / 2.0;
            let wb = [rggb[0] / g, 1.0, rggb[3] / g];
            for k in 0..3 {
                assert!(
                    (cr2.wb_as_shot[k] as f64 - wb[k]).abs() < 1e-6,
                    "{}",
                    path.display()
                );
            }
            let black = exiftool(path, "PerChannelBlackLevel");
            let mn = cr2.black_makernote.expect("60D states its black");
            // exiftool gives R G1 G2 B; ours is in CFA order.
            assert_eq!(
                rggb_to_cfa(
                    black
                        .iter()
                        .map(|&v| v as u16)
                        .collect::<Vec<_>>()
                        .try_into()
                        .expect("4"),
                    cr2.cfa
                ),
                mn
            );
            let normal = exiftool(path, "NormalWhiteLevel")[0] as u16;
            let specular = exiftool(path, "SpecularWhiteLevel")[0] as u16;
            assert_eq!(cr2.white_makernote, Some((normal, specular)));
            assert_eq!(cr2.white, specular);
            let iso = exiftool(path, "ExifIFD:ISO")[0] as u32;
            assert_eq!(cr2.iso, Some(iso), "{}", path.display());
            // The raw IFD's own statement of the pattern, which this module
            // does not read: 3 is ExifTool's "[Green,Blue][Red,Green]".
            let pattern = exiftool(path, "CR2CFAPattern");
            let left = exiftool(path, "SensorLeftBorder")[0] as u32;
            let top = exiftool(path, "SensorTopBorder")[0] as u32;
            assert_eq!((cr2.active.left, cr2.active.top), (left, top));
            if pattern.first() == Some(&3.0) && left.is_multiple_of(2) && top.is_multiple_of(2) {
                assert_eq!(cr2.cfa, GBRG, "{}", path.display());
            }
            println!(
                "{}: wb {:.4?} black(mask) {:.2?} black(note, cfa order) {:?} white {:?} active {:?}",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                cr2.wb_as_shot,
                cr2.black,
                mn,
                cr2.white_makernote,
                cr2.active
            );
        }
    }

    /// Where `read`'s time goes on one real file: the file, the lossless
    /// JPEG, and everything else (the slices and the masked black).
    #[test]
    #[ignore = "needs DLV_RAW_DIR; run with --release"]
    fn read_timings() {
        let path = &real_files()[0];
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let bytes = std::fs::read(path).expect("read");
            let file = t.elapsed();
            let tiff = Tiff::new(&bytes).expect("tiff");
            let raw_ifd = tiff.ifd(tiff.raw_ifd).expect("raw ifd");
            let at = tiff.uint(&raw_ifd, tag::STRIP_OFFSETS).expect("strip");
            let len = tiff
                .uint(&raw_ifd, tag::STRIP_BYTE_COUNTS)
                .expect("strip length");
            let strip = slice(&bytes, at, len).expect("strip bytes");
            let t = std::time::Instant::now();
            let frame = ljpeg::decode(strip, MAX_SAMPLES).expect("ljpeg");
            let jpeg = t.elapsed();
            let t = std::time::Instant::now();
            let cr2 = parse(&bytes).expect("parse");
            let all = t.elapsed();
            println!(
                "file read {file:?} · lossless JPEG {jpeg:?} ({}×{}×{} at {} bits, {} bytes) · whole parse {all:?} ({}×{})",
                frame.width,
                frame.height,
                frame.components,
                frame.bits,
                strip.len(),
                cr2.raw_width,
                cr2.raw_height
            );
        }
    }
}
