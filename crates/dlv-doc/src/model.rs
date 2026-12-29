//! 3D models, the 3D-printing set (§6 M11): STL, OBJ, PLY and 3MF.
//!
//! **Geometry only.** §6 M11 settles it: no materials, no textures, no scene
//! graph — a mesh is a list of triangles and the shader makes it look like an
//! object. What this module produces is therefore always the same thing however
//! it was spelled on disk: an indexed [`Mesh`] with deduplicated vertices and a
//! normal per vertex, in **millimeters**.
//!
//! **Millimeters is a decision, not a reading.** STL, OBJ and PLY are unitless
//! — the numbers in them are whatever the tool that wrote them meant — and the
//! printing world reads them as mm, which is why a 20 mm calibration cube is
//! "20" in every slicer on the machine. 3MF is the one format that *says*, in
//! its `<model unit="…">` attribute, and it is honored. [`Units`] carries
//! which of the two happened so the info panel can say so rather than let a
//! number stand there unqualified.
//!
//! **Every parser is a whole-file read.** These are files a person is looking
//! at, so they are small by construction; a mesh streamed in would buy nothing
//! and cost the dedup pass its random access.

use std::collections::HashMap;
use std::path::Path;

use crate::{DocError, Result};

/// Filament densities, g/cm³ (§6 M11). The two anyone prints in.
pub const PLA_DENSITY: f64 = 1.24;
pub const PETG_DENSITY: f64 = 1.27;

/// The largest model file read into memory. A printable part is megabytes;
/// past this the file is refused before any of it is read.
const MAX_FILE: u64 = 1 << 30;

/// The most triangles one model may produce. A dense scan is a few million;
/// a file asking for more is refused rather than allowed to fill memory.
pub const MAX_TRIANGLES: usize = 30_000_000;

/// The most a 3MF's model part may inflate to, whatever its zip entry claims.
const MAX_3MF_PART: usize = 1 << 30;

/// How the model's numbers got to be millimeters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Units {
    /// STL/OBJ/PLY: the file does not say, and the printing convention is mm.
    #[default]
    AssumedMm,
    /// 3MF said so. The word is the file's own, scaled into mm on the way in.
    Declared(&'static str),
}

impl Units {
    /// What the info panel prints after the dimensions.
    pub fn note(self) -> &'static str {
        match self {
            Units::AssumedMm => "mm assumed",
            Units::Declared(unit) => unit,
        }
    }
}

/// An indexed triangle mesh, in millimeters.
///
/// `positions` and `normals` are the same length and parallel; `indices` is a
/// flat list of triangle corners, so `indices.len()` is always a multiple of 3.
#[derive(Debug, Clone, Default)]
pub struct Mesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
    pub units: Units,
}

impl Mesh {
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// The axis-aligned bounds, `None` for an empty mesh.
    pub fn bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        let mut it = self.positions.iter();
        let first = *it.next()?;
        let (mut lo, mut hi) = (first, first);
        for p in it {
            for a in 0..3 {
                lo[a] = lo[a].min(p[a]);
                hi[a] = hi[a].max(p[a]);
            }
        }
        Some((lo, hi))
    }

    /// Everything the `i` panel says about a model (§6 M11).
    pub fn stats(&self) -> Stats {
        let (lo, hi) = self.bounds().unwrap_or(([0.0; 3], [0.0; 3]));
        let watertight = self.is_watertight();
        Stats {
            triangles: self.triangle_count(),
            vertices: self.positions.len(),
            min: lo,
            max: hi,
            size_mm: [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]],
            watertight,
            // **Only a closed surface has an inside.** The signed-tetrahedron
            // sum is happy to produce a number for an open shell, and that
            // number is meaningless — so §6 M11 says it is claimed only when
            // every edge is shared by exactly two triangles, and it is `None`
            // otherwise rather than a figure someone might weigh filament by.
            volume_mm3: watertight.then(|| self.signed_volume_mm3().abs()),
            units: self.units,
        }
    }

    /// Every edge shared by **exactly two** triangles (§6 M11's definition of
    /// watertight). An edge is a pair of *deduplicated* vertex indices, which
    /// is the whole reason the dedup happens at parse time: a binary STL
    /// repeats every vertex three times over and no two triangles in it would
    /// otherwise share anything at all.
    pub fn is_watertight(&self) -> bool {
        if self.indices.is_empty() {
            return false;
        }
        let mut edges: HashMap<(u32, u32), u32> = HashMap::new();
        for tri in self.indices.as_chunks::<3>().0 {
            for (a, b) in [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])] {
                // Undirected: a manifold edge is walked once each way, and
                // asking for that would be asking about winding rather than
                // about closure.
                let key = if a < b { (a, b) } else { (b, a) };
                *edges.entry(key).or_insert(0) += 1;
            }
        }
        edges.values().all(|&n| n == 2)
    }

    /// The signed sum of the tetrahedra each triangle makes with the origin.
    /// Positive for outward-facing winding; the caller takes the magnitude.
    pub fn signed_volume_mm3(&self) -> f64 {
        let mut sum = 0.0f64;
        for tri in self.indices.as_chunks::<3>().0 {
            let a = self.positions[tri[0] as usize];
            let b = self.positions[tri[1] as usize];
            let c = self.positions[tri[2] as usize];
            let (a, b, c) = (dv(a), dv(b), dv(c));
            sum += dot(a, cross64(b, c));
        }
        sum / 6.0
    }
}

/// The numbers the `i` panel prints (§6 M11).
#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub triangles: usize,
    pub vertices: usize,
    pub min: [f32; 3],
    pub max: [f32; 3],
    /// Bounding-box size in mm — what a printer's bed is measured against.
    pub size_mm: [f32; 3],
    pub watertight: bool,
    /// `None` unless the mesh is watertight — see [`Mesh::stats`].
    pub volume_mm3: Option<f64>,
    pub units: Units,
}

impl Stats {
    /// Grams of filament at `density` g/cm³, for a solid print. `None` where
    /// the volume is.
    pub fn weight_g(&self, density: f64) -> Option<f64> {
        // mm³ → cm³ is a factor of 1000, and g/cm³ × cm³ is grams.
        self.volume_mm3.map(|v| v / 1000.0 * density)
    }
}

// ── Routing ────────────────────────────────────────────────────────────────

/// The four spellings of a mesh this milestone opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFormat {
    Stl,
    Obj,
    Ply,
    ThreeMf,
}

/// The extensions [`crate::classify`] routes on. `gcode` is deliberately absent
/// — it is polylines rather than a mesh, and it is [`crate::gcode`]'s.
pub const MODEL_EXTENSIONS: &[&str] = &["stl", "obj", "ply", "3mf"];

/// **What the orbit camera is pointed at** — a mesh, or a toolpath (§6 M14).
///
/// The two are one type because everything downstream of the parse treats them
/// identically: the same camera frames them, the same offscreen target draws
/// them, the same edit mode marks them up and the same export writes the
/// picture. What differs is one pipeline and what the `i` bar has to say, and
/// both of those ask this enum which it is holding.
#[derive(Debug, Clone)]
pub enum Scene {
    Mesh(Mesh),
    /// A sliced print, as the lines the printer will extrude (§6 M14).
    Path(crate::gcode::Toolpath),
}

impl Scene {
    /// The bounds the camera frames, in millimeters.
    pub fn bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        match self {
            Scene::Mesh(m) => m.bounds(),
            Scene::Path(p) => p.bounds(),
        }
    }

    /// The mesh, for the things only a mesh answers — the stats, and the
    /// triangle upload.
    pub fn mesh(&self) -> Option<&Mesh> {
        match self {
            Scene::Mesh(m) => Some(m),
            Scene::Path(_) => None,
        }
    }

    pub fn toolpath(&self) -> Option<&crate::gcode::Toolpath> {
        match self {
            Scene::Path(p) => Some(p),
            Scene::Mesh(_) => None,
        }
    }
}

/// Open whatever kind of 3D file `path` is: a mesh, or a G-code toolpath.
///
/// The one place the two families meet. `classify` has already decided the file
/// is one of them, and the extension-plus-sanity-check that told a `.gcode`
/// from an `.stl` is asked once more here rather than being carried along in a
/// flag — the sniff is a string comparison and the parse is a file read.
pub fn load_scene(path: &Path) -> Result<Scene> {
    // One read serves both the sniff and the parse. The two families share
    // the one cap.
    let head = crate::read_capped(path, MAX_FILE.min(crate::gcode::MAX_FILE), "3D file")?;
    if crate::gcode::sniff(&head, path) {
        let toolpath = crate::gcode::parse(&String::from_utf8_lossy(&head));
        if toolpath.extrusions.is_empty() {
            return Err(DocError::Refused(format!(
                "{}: a G-code file with no extruding moves in it — there is nothing to draw",
                path.display()
            )));
        }
        return Ok(Scene::Path(toolpath));
    }
    Ok(Scene::Mesh(load_bytes(path, &head)?))
}

/// **How a mesh is recognized, and why it is mostly the name.**
///
/// Two of these four formats genuinely announce themselves and two genuinely
/// cannot:
///
/// - **PLY** starts with the three letters `ply` on a line of their own. That
///   is a magic number and it is trusted under any extension.
/// - **3MF** is a zip, so it starts `PK`, which every zip does. The part that
///   makes it a 3MF is the entry named `3D/3dmodel.model` inside — visible in
///   the local file headers, which is why the sniff looks for that string in
///   the head as well as accepting the extension over `PK`.
/// - **STL has no magic at all.** A binary STL opens with **eighty bytes of
///   arbitrary header** — slicers write their own name into it, some write
///   nothing — and an ASCII one opens with `solid`, which is also how a great
///   many text files that are not STL begin. There is nothing to sniff, so the
///   extension decides, and that is recorded here rather than discovered later.
/// - **OBJ is extension-only** for the same reason with less ambiguity: it is a
///   text format whose first line is a comment or a vertex, and `v ` is not a
///   magic number.
pub fn sniff(head: &[u8], path: &Path) -> Option<ModelFormat> {
    if head.starts_with(b"ply\n") || head.starts_with(b"ply\r\n") {
        return Some(ModelFormat::Ply);
    }
    let ext = extension(path);
    if head.starts_with(b"PK\x03\x04") && (ext.as_deref() == Some("3mf") || has_3mf_part(head)) {
        return Some(ModelFormat::ThreeMf);
    }
    match ext.as_deref() {
        Some("stl") => Some(ModelFormat::Stl),
        Some("obj") => Some(ModelFormat::Obj),
        Some("ply") => Some(ModelFormat::Ply),
        Some("3mf") => Some(ModelFormat::ThreeMf),
        _ => None,
    }
}

fn extension(path: &Path) -> Option<String> {
    Some(path.extension()?.to_string_lossy().to_ascii_lowercase())
}

/// Does this zip's head name the part every 3MF must carry?
fn has_3mf_part(head: &[u8]) -> bool {
    head.windows(13).any(|w| w == b"3dmodel.model")
}

/// Parse `path` into a mesh in millimeters.
pub fn load(path: &Path) -> Result<Mesh> {
    let bytes = crate::read_capped(path, MAX_FILE, "3D model")?;
    load_bytes(path, &bytes)
}

/// [`load`], from the file's bytes already in memory.
fn load_bytes(path: &Path, bytes: &[u8]) -> Result<Mesh> {
    let format =
        sniff(bytes, path).ok_or_else(|| DocError::Unsupported(path.display().to_string()))?;
    let mesh = match format {
        ModelFormat::Stl => parse_stl(bytes),
        ModelFormat::Obj => parse_obj(bytes),
        ModelFormat::Ply => parse_ply(bytes),
        ModelFormat::ThreeMf => parse_3mf(bytes),
    }?;
    if mesh.indices.is_empty() {
        return Err(DocError::Decode(format!(
            "{}: no triangles",
            path.display()
        )));
    }
    Ok(mesh)
}

// ── STL ────────────────────────────────────────────────────────────────────

/// Binary or ASCII, decided by arithmetic rather than by the leading `solid`.
///
/// The usual test — "does it start with `solid`?" — is wrong in the one
/// direction that matters: several CAD tools write the word `solid` into the
/// binary header's eighty free bytes, and reading such a file as text produces
/// a mesh with no triangles in it. The **length** cannot lie: a binary STL is
/// exactly `84 + 50 × n` bytes for the triangle count it states at byte 80, so
/// the file either is that size or it is text.
pub fn parse_stl(bytes: &[u8]) -> Result<Mesh> {
    if let Some(mesh) = parse_stl_binary(bytes)? {
        return Ok(mesh);
    }
    parse_stl_ascii(bytes)
}

fn parse_stl_binary(bytes: &[u8]) -> Result<Option<Mesh>> {
    if bytes.len() < 84 {
        return Ok(None);
    }
    let count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
    let Some(expected) = count.checked_mul(50).and_then(|n| n.checked_add(84)) else {
        return Ok(None);
    };
    // Some writers pad the tail; nothing sane truncates it.
    if bytes.len() < expected {
        return Ok(None);
    }
    if count > MAX_TRIANGLES {
        return Err(too_many_triangles());
    }
    let mut build = Builder::default();
    for i in 0..count {
        let at = 84 + i * 50;
        // The face normal at `at..at+12` is deliberately ignored: STL's
        // per-face normal is redundant with the winding, frequently zero, and
        // occasionally wrong, and this module computes angle-weighted vertex
        // normals for every format anyway.
        let mut corners = [[0.0f32; 3]; 3];
        for (c, corner) in corners.iter_mut().enumerate() {
            let base = at + 12 + c * 12;
            for (a, v) in corner.iter_mut().enumerate() {
                *v = f32::from_le_bytes([
                    bytes[base + a * 4],
                    bytes[base + a * 4 + 1],
                    bytes[base + a * 4 + 2],
                    bytes[base + a * 4 + 3],
                ]);
            }
        }
        build.triangle(corners[0], corners[1], corners[2])?;
    }
    Ok(Some(build.finish(Units::AssumedMm)))
}

fn parse_stl_ascii(bytes: &[u8]) -> Result<Mesh> {
    let text = String::from_utf8_lossy(bytes);
    let mut build = Builder::default();
    let mut corners: Vec<[f32; 3]> = Vec::with_capacity(3);
    for line in text.lines() {
        let mut words = line.split_ascii_whitespace();
        match words.next() {
            Some("vertex") => {
                let v = read3(&mut words).ok_or_else(|| {
                    DocError::Decode(format!("stl: bad vertex line '{}'", line.trim()))
                })?;
                corners.push(v);
            }
            Some("endloop") | Some("endfacet") => {
                // A facet is a triangle; anything else in an STL is not a
                // thing the format allows, so a stray count is dropped rather
                // than fanned.
                if corners.len() == 3 {
                    build.triangle(corners[0], corners[1], corners[2])?;
                }
                corners.clear();
            }
            _ => {}
        }
    }
    Ok(build.finish(Units::AssumedMm))
}

// ── OBJ ────────────────────────────────────────────────────────────────────

/// `v` / `vn` / `f` and nothing else (§6 M11). Faces with more than three
/// corners are fan-triangulated; indices may be negative, meaning "counted
/// back from the end of the list so far", which is what a concatenated OBJ
/// relies on.
pub fn parse_obj(bytes: &[u8]) -> Result<Mesh> {
    let text = String::from_utf8_lossy(bytes);
    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    let mut build = Builder::default();
    let mut face: Vec<(usize, Option<usize>)> = Vec::new();

    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let mut words = line.split_ascii_whitespace();
        match words.next() {
            Some("v") => {
                if let Some(v) = read3(&mut words) {
                    positions.push(v);
                }
            }
            Some("vn") => {
                if let Some(v) = read3(&mut words) {
                    normals.push(v);
                }
            }
            Some("f") => {
                face.clear();
                for word in words {
                    // `v`, `v/vt`, `v//vn`, `v/vt/vn`.
                    let mut parts = word.split('/');
                    let Some(v) = parts.next().and_then(|s| s.parse::<i64>().ok()) else {
                        continue;
                    };
                    let _vt = parts.next();
                    let vn = parts.next().and_then(|s| s.parse::<i64>().ok());
                    let Some(v) = obj_index(v, positions.len()) else {
                        continue;
                    };
                    face.push((v, vn.and_then(|n| obj_index(n, normals.len()))));
                }
                if face.len() < 3 {
                    continue;
                }
                // A fan from the first corner. Correct for the convex polygons
                // an exporter writes, which is every polygon an OBJ from a CAD
                // tool contains.
                for i in 1..face.len() - 1 {
                    for &(v, n) in &[face[0], face[i], face[i + 1]] {
                        let p = positions.get(v).copied().unwrap_or([0.0; 3]);
                        match n.and_then(|n| normals.get(n).copied()) {
                            Some(normal) => build.corner_with_normal(p, normal)?,
                            None => build.corner(p)?,
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(build.finish(Units::AssumedMm))
}

/// OBJ indices are 1-based, and negative means "from the end".
fn obj_index(raw: i64, len: usize) -> Option<usize> {
    let idx = if raw > 0 {
        raw - 1
    } else if raw < 0 {
        len as i64 + raw
    } else {
        return None;
    };
    (idx >= 0 && (idx as usize) < len).then_some(idx as usize)
}

// ── PLY ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlyScalar {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl PlyScalar {
    fn parse(name: &str) -> Option<PlyScalar> {
        Some(match name {
            "char" | "int8" => PlyScalar::I8,
            "uchar" | "uint8" => PlyScalar::U8,
            "short" | "int16" => PlyScalar::I16,
            "ushort" | "uint16" => PlyScalar::U16,
            "int" | "int32" => PlyScalar::I32,
            "uint" | "uint32" => PlyScalar::U32,
            "float" | "float32" => PlyScalar::F32,
            "double" | "float64" => PlyScalar::F64,
            _ => return None,
        })
    }

    fn size(self) -> usize {
        match self {
            PlyScalar::I8 | PlyScalar::U8 => 1,
            PlyScalar::I16 | PlyScalar::U16 => 2,
            PlyScalar::I32 | PlyScalar::U32 | PlyScalar::F32 => 4,
            PlyScalar::F64 => 8,
        }
    }

    fn read(self, bytes: &[u8]) -> Option<f64> {
        let raw = bytes.get(..self.size())?;
        Some(match self {
            PlyScalar::I8 => raw[0] as i8 as f64,
            PlyScalar::U8 => raw[0] as f64,
            PlyScalar::I16 => i16::from_le_bytes([raw[0], raw[1]]) as f64,
            PlyScalar::U16 => u16::from_le_bytes([raw[0], raw[1]]) as f64,
            PlyScalar::I32 => i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64,
            PlyScalar::U32 => u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64,
            PlyScalar::F32 => f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64,
            PlyScalar::F64 => f64::from_le_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]),
        })
    }
}

/// One declared property: a scalar, or a list with a count of its own type.
#[derive(Debug, Clone)]
struct PlyProp {
    name: String,
    scalar: PlyScalar,
    /// `Some(count_type)` for a `property list`.
    list: Option<PlyScalar>,
}

#[derive(Debug, Clone)]
struct PlyElement {
    name: String,
    count: usize,
    props: Vec<PlyProp>,
}

/// ASCII and `binary_little_endian` (§6 M11). `binary_big_endian` is declined:
/// nothing on a desktop writes one, and a byte order this module cannot test
/// against a real file would be a guess wearing a parser's clothes — it is
/// refused by name rather than mis-read.
pub fn parse_ply(bytes: &[u8]) -> Result<Mesh> {
    let header_end = find(bytes, b"end_header")
        .and_then(|at| {
            let rest = &bytes[at..];
            find(rest, b"\n").map(|nl| at + nl + 1)
        })
        .ok_or_else(|| DocError::Decode("ply: no end_header".into()))?;
    let header = String::from_utf8_lossy(&bytes[..header_end]);

    let mut binary = false;
    let mut elements: Vec<PlyElement> = Vec::new();
    for line in header.lines() {
        let mut words = line.split_ascii_whitespace();
        match words.next() {
            Some("format") => match words.next() {
                Some("ascii") => binary = false,
                Some("binary_little_endian") => binary = true,
                Some(other) => {
                    return Err(DocError::Refused(format!(
                        "ply: {other} is a byte order delightviewer does not read — \
                         ascii and binary_little_endian are the two it does"
                    )))
                }
                None => {}
            },
            Some("element") => {
                let name = words.next().unwrap_or_default().to_string();
                let count = words.next().and_then(|n| n.parse().ok()).unwrap_or(0);
                elements.push(PlyElement {
                    name,
                    count,
                    props: Vec::new(),
                });
            }
            Some("property") => {
                let Some(element) = elements.last_mut() else {
                    continue;
                };
                match words.next() {
                    Some("list") => {
                        let (Some(count_ty), Some(item_ty), Some(name)) =
                            (words.next(), words.next(), words.next())
                        else {
                            continue;
                        };
                        if let (Some(count_ty), Some(item_ty)) =
                            (PlyScalar::parse(count_ty), PlyScalar::parse(item_ty))
                        {
                            element.props.push(PlyProp {
                                name: name.to_string(),
                                scalar: item_ty,
                                list: Some(count_ty),
                            });
                        }
                    }
                    Some(ty) => {
                        let (Some(ty), Some(name)) = (PlyScalar::parse(ty), words.next()) else {
                            continue;
                        };
                        element.props.push(PlyProp {
                            name: name.to_string(),
                            scalar: ty,
                            list: None,
                        });
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    let body = &bytes[header_end..];
    let (positions, normals, faces) = if binary {
        read_ply_binary(body, &elements)?
    } else {
        read_ply_ascii(body, &elements)?
    };

    let mut build = Builder::default();
    for face in &faces {
        if face.len() < 3 {
            continue;
        }
        for i in 1..face.len() - 1 {
            let corners = [face[0], face[i], face[i + 1]];
            // A corner naming a vertex the file never wrote drops the whole
            // triangle, so the ones after it stay three corners apiece.
            if corners.iter().any(|&v| v >= positions.len()) {
                continue;
            }
            for v in corners {
                let p = positions[v];
                match normals.get(v).copied() {
                    Some(n) => build.corner_with_normal(p, n)?,
                    None => build.corner(p)?,
                }
            }
        }
    }
    Ok(build.finish(Units::AssumedMm))
}

type PlyBody = (Vec<[f32; 3]>, Vec<[f32; 3]>, Vec<Vec<usize>>);

fn read_ply_ascii(body: &[u8], elements: &[PlyElement]) -> Result<PlyBody> {
    let text = String::from_utf8_lossy(body);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut faces = Vec::new();
    let mut triangles = 0usize;
    for element in elements {
        for _ in 0..element.count {
            let Some(line) = lines.next() else { break };
            let words: Vec<&str> = line.split_ascii_whitespace().collect();
            let values: Vec<f64> = words.iter().filter_map(|w| w.parse::<f64>().ok()).collect();
            let mut at = 0usize;
            let mut named: Vec<(String, f64)> = Vec::new();
            let mut list: Vec<usize> = Vec::new();
            for prop in &element.props {
                if prop.list.is_some() {
                    // A count is a whole number, and no larger than the words
                    // left on its line: `1e30` would otherwise be a loop of
                    // `usize::MAX` turns.
                    let n = match words.get(at) {
                        None => 0,
                        Some(word) => word
                            .parse::<usize>()
                            .ok()
                            .filter(|n| *n < words.len() - at)
                            .ok_or_else(|| {
                                DocError::Decode(format!("ply: bad list count '{word}'"))
                            })?,
                    };
                    at += 1;
                    for k in 0..n {
                        if let Some(v) = values.get(at + k) {
                            list.push(*v as usize);
                        }
                    }
                    at += n;
                } else {
                    if let Some(v) = values.get(at) {
                        named.push((prop.name.clone(), *v));
                    }
                    at += 1;
                }
            }
            push_ply_row(
                element,
                &named,
                list,
                &mut positions,
                &mut normals,
                &mut faces,
                &mut triangles,
            )?;
        }
    }
    Ok((positions, normals, faces))
}

fn read_ply_binary(body: &[u8], elements: &[PlyElement]) -> Result<PlyBody> {
    let mut at = 0usize;
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut faces = Vec::new();
    let mut triangles = 0usize;
    for element in elements {
        if element.count == 0 {
            continue;
        }
        // The fewest bytes one row can take: every scalar, and every list's
        // count with no items after it. A row of nothing would let the count
        // run forever on no data; a count whose rows cannot fit in what is
        // left is a lie about the file's length.
        let row: usize = element
            .props
            .iter()
            .map(|p| p.list.unwrap_or(p.scalar).size())
            .sum();
        if row == 0 {
            return Err(DocError::Decode(format!(
                "ply: element '{}' has {} rows and nothing in them",
                element.name, element.count
            )));
        }
        let left = body.len().saturating_sub(at);
        if element
            .count
            .checked_mul(row)
            .is_none_or(|need| need > left)
        {
            return Err(DocError::Decode(format!(
                "ply: element '{}' claims {} rows, more than the file holds",
                element.name, element.count
            )));
        }
        for _ in 0..element.count {
            let mut named: Vec<(String, f64)> = Vec::new();
            let mut list: Vec<usize> = Vec::new();
            for prop in &element.props {
                match prop.list {
                    Some(count_ty) => {
                        let n = count_ty
                            .read(&body[at.min(body.len())..])
                            .ok_or_else(|| DocError::Decode("ply: truncated list".into()))?
                            as usize;
                        at += count_ty.size();
                        for _ in 0..n {
                            let v = prop
                                .scalar
                                .read(&body[at.min(body.len())..])
                                .ok_or_else(|| DocError::Decode("ply: truncated list".into()))?;
                            list.push(v as usize);
                            at += prop.scalar.size();
                        }
                    }
                    None => {
                        let v = prop
                            .scalar
                            .read(&body[at.min(body.len())..])
                            .ok_or_else(|| DocError::Decode("ply: truncated body".into()))?;
                        named.push((prop.name.clone(), v));
                        at += prop.scalar.size();
                    }
                }
            }
            push_ply_row(
                element,
                &named,
                list,
                &mut positions,
                &mut normals,
                &mut faces,
                &mut triangles,
            )?;
        }
    }
    Ok((positions, normals, faces))
}

/// One decoded element row, filed under whichever element it belongs to.
/// Every element but `vertex` and `face` is read and dropped — which is how a
/// PLY full of color, confidence and material properties still parses.
fn push_ply_row(
    element: &PlyElement,
    named: &[(String, f64)],
    list: Vec<usize>,
    positions: &mut Vec<[f32; 3]>,
    normals: &mut Vec<[f32; 3]>,
    faces: &mut Vec<Vec<usize>>,
    triangles: &mut usize,
) -> Result<()> {
    let get = |name: &str| {
        named
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| *v as f32)
    };
    match element.name.as_str() {
        "vertex" => {
            positions.push([
                get("x").unwrap_or(0.0),
                get("y").unwrap_or(0.0),
                get("z").unwrap_or(0.0),
            ]);
            if let (Some(nx), Some(ny), Some(nz)) = (get("nx"), get("ny"), get("nz")) {
                // Normals are optional and all-or-nothing: a file with two of
                // the three components has not said anything.
                normals.push([nx, ny, nz]);
            }
        }
        // A face of fewer than three corners draws nothing and is not kept.
        // The faces kept are counted in triangles as they arrive, so a file
        // past the cap stops here rather than after every face is in memory.
        "face" if list.len() >= 3 => {
            *triangles = triangles.saturating_add(list.len() - 2);
            if *triangles > MAX_TRIANGLES {
                return Err(too_many_triangles());
            }
            faces.push(list);
        }
        _ => {}
    }
    Ok(())
}

// ── 3MF ────────────────────────────────────────────────────────────────────

/// A 3MF is a zip with an XML part in it (§6 M11). Deflate is the
/// impractical-to-rewrite case §6 names, so `miniz_oxide` — already in the
/// build behind the png codec — does the inflating and everything around it is
/// here: the central directory is forty bytes of little-endian fields, and the
/// XML is read with a tag scanner rather than a parser because the three
/// elements that matter carry all of their information in attributes.
pub fn parse_3mf(bytes: &[u8]) -> Result<Mesh> {
    let part = match zip_entry(bytes, "3D/3dmodel.model")? {
        Some(part) => part,
        None => zip_entry(bytes, "3d/3dmodel.model")?
            .ok_or_else(|| DocError::Decode("3mf: no 3D/3dmodel.model part".into()))?,
    };
    // Valid UTF-8 becomes the string in place; only a damaged part is copied.
    let xml = match String::from_utf8(part) {
        Ok(xml) => xml,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    parse_3mf_xml(&xml)
}

/// Millimeters per one of the unit 3MF's `<model unit="…">` names. The default
/// when the attribute is absent is the spec's own: millimeter.
fn unit_scale(unit: &str) -> Option<(f32, &'static str)> {
    Some(match unit {
        "micron" => (0.001, "micron"),
        "millimeter" => (1.0, "millimeter"),
        "centimeter" => (10.0, "centimeter"),
        "inch" => (25.4, "inch"),
        "foot" => (304.8, "foot"),
        "meter" => (1000.0, "meter"),
        _ => return None,
    })
}

/// One `<object>`: its own vertex list and its own triangle list, before the
/// build's items have said where to put it.
type Object = (Vec<[f32; 3]>, Vec<[usize; 3]>);

fn parse_3mf_xml(xml: &str) -> Result<Mesh> {
    let (scale, unit) = attr(tag(xml, "model").unwrap_or(""), "unit")
        .and_then(|u| unit_scale(&u))
        .unwrap_or((1.0, "millimeter"));

    // Objects, keyed by id: each one its own vertex list and triangle list.
    let mut objects: HashMap<String, Object> = HashMap::new();
    let mut current: Option<String> = None;
    let mut verts: Vec<[f32; 3]> = Vec::new();
    let mut tris: Vec<[usize; 3]> = Vec::new();
    let mut items: Vec<(String, Option<[f32; 12]>)> = Vec::new();

    for element in elements(xml) {
        let name = element.name;
        match name {
            "object" => {
                if let Some(id) = attr(element.body, "id") {
                    current = Some(id);
                    verts = Vec::new();
                    tris = Vec::new();
                }
            }
            "vertex" => {
                let x = attr_f32(element.body, "x").unwrap_or(0.0);
                let y = attr_f32(element.body, "y").unwrap_or(0.0);
                let z = attr_f32(element.body, "z").unwrap_or(0.0);
                verts.push([x, y, z]);
            }
            "triangle" => {
                let (Some(a), Some(b), Some(c)) = (
                    attr_usize(element.body, "v1"),
                    attr_usize(element.body, "v2"),
                    attr_usize(element.body, "v3"),
                ) else {
                    continue;
                };
                tris.push([a, b, c]);
            }
            "/object" => {
                if let Some(id) = current.take() {
                    objects.insert(id, (std::mem::take(&mut verts), std::mem::take(&mut tris)));
                }
            }
            "item" => {
                if let Some(id) = attr(element.body, "objectid") {
                    items.push((id, attr(element.body, "transform").and_then(|t| matrix(&t))));
                }
            }
            _ => {}
        }
    }
    // A `<object>` that never closed (a truncated file) still counts.
    if let Some(id) = current.take() {
        objects.insert(id, (verts, tris));
    }

    // **Build items place the objects, when the build says so.** §6 M11 asks
    // for the transforms "if simple to do", and a 3×4 row-major matrix is: it
    // is the one piece of the 3MF scene graph a printing file actually uses,
    // and without it a model authored away from the origin sits off the plate.
    // A build with no items at all is every object as authored — the shape a
    // one-object export from a CAD tool takes.
    let mut build = Builder::default();
    let placements: Vec<(String, Option<[f32; 12]>)> = if items.is_empty() {
        objects.keys().map(|id| (id.clone(), None)).collect()
    } else {
        items
    };
    // Every item places its object's triangles again, so the total is items
    // times triangles: counted before any of it is built.
    let total = placements.iter().fold(0usize, |sum, (id, _)| {
        sum.saturating_add(objects.get(id).map_or(0, |(_, tris)| tris.len()))
    });
    if total > MAX_TRIANGLES {
        return Err(too_many_triangles());
    }
    for (id, transform) in placements {
        let Some((verts, tris)) = objects.get(&id) else {
            continue;
        };
        for tri in tris {
            let mut corners = [[0.0f32; 3]; 3];
            let mut ok = true;
            for (slot, &v) in corners.iter_mut().zip(tri.iter()) {
                match verts.get(v) {
                    Some(p) => *slot = place(*p, transform.as_ref(), scale),
                    None => ok = false,
                }
            }
            if ok {
                build.triangle(corners[0], corners[1], corners[2])?;
            }
        }
    }
    Ok(build.finish(Units::Declared(unit)))
}

/// Apply a 3MF item transform (row-major 4×3, translation last) and the unit
/// scale, in that order — the transform is in the file's own units.
fn place(p: [f32; 3], m: Option<&[f32; 12]>, scale: f32) -> [f32; 3] {
    let q = match m {
        Some(m) => [
            p[0] * m[0] + p[1] * m[3] + p[2] * m[6] + m[9],
            p[0] * m[1] + p[1] * m[4] + p[2] * m[7] + m[10],
            p[0] * m[2] + p[1] * m[5] + p[2] * m[8] + m[11],
        ],
        None => p,
    };
    [q[0] * scale, q[1] * scale, q[2] * scale]
}

fn matrix(text: &str) -> Option<[f32; 12]> {
    let mut out = [0.0f32; 12];
    let mut n = 0;
    for word in text.split_ascii_whitespace() {
        if n == 12 {
            return None;
        }
        out[n] = word.parse().ok()?;
        n += 1;
    }
    (n == 12).then_some(out)
}

/// One `<name …>` occurrence: the tag's own name and the text inside the
/// angle brackets, which is where every attribute lives.
struct Element<'a> {
    name: &'a str,
    body: &'a str,
}

/// Every tag in the document, opening and closing alike, in order.
///
/// A scanner rather than a parser, deliberately: a 3MF's geometry is entirely
/// in attributes on `<vertex>`, `<triangle>` and `<item>`, with `<object>` and
/// `</object>` as the only nesting that matters. Text nodes, namespaces,
/// entities and comments carry nothing this module wants, so recognizing them
/// would be work in service of dropping them.
fn elements(xml: &str) -> impl Iterator<Item = Element<'_>> {
    let mut rest = xml;
    std::iter::from_fn(move || loop {
        let open = rest.find('<')?;
        let after = &rest[open + 1..];
        let close = after.find('>')?;
        let body = &after[..close];
        rest = &after[close + 1..];
        // Comments, declarations and processing instructions.
        if body.starts_with('!') || body.starts_with('?') {
            continue;
        }
        let name_end = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = &body[..name_end];
        if name.is_empty() {
            continue;
        }
        return Some(Element { name, body });
    })
}

/// The body of the first `<name …>` in the document.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    elements(xml).find(|e| e.name == name).map(|e| e.body)
}

/// `name="value"`, single or double quoted.
fn attr(body: &str, name: &str) -> Option<String> {
    let mut rest = body;
    while let Some(at) = rest.find(name) {
        let before_ok = at == 0
            || rest[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace());
        let after = &rest[at + name.len()..];
        let trimmed = after.trim_start();
        if before_ok && trimmed.starts_with('=') {
            let value = trimmed[1..].trim_start();
            let quote = value.chars().next()?;
            if quote == '"' || quote == '\'' {
                let end = value[1..].find(quote)?;
                return Some(value[1..1 + end].to_string());
            }
        }
        rest = &rest[at + name.len()..];
    }
    None
}

fn attr_f32(body: &str, name: &str) -> Option<f32> {
    attr(body, name)?.trim().parse().ok()
}

fn attr_usize(body: &str, name: &str) -> Option<usize> {
    attr(body, name)?.trim().parse().ok()
}

// ── The zip a 3MF is ───────────────────────────────────────────────────────

/// Read one entry out of a zip by name, stored or deflated.
///
/// Written here rather than pulled in: everything a 3MF needs from the format
/// is the end-of-central-directory record, the fixed-width central directory
/// entries and the local header's two variable lengths. What is genuinely
/// impractical to rewrite is **deflate**, and that is the one thing this asks a
/// dependency for.
///
/// `Ok(None)` when the entry is not there or the directory leading to it does
/// not fit inside the file. Every field is read through a bounds check: the
/// offsets and lengths are all the file's own numbers.
fn zip_entry(bytes: &[u8], name: &str) -> Result<Option<Vec<u8>>> {
    // The EOCD is the last thing in the file, with a comment of up to 64 KiB
    // after it, so it is searched for backwards.
    let Some(eocd) = (0..bytes.len().saturating_sub(21).min(66_000))
        .map(|back| bytes.len() - 22 - back)
        .find(|&at| bytes.get(at..at + 4) == Some(b"PK\x05\x06"))
    else {
        return Ok(None);
    };
    let (Some(count), Some(mut at)) = (le16(bytes, eocd + 10), le32(bytes, eocd + 16)) else {
        return Ok(None);
    };

    for _ in 0..count {
        // The fixed 46 bytes of a central directory entry, all of them.
        let Some(entry) = at.checked_add(46).and_then(|end| bytes.get(at..end)) else {
            return Ok(None);
        };
        if &entry[..4] != b"PK\x01\x02" {
            return Ok(None);
        }
        let (Some(method), Some(compressed), Some(uncompressed)) =
            (le16(entry, 10), le32(entry, 20), le32(entry, 24))
        else {
            return Ok(None);
        };
        let (Some(name_len), Some(extra_len), Some(comment_len), Some(local)) = (
            le16(entry, 28),
            le16(entry, 30),
            le16(entry, 32),
            le32(entry, 42),
        ) else {
            return Ok(None);
        };
        let Some(entry_name) = bytes.get(at + 46..at + 46 + name_len) else {
            return Ok(None);
        };
        if entry_name.eq_ignore_ascii_case(name.as_bytes()) {
            // The local header repeats the name and extra lengths, and they are
            // the *only* trustworthy ones: writers routinely disagree with the
            // central directory about the extra field.
            let Some(header) = local.checked_add(30).and_then(|end| bytes.get(local..end)) else {
                return Ok(None);
            };
            if &header[..4] != b"PK\x03\x04" {
                return Ok(None);
            }
            let (Some(ln), Some(le)) = (le16(header, 26), le16(header, 28)) else {
                return Ok(None);
            };
            let start = local + 30 + ln + le;
            let Some(data) = start
                .checked_add(compressed)
                .and_then(|end| bytes.get(start..end))
            else {
                return Ok(None);
            };
            return match method {
                0 => Ok(Some(data.to_vec())),
                // The entry's own size claim sets the limit, and a const caps
                // the claim: a few kilobytes of deflate can ask for gigabytes.
                8 => {
                    let limit = uncompressed.saturating_mul(2).clamp(1 << 20, MAX_3MF_PART);
                    match miniz_oxide::inflate::decompress_to_vec_with_limit(data, limit) {
                        Ok(part) => Ok(Some(part)),
                        Err(e) if e.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput => {
                            Err(DocError::Decode(format!(
                                "3mf: the model part inflates past {} MiB",
                                limit >> 20
                            )))
                        }
                        Err(_) => Err(DocError::Decode(
                            "3mf: the model part does not inflate".into(),
                        )),
                    }
                }
                _ => Ok(None),
            };
        }
        at += 46 + name_len + extra_len + comment_len;
    }
    Ok(None)
}

/// A little-endian `u16` at `at`, if the bytes are there.
fn le16(bytes: &[u8], at: usize) -> Option<usize> {
    let b = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([b[0], b[1]]) as usize)
}

/// A little-endian `u32` at `at`, if the bytes are there.
fn le32(bytes: &[u8], at: usize) -> Option<usize> {
    let b = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
}

/// The error for a model past [`MAX_TRIANGLES`].
fn too_many_triangles() -> DocError {
    DocError::Refused(format!(
        "a model of more than {MAX_TRIANGLES} triangles, more than delightviewer opens"
    ))
}

// ── Building an indexed mesh ───────────────────────────────────────────────

/// Accumulates triangles, deduplicating vertices as they arrive.
///
/// The dedup is not an optimization — it is what makes [`Mesh::is_watertight`]
/// answerable at all. A binary STL names every corner of every triangle
/// separately, so two triangles that meet along an edge share no index until
/// their coincident positions are folded together. The key is the **bit
/// pattern** of the three coordinates: two vertices are the same vertex when
/// the file wrote the same number, which is exactly the promise a mesh format
/// makes and no more. A tolerance would be a repair pass, and repairing a mesh
/// is not what a viewer is for.
#[derive(Default)]
struct Builder {
    positions: Vec<[f32; 3]>,
    /// File-supplied normals, parallel to `positions`; `None` where the file
    /// said nothing about a vertex.
    given: Vec<Option<[f32; 3]>>,
    indices: Vec<u32>,
    lookup: HashMap<[i64; 3], u32>,
}

/// How close two corners have to be to be **the same corner**: a tenth of a
/// micron, which is a thousand times finer than any printer's nozzle and a
/// hundred times finer than any CAD kernel's own tolerance.
///
/// Welding on a lattice rather than on the exact bits is what makes
/// `is_watertight` answer about the *part* instead of about the exporter.
/// A binary STL stores every triangle's corners independently as `f32`, so a
/// corner shared by two faces is only bit-identical when the writer happened to
/// compute it the same way twice — an instance placed by a transform, a mesh
/// merged from two bodies, or a value that round-tripped through a text format
/// lands an ULP or two away, and an exact key would call a solid, printable
/// part "not watertight" over a difference of one part in ten million. The
/// lattice absorbs `f32`'s own spacing (about 6e-5 mm at a meter, well inside
/// the cell) and is far too fine to weld two corners a person meant to be
/// apart. Two corners either side of a cell boundary still miss each other, and
/// that is the honest cost of a lattice — it is the old behavior, at a
/// thousandth of the old rate.
const WELD_MM: f64 = 1.0e-4;

fn weld_key(v: f32) -> i64 {
    (v as f64 / WELD_MM).round() as i64
}

impl Builder {
    fn corner(&mut self, p: [f32; 3]) -> Result<()> {
        self.room()?;
        let i = self.intern(p);
        self.indices.push(i);
        Ok(())
    }

    /// Is there room for one more corner under [`MAX_TRIANGLES`]?
    fn room(&self) -> Result<()> {
        if self.indices.len() >= MAX_TRIANGLES * 3 {
            return Err(too_many_triangles());
        }
        Ok(())
    }

    fn corner_with_normal(&mut self, p: [f32; 3], n: [f32; 3]) -> Result<()> {
        self.room()?;
        let i = self.intern(p);
        // First writer wins: a position shared by two vertices with different
        // normals is a crease the file drew, and this module has one normal per
        // position by construction. The angle-weighted average below is what
        // smooths those, and it is a better answer than the last one read.
        if self.given[i as usize].is_none() {
            self.given[i as usize] = Some(n);
        }
        self.indices.push(i);
        Ok(())
    }

    fn triangle(&mut self, a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> Result<()> {
        self.corner(a)?;
        self.corner(b)?;
        self.corner(c)
    }

    fn intern(&mut self, p: [f32; 3]) -> u32 {
        // −0.0 and +0.0 are the same point and different bit patterns.
        let norm = |v: f32| if v == 0.0 { 0.0f32 } else { v };
        let p = [norm(p[0]), norm(p[1]), norm(p[2])];
        let key = [weld_key(p[0]), weld_key(p[1]), weld_key(p[2])];
        if let Some(&i) = self.lookup.get(&key) {
            return i;
        }
        let i = self.positions.len() as u32;
        self.positions.push(p);
        self.given.push(None);
        self.lookup.insert(key, i);
        i
    }

    /// Finish, computing the normals the file did not give.
    ///
    /// **Angle-weighted** (§6 M11): each triangle contributes to a vertex in
    /// proportion to the angle it subtends there, which is what stops a corner
    /// where three long thin triangles meet one fat one from being lit as
    /// though the thin ones outvoted it. Area weighting has the opposite bias
    /// and plain averaging has both.
    fn finish(mut self, units: Units) -> Mesh {
        let mut normals = vec![[0.0f32; 3]; self.positions.len()];
        for tri in self.indices.as_chunks::<3>().0 {
            let (ia, ib, ic) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            let (a, b, c) = (self.positions[ia], self.positions[ib], self.positions[ic]);
            let face = normalize(cross(sub(b, a), sub(c, a)));
            for (i, (u, v)) in [
                (ia, (sub(b, a), sub(c, a))),
                (ib, (sub(c, b), sub(a, b))),
                (ic, (sub(a, c), sub(b, c))),
            ] {
                let w = angle(u, v);
                for k in 0..3 {
                    normals[i][k] += face[k] * w;
                }
            }
        }
        for (i, n) in normals.iter_mut().enumerate() {
            if let Some(given) = self.given[i] {
                *n = normalize(given);
            } else {
                *n = normalize(*n);
            }
        }
        Mesh {
            positions: std::mem::take(&mut self.positions),
            normals,
            indices: std::mem::take(&mut self.indices),
            units,
        }
    }
}

// ── Small vector math ─────────────────────────────────────────────────────

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len <= f32::EPSILON {
        // A degenerate triangle has no direction to face. Up is the least
        // surprising answer and the shader shades it like any other.
        return [0.0, 0.0, 1.0];
    }
    [v[0] / len, v[1] / len, v[2] / len]
}

/// The angle between two edge vectors, in radians — the corner's weight.
fn angle(u: [f32; 3], v: [f32; 3]) -> f32 {
    let u = normalize(u);
    let v = normalize(v);
    (u[0] * v[0] + u[1] * v[1] + u[2] * v[2])
        .clamp(-1.0, 1.0)
        .acos()
}

/// f32 triple to f64, for the volume sum — a 200 mm part in single precision
/// loses digits a weight is quoted in.
fn dv(a: [f32; 3]) -> [f64; 3] {
    [a[0] as f64, a[1] as f64, a[2] as f64]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn read3<'a>(words: &mut impl Iterator<Item = &'a str>) -> Option<[f32; 3]> {
    let x = words.next()?.parse().ok()?;
    let y = words.next()?.parse().ok()?;
    let z = words.next()?.parse().ok()?;
    Some([x, y, z])
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // ── Meshes the tests build themselves (the `q-form.pdf` rule) ───────────

    /// The eight corners of an axis-aligned box, `lo` to `hi`.
    fn corners(lo: [f32; 3], hi: [f32; 3]) -> [[f32; 3]; 8] {
        [
            [lo[0], lo[1], lo[2]],
            [hi[0], lo[1], lo[2]],
            [hi[0], hi[1], lo[2]],
            [lo[0], hi[1], lo[2]],
            [lo[0], lo[1], hi[2]],
            [hi[0], lo[1], hi[2]],
            [hi[0], hi[1], hi[2]],
            [lo[0], hi[1], hi[2]],
        ]
    }

    /// A closed box as twelve outward-wound triangles.
    pub(crate) fn cube_triangles(lo: [f32; 3], hi: [f32; 3]) -> Vec<[[f32; 3]; 3]> {
        let c = corners(lo, hi);
        // Each face as two triangles, wound counter-clockwise seen from
        // outside — which is what makes the signed volume positive.
        const FACES: [[usize; 4]; 6] = [
            [0, 3, 2, 1], // z = lo, seen from below
            [4, 5, 6, 7], // z = hi
            [0, 1, 5, 4], // y = lo
            [2, 3, 7, 6], // y = hi
            [0, 4, 7, 3], // x = lo
            [1, 2, 6, 5], // x = hi
        ];
        let mut out = Vec::with_capacity(12);
        for f in FACES {
            out.push([c[f[0]], c[f[1]], c[f[2]]]);
            out.push([c[f[0]], c[f[2]], c[f[3]]]);
        }
        out
    }

    /// A regular-ish tetrahedron: four triangles, watertight, known volume.
    fn tetrahedron() -> Vec<[[f32; 3]; 3]> {
        let a = [0.0f32, 0.0, 0.0];
        let b = [10.0f32, 0.0, 0.0];
        let c = [0.0f32, 10.0, 0.0];
        let d = [0.0f32, 0.0, 10.0];
        vec![[a, c, b], [a, b, d], [a, d, c], [b, c, d]]
    }

    /// The binary STL for a triangle soup — 84 bytes plus fifty each.
    pub(crate) fn binary_stl(tris: &[[[f32; 3]; 3]]) -> Vec<u8> {
        let mut out = Vec::with_capacity(84 + tris.len() * 50);
        // Eighty bytes of arbitrary header — and the word `solid` in it, which
        // is exactly the trap the length test exists to walk past.
        let mut header = [0x20u8; 80];
        header[..5].copy_from_slice(b"solid");
        out.extend_from_slice(&header);
        out.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        for tri in tris {
            out.extend_from_slice(&[0u8; 12]); // the normal, deliberately zero
            for v in tri {
                for a in v {
                    out.extend_from_slice(&a.to_le_bytes());
                }
            }
            out.extend_from_slice(&[0u8; 2]); // attribute byte count
        }
        out
    }

    pub(crate) fn ascii_stl(tris: &[[[f32; 3]; 3]]) -> Vec<u8> {
        let mut out = String::from("solid test\n");
        for tri in tris {
            out.push_str("  facet normal 0 0 0\n    outer loop\n");
            for v in tri {
                out.push_str(&format!("      vertex {} {} {}\n", v[0], v[1], v[2]));
            }
            out.push_str("    endloop\n  endfacet\n");
        }
        out.push_str("endsolid test\n");
        out.into_bytes()
    }

    /// An OBJ with **quad** faces and **negative** indices — the two things
    /// §6 M11 names, in one file.
    pub(crate) fn obj_cube(lo: [f32; 3], hi: [f32; 3]) -> Vec<u8> {
        let c = corners(lo, hi);
        let mut out = String::from("# a cube, written by the test\n");
        for v in c {
            out.push_str(&format!("v {} {} {}\n", v[0], v[1], v[2]));
        }
        const FACES: [[usize; 4]; 6] = [
            [0, 3, 2, 1],
            [4, 5, 6, 7],
            [0, 1, 5, 4],
            [2, 3, 7, 6],
            [0, 4, 7, 3],
            [1, 2, 6, 5],
        ];
        for (i, f) in FACES.iter().enumerate() {
            if i % 2 == 0 {
                // 1-based, positive.
                out.push_str(&format!(
                    "f {} {} {} {}\n",
                    f[0] + 1,
                    f[1] + 1,
                    f[2] + 1,
                    f[3] + 1
                ));
            } else {
                // The same corners counted back from the end of the list.
                out.push_str(&format!(
                    "f {} {} {} {}\n",
                    f[0] as i64 - 8,
                    f[1] as i64 - 8,
                    f[2] as i64 - 8,
                    f[3] as i64 - 8
                ));
            }
        }
        out.into_bytes()
    }

    /// An ASCII PLY of a triangle soup, with a normal per vertex when asked.
    pub(crate) fn ascii_ply(tris: &[[[f32; 3]; 3]], normals: bool) -> Vec<u8> {
        let (verts, faces) = indexed(tris);
        let mut out = String::from("ply\nformat ascii 1.0\n");
        out.push_str(&format!("element vertex {}\n", verts.len()));
        out.push_str("property float x\nproperty float y\nproperty float z\n");
        if normals {
            out.push_str("property float nx\nproperty float ny\nproperty float nz\n");
        }
        out.push_str(&format!("element face {}\n", faces.len()));
        out.push_str("property list uchar int vertex_indices\nend_header\n");
        for v in &verts {
            out.push_str(&format!("{} {} {}", v[0], v[1], v[2]));
            if normals {
                out.push_str(" 0 0 1");
            }
            out.push('\n');
        }
        for f in &faces {
            out.push_str(&format!("3 {} {} {}\n", f[0], f[1], f[2]));
        }
        out.into_bytes()
    }

    /// The same, `binary_little_endian`, with a color property in the middle
    /// that the parser has to read past rather than trip over.
    pub(crate) fn binary_ply(tris: &[[[f32; 3]; 3]]) -> Vec<u8> {
        let (verts, faces) = indexed(tris);
        let mut header = String::from("ply\nformat binary_little_endian 1.0\n");
        header.push_str(&format!("element vertex {}\n", verts.len()));
        header.push_str("property float x\nproperty float y\nproperty float z\n");
        header.push_str("property uchar red\nproperty uchar green\nproperty uchar blue\n");
        header.push_str(&format!("element face {}\n", faces.len()));
        header.push_str("property list uchar uint vertex_indices\nend_header\n");
        let mut out = header.into_bytes();
        for v in &verts {
            for a in v {
                out.extend_from_slice(&a.to_le_bytes());
            }
            out.extend_from_slice(&[10, 20, 30]);
        }
        for f in &faces {
            out.push(3);
            for i in f {
                out.extend_from_slice(&(*i as u32).to_le_bytes());
            }
        }
        out
    }

    /// Fold a triangle soup into (vertices, faces) — the test's own dedup, so
    /// a PLY fixture is a real indexed mesh rather than a soup in disguise.
    fn indexed(tris: &[[[f32; 3]; 3]]) -> (Vec<[f32; 3]>, Vec<[usize; 3]>) {
        let mut verts: Vec<[f32; 3]> = Vec::new();
        let mut faces = Vec::new();
        for tri in tris {
            let mut f = [0usize; 3];
            for (slot, v) in f.iter_mut().zip(tri.iter()) {
                *slot = match verts.iter().position(|w| w == v) {
                    Some(i) => i,
                    None => {
                        verts.push(*v);
                        verts.len() - 1
                    }
                };
            }
            faces.push(f);
        }
        (verts, faces)
    }

    /// A 3MF: the XML part, zipped. `stored` picks between the two methods a
    /// zip entry can use, both of which real writers emit.
    pub(crate) fn three_mf(
        tris: &[[[f32; 3]; 3]],
        unit: &str,
        transform: Option<&str>,
        stored: bool,
    ) -> Vec<u8> {
        let (verts, faces) = indexed(tris);
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <model unit=\"{unit}\" xml:lang=\"en-US\">\n<resources>\n\
             <object id=\"1\" type=\"model\">\n<mesh>\n<vertices>\n"
        );
        for v in &verts {
            xml.push_str(&format!(
                "<vertex x=\"{}\" y=\"{}\" z=\"{}\" />\n",
                v[0], v[1], v[2]
            ));
        }
        xml.push_str("</vertices>\n<triangles>\n");
        for f in &faces {
            xml.push_str(&format!(
                "<triangle v1=\"{}\" v2=\"{}\" v3=\"{}\" />\n",
                f[0], f[1], f[2]
            ));
        }
        xml.push_str("</triangles>\n</mesh>\n</object>\n</resources>\n<build>\n");
        match transform {
            Some(t) => xml.push_str(&format!("<item objectid=\"1\" transform=\"{t}\" />\n")),
            None => xml.push_str("<item objectid=\"1\" />\n"),
        }
        xml.push_str("</build>\n</model>\n");
        zip_of(
            &[
                ("[Content_Types].xml", b"<Types/>".to_vec()),
                ("3D/3dmodel.model", xml.into_bytes()),
            ],
            stored,
        )
    }

    /// A minimal zip. Enough of the format for `zip_entry` to be exercised
    /// against both compression methods and a multi-entry directory.
    fn zip_of(entries: &[(&str, Vec<u8>)], stored: bool) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut directory: Vec<u8> = Vec::new();
        let mut count = 0u16;
        for (name, data) in entries {
            let local = out.len() as u32;
            let (method, payload) = if stored {
                (0u16, data.clone())
            } else {
                (8u16, miniz_oxide::deflate::compress_to_vec(data, 6))
            };
            let crc = 0u32; // never checked — `zip_entry` reads, it does not verify
            for chunk in [
                b"PK\x03\x04".as_slice(),
                &20u16.to_le_bytes(),
                &0u16.to_le_bytes(),
                &method.to_le_bytes(),
                &0u16.to_le_bytes(),
                &0u16.to_le_bytes(),
                &crc.to_le_bytes(),
                &(payload.len() as u32).to_le_bytes(),
                &(data.len() as u32).to_le_bytes(),
                &(name.len() as u16).to_le_bytes(),
                &0u16.to_le_bytes(),
            ] {
                out.extend_from_slice(chunk);
            }
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&payload);

            for chunk in [
                b"PK\x01\x02".as_slice(),
                &20u16.to_le_bytes(),
                &20u16.to_le_bytes(),
                &0u16.to_le_bytes(),
                &method.to_le_bytes(),
                &0u16.to_le_bytes(),
                &0u16.to_le_bytes(),
                &crc.to_le_bytes(),
                &(payload.len() as u32).to_le_bytes(),
                &(data.len() as u32).to_le_bytes(),
                &(name.len() as u16).to_le_bytes(),
                &0u16.to_le_bytes(),
                &0u16.to_le_bytes(),
                &0u16.to_le_bytes(),
                &0u16.to_le_bytes(),
                &0u32.to_le_bytes(),
                &local.to_le_bytes(),
            ] {
                directory.extend_from_slice(chunk);
            }
            directory.extend_from_slice(name.as_bytes());
            count += 1;
        }
        let dir_at = out.len() as u32;
        let dir_len = directory.len() as u32;
        out.extend_from_slice(&directory);
        for chunk in [
            b"PK\x05\x06".as_slice(),
            &0u16.to_le_bytes(),
            &0u16.to_le_bytes(),
            &count.to_le_bytes(),
            &count.to_le_bytes(),
            &dir_len.to_le_bytes(),
            &dir_at.to_le_bytes(),
            &0u16.to_le_bytes(),
        ] {
            out.extend_from_slice(chunk);
        }
        out
    }

    // ── The rules ──────────────────────────────────────────────────────────

    /// The one number every other number in the panel is checked against: a
    /// 20 mm cube is 8000 mm³, and 8 cm³ of PLA is 9.92 g.
    #[test]
    fn a_cube_measures_the_size_the_volume_and_the_weight() {
        let mesh = parse_stl(&binary_stl(&cube_triangles([0.0; 3], [20.0; 3]))).expect("stl");
        let stats = mesh.stats();
        assert_eq!(stats.triangles, 12);
        // Eight corners, not thirty-six: the dedup is what makes the rest of
        // these assertions answerable.
        assert_eq!(stats.vertices, 8);
        assert_eq!(stats.size_mm, [20.0, 20.0, 20.0]);
        assert!(stats.watertight);
        let volume = stats.volume_mm3.expect("watertight, so a volume");
        assert!((volume - 8000.0).abs() < 1e-3, "{volume}");
        let grams = stats.weight_g(PLA_DENSITY).expect("a weight");
        assert!((grams - 9.92).abs() < 1e-6, "{grams}");
        let petg = stats.weight_g(PETG_DENSITY).expect("a weight");
        assert!((petg - 10.16).abs() < 1e-6, "{petg}");
    }

    /// The same cube offset from the origin: the signed-tetrahedron sum is
    /// taken about the origin, and a part authored on a plate at x = 100 must
    /// not weigh five times what it does at the origin.
    #[test]
    fn the_volume_does_not_depend_on_where_the_model_sits() {
        let near = parse_stl(&binary_stl(&cube_triangles([0.0; 3], [20.0; 3]))).expect("stl");
        let far = parse_stl(&binary_stl(&cube_triangles(
            [100.0, 60.0, 0.0],
            [120.0, 80.0, 20.0],
        )))
        .expect("stl");
        let (a, b) = (
            near.stats().volume_mm3.expect("near"),
            far.stats().volume_mm3.expect("far"),
        );
        assert!((a - b).abs() < 1e-2, "{a} vs {b}");
    }

    /// A tetrahedron with legs of 10 is 1000/6 mm³, and it is four triangles
    /// with four corners — the smallest closed thing there is.
    #[test]
    fn a_tetrahedron_is_a_sixth_of_its_box() {
        let mesh = parse_stl(&ascii_stl(&tetrahedron())).expect("ascii stl");
        let stats = mesh.stats();
        assert_eq!(stats.triangles, 4);
        assert_eq!(stats.vertices, 4);
        assert!(stats.watertight);
        let volume = stats.volume_mm3.expect("closed");
        assert!((volume - 1000.0 / 6.0).abs() < 1e-3, "{volume}");
    }

    /// A sphere approximated finely enough lands on 4/3 π r³ — the check that
    /// the volume sum is a volume rather than a number that happens to be
    /// right for boxes.
    #[test]
    fn a_faceted_sphere_approaches_the_analytic_volume() {
        let r = 10.0f32;
        let (rings, segments) = (64usize, 128usize);
        // The rings are computed **once** and indexed, rather than evaluated
        // per triangle: two calls to `cos` for the same angle are two f32s
        // that may differ in the last bit, and a seam of near-coincident
        // vertices is exactly the thing the dedup cannot fold together.
        let ring: Vec<Vec<[f32; 3]>> = (0..=rings)
            .map(|i| {
                let theta = std::f32::consts::PI * i as f32 / rings as f32;
                (0..segments)
                    .map(|j| {
                        // The poles are written down rather than computed:
                        // `sin(PI)` in f32 is 8.7e-8, not zero, so the south
                        // pole would otherwise be 128 near-coincident points
                        // that no dedup is allowed to fold together.
                        if i == 0 {
                            return [0.0, 0.0, r];
                        }
                        if i == rings {
                            return [0.0, 0.0, -r];
                        }
                        let phi = std::f32::consts::TAU * j as f32 / segments as f32;
                        [
                            r * theta.sin() * phi.cos(),
                            r * theta.sin() * phi.sin(),
                            r * theta.cos(),
                        ]
                    })
                    .collect()
            })
            .collect();
        let mut tris = Vec::new();
        for i in 0..rings {
            for j in 0..segments {
                let k = (j + 1) % segments;
                let (a, b, c, d) = (ring[i][j], ring[i + 1][j], ring[i + 1][k], ring[i][k]);
                // The two polar rings are single points, so one of each pair
                // is a triangle with no area — and a mesh with degenerate
                // triangles in it is not watertight by this module's own
                // definition, which is the honest answer.
                if i + 1 < rings {
                    tris.push([a, b, c]);
                }
                if i > 0 {
                    tris.push([a, c, d]);
                }
            }
        }
        let mesh = parse_stl(&binary_stl(&tris)).expect("stl");
        assert!(mesh.is_watertight());
        let volume = mesh.stats().volume_mm3.expect("closed");
        let analytic = 4.0 / 3.0 * std::f64::consts::PI * 1000.0;
        // A faceted sphere is inscribed, so it is always a little *under*.
        let error = (analytic - volume) / analytic;
        assert!((0.0..0.002).contains(&error), "{volume} vs {analytic}");
    }

    /// One quad, open on every edge: not watertight, and therefore no volume
    /// at all rather than a number.
    #[test]
    fn an_open_quad_is_not_watertight_and_claims_no_volume() {
        let quad = [
            [[0.0f32, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]],
            [[0.0f32, 0.0, 0.0], [10.0, 10.0, 0.0], [0.0, 10.0, 0.0]],
        ];
        let mesh = parse_stl(&binary_stl(&quad)).expect("stl");
        let stats = mesh.stats();
        assert_eq!(stats.triangles, 2);
        assert!(!stats.watertight);
        assert!(stats.volume_mm3.is_none());
        assert!(stats.weight_g(PLA_DENSITY).is_none());
        assert_eq!(stats.size_mm, [10.0, 10.0, 0.0]);
    }

    /// A cube missing one face is the realistic failure — closed everywhere
    /// except along four edges, which a per-triangle check would miss.
    #[test]
    fn a_cube_with_a_hole_in_it_is_not_watertight() {
        let mut tris = cube_triangles([0.0; 3], [10.0; 3]);
        tris.truncate(10);
        let mesh = parse_stl(&binary_stl(&tris)).expect("stl");
        assert!(!mesh.is_watertight());
        assert!(mesh.stats().volume_mm3.is_none());
    }

    /// **A corner an ULP away is the same corner.**
    ///
    /// This is the shape of every real STL that ever reported "not watertight"
    /// wrongly: a part whose faces were written by two different calculations,
    /// so the corner they share comes out one bit apart in the file. An exact
    /// key sees eight vertices become sixteen, every edge counted once instead
    /// of twice, and calls a solid printable part open — which is the one
    /// number in the `i` bar somebody would act on.
    #[test]
    fn corners_a_hair_apart_are_welded_into_one() {
        let mut tris = cube_triangles([0.0; 3], [10.0; 3]);
        // Nudge every corner sitting on the far face by the smallest step an
        // f32 has there — a tenth of a *micron* is still a thousand of these.
        let nudge = |v: f32| {
            if v == 10.0 {
                f32::from_bits(v.to_bits() + 1)
            } else {
                v
            }
        };
        for tri in tris.iter_mut().skip(6) {
            for p in tri.iter_mut() {
                *p = [nudge(p[0]), nudge(p[1]), nudge(p[2])];
            }
        }
        let mesh = parse_stl(&binary_stl(&tris)).expect("stl");
        assert_eq!(mesh.positions.len(), 8, "welded back into one cube");
        assert!(mesh.is_watertight());
        let volume = mesh.stats().volume_mm3.expect("a volume");
        assert!((volume - 1000.0).abs() < 0.01, "{volume}");

        // …and the lattice is far too fine to weld two corners anybody meant
        // to be apart: a hundredth of a millimeter is a distance a printer can
        // very nearly resolve, and it stays two vertices.
        let apart = [[[0.0f32, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 0.01, 0.0]]];
        let mesh = parse_stl(&binary_stl(&apart)).expect("stl");
        assert_eq!(mesh.positions.len(), 3);
    }

    /// A binary STL whose eighty free bytes begin with `solid` is still
    /// binary — the trap the length test exists for.
    #[test]
    fn a_binary_stl_that_says_solid_is_read_as_binary() {
        let bytes = binary_stl(&cube_triangles([0.0; 3], [1.0; 3]));
        assert!(bytes.starts_with(b"solid"));
        assert_eq!(parse_stl(&bytes).expect("stl").triangle_count(), 12);
    }

    /// The four formats agree about the same cube, down to the vertex count.
    #[test]
    fn every_format_reads_the_same_cube() {
        let tris = cube_triangles([0.0; 3], [20.0; 3]);
        let files: [(&str, Vec<u8>); 6] = [
            ("stl binary", binary_stl(&tris)),
            ("stl ascii", ascii_stl(&tris)),
            ("obj", obj_cube([0.0; 3], [20.0; 3])),
            ("ply ascii", ascii_ply(&tris, false)),
            ("ply binary", binary_ply(&tris)),
            ("3mf", three_mf(&tris, "millimeter", None, false)),
        ];
        for (name, bytes) in files {
            let mesh = match name {
                "stl binary" | "stl ascii" => parse_stl(&bytes),
                "obj" => parse_obj(&bytes),
                "ply ascii" | "ply binary" => parse_ply(&bytes),
                _ => parse_3mf(&bytes),
            }
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            let stats = mesh.stats();
            assert_eq!(stats.triangles, 12, "{name}");
            assert_eq!(stats.vertices, 8, "{name}");
            assert_eq!(stats.size_mm, [20.0, 20.0, 20.0], "{name}");
            assert!(stats.watertight, "{name}");
            let volume = stats.volume_mm3.unwrap_or_default();
            assert!((volume - 8000.0).abs() < 1e-2, "{name}: {volume}");
            assert_eq!(mesh.normals.len(), mesh.positions.len(), "{name}");
        }
    }

    /// A 3MF that says inch is a 3MF in inches, and it says so in [`Units`].
    #[test]
    fn a_3mf_is_scaled_by_the_unit_it_declares() {
        let tris = cube_triangles([0.0; 3], [1.0; 3]);
        let mesh = parse_3mf(&three_mf(&tris, "inch", None, false)).expect("3mf");
        assert_eq!(mesh.units, Units::Declared("inch"));
        let size = mesh.stats().size_mm;
        for a in size {
            assert!((a - 25.4).abs() < 1e-3, "{size:?}");
        }
        // …and one that says nothing at all is millimeters, which is both the
        // spec's default and the assumption every other format gets.
        let mm = parse_3mf(&three_mf(&tris, "millimeter", None, true)).expect("stored 3mf");
        assert_eq!(mm.stats().size_mm, [1.0, 1.0, 1.0]);
        assert_eq!(
            parse_stl(&binary_stl(&tris)).expect("stl").units,
            Units::AssumedMm
        );
    }

    /// A build item's transform places the object — a part authored at the
    /// origin and built at (100, 50, 0) is a part at (100, 50, 0).
    #[test]
    fn a_3mf_build_item_moves_the_object() {
        let tris = cube_triangles([0.0; 3], [10.0; 3]);
        let moved = parse_3mf(&three_mf(
            &tris,
            "millimeter",
            Some("1 0 0 0 1 0 0 0 1 100 50 0"),
            false,
        ))
        .expect("3mf");
        let (lo, hi) = moved.bounds().expect("bounds");
        assert_eq!(lo, [100.0, 50.0, 0.0]);
        assert_eq!(hi, [110.0, 60.0, 10.0]);
        // The volume is unmoved by moving it.
        assert!((moved.stats().volume_mm3.unwrap_or_default() - 1000.0).abs() < 1e-2);
    }

    /// Both compression methods a zip entry can use.
    #[test]
    fn a_3mf_part_reads_stored_and_deflated_alike() {
        let tris = cube_triangles([0.0; 3], [10.0; 3]);
        for stored in [true, false] {
            let bytes = three_mf(&tris, "millimeter", None, stored);
            let mesh = parse_3mf(&bytes).unwrap_or_else(|e| panic!("stored={stored}: {e}"));
            assert_eq!(mesh.triangle_count(), 12, "stored={stored}");
        }
    }

    /// Faces with four corners are fanned, and negative indices count back
    /// from the end — the two things §6 M11 asks the OBJ reader for.
    #[test]
    fn an_obj_fans_quads_and_counts_backwards() {
        let mesh = parse_obj(&obj_cube([0.0; 3], [2.0; 3])).expect("obj");
        assert_eq!(mesh.triangle_count(), 12);
        assert!(mesh.is_watertight());

        // A face named entirely with negative indices is the same triangle as
        // one named positively.
        let a = parse_obj(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n").expect("obj");
        let b = parse_obj(b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf -3 -2 -1\n").expect("obj");
        assert_eq!(a.indices, b.indices);
        assert_eq!(a.positions, b.positions);
    }

    /// A PLY that carries its own normals keeps them; one that does not gets
    /// the angle-weighted ones, and both are unit length.
    #[test]
    fn ply_normals_are_taken_when_given_and_computed_when_not() {
        let tris = cube_triangles([0.0; 3], [4.0; 3]);
        let given = parse_ply(&ascii_ply(&tris, true)).expect("ply");
        for n in &given.normals {
            assert_eq!(*n, [0.0, 0.0, 1.0], "the file said so");
        }
        let computed = parse_ply(&ascii_ply(&tris, false)).expect("ply");
        for n in &computed.normals {
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            assert!((len - 1.0).abs() < 1e-4, "{n:?}");
        }
        // A cube's corner normal points diagonally out of the corner, and each
        // component has the same magnitude by symmetry.
        let corner = computed
            .positions
            .iter()
            .position(|p| *p == [0.0, 0.0, 0.0])
            .expect("the origin corner");
        let n = computed.normals[corner];
        assert!(n.iter().all(|a| (a.abs() - 0.577).abs() < 0.01), "{n:?}");
    }

    /// The angle weighting is the thing being claimed, so it is checked where
    /// it differs from a plain average: a corner where one large triangle
    /// meets two slivers must lean towards the large one.
    #[test]
    fn a_vertex_normal_is_weighted_by_the_angle_at_the_corner() {
        // A fan around the origin in the z = 0 plane, tilted: one triangle
        // facing +z over a quarter turn, two facing +x over a sliver each.
        let apex = [0.0f32, 0.0, 0.0];
        let wide = [[apex, [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]]];
        let mut tris = wide.to_vec();
        // Two thin triangles in the x = 0 plane (normal along +x).
        tris.push([apex, [0.0, 0.0, 10.0], [0.0, 0.2, 10.0]]);
        tris.push([apex, [0.0, 0.2, 10.0], [0.0, 0.4, 10.0]]);
        let mesh = parse_stl(&binary_stl(&tris)).expect("stl");
        let at = mesh
            .positions
            .iter()
            .position(|p| *p == apex)
            .expect("the apex");
        let n = mesh.normals[at];
        // The quarter turn outvotes the two slivers: the z component wins.
        assert!(n[2].abs() > n[0].abs() * 3.0, "{n:?}");
    }

    /// The routing rule of §6 M11, in both directions.
    #[test]
    fn a_mesh_is_recognized_by_magic_where_it_has_any_and_by_name_where_it_has_none() {
        use std::path::Path;
        // PLY names itself, under any extension at all.
        assert_eq!(
            sniff(b"ply\nformat ascii 1.0\n", Path::new("mystery.dat")),
            Some(ModelFormat::Ply)
        );
        // A 3MF is a zip whose head names the part.
        let mf = three_mf(
            &cube_triangles([0.0; 3], [1.0; 3]),
            "millimeter",
            None,
            true,
        );
        assert_eq!(
            sniff(&mf, Path::new("part.zip")),
            Some(ModelFormat::ThreeMf)
        );
        assert_eq!(
            sniff(&mf, Path::new("part.3mf")),
            Some(ModelFormat::ThreeMf)
        );
        // STL and OBJ have nothing to sniff, so the name is the whole answer.
        assert_eq!(
            sniff(b"\x00\x01\x02", Path::new("part.stl")),
            Some(ModelFormat::Stl)
        );
        assert_eq!(
            sniff(b"# blender\n", Path::new("part.obj")),
            Some(ModelFormat::Obj)
        );
        assert_eq!(
            sniff(b"# blender\n", Path::new("part.OBJ")),
            Some(ModelFormat::Obj)
        );
        // …and nothing else is a mesh.
        assert_eq!(
            sniff(b"solid but a text file\n", Path::new("notes.txt")),
            None
        );
        assert_eq!(sniff(b"", Path::new("part.gcode")), None);
    }

    /// A byte order this module cannot check against a real file is refused by
    /// name rather than read as though it were the other one.
    #[test]
    fn a_big_endian_ply_is_refused_in_words() {
        let err =
            parse_ply(b"ply\nformat binary_big_endian 1.0\nend_header\n").expect_err("refused");
        assert!(matches!(err, DocError::Refused(_)), "{err:?}");
        assert!(err.to_string().contains("binary_big_endian"), "{err}");
    }

    /// Nothing in here may panic on a file that is not what it says it is.
    #[test]
    fn malformed_files_come_back_as_errors_not_panics() {
        assert!(parse_ply(b"ply\n").is_err());
        assert!(parse_3mf(b"PK\x03\x04 not really").is_err());
        // A binary STL claiming four billion triangles is 200 GB of file that
        // is not there, and it must fall through to the text reader and find
        // nothing rather than allocate.
        let mut lying = vec![0u8; 84];
        lying[80..84].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_stl(&lying).expect("stl").triangle_count(), 0);
        // An empty everything.
        assert_eq!(parse_obj(b"").expect("obj").triangle_count(), 0);
        assert_eq!(parse_stl(b"").expect("stl").triangle_count(), 0);
    }

    /// A central directory entry cut off after its signature, with an end
    /// record pointing at it: 26 bytes that used to index past the end.
    #[test]
    fn a_26_byte_3mf_is_an_error() {
        let mut bytes = b"PK\x01\x02".to_vec();
        bytes.extend_from_slice(b"PK\x05\x06");
        bytes.extend_from_slice(&[0, 0, 0, 0]); // disk numbers
        bytes.extend_from_slice(&1u16.to_le_bytes()); // entries on this disk
        bytes.extend_from_slice(&1u16.to_le_bytes()); // entries in all
        bytes.extend_from_slice(&46u32.to_le_bytes()); // directory size
        bytes.extend_from_slice(&0u32.to_le_bytes()); // directory offset
        bytes.extend_from_slice(&0u16.to_le_bytes()); // comment length
        assert_eq!(bytes.len(), 26);
        assert!(parse_3mf(&bytes).is_err());
    }

    /// An element with no properties takes no bytes per row, so a huge row
    /// count used to loop for as long as it claimed.
    #[test]
    fn a_ply_element_of_empty_rows_is_an_error() {
        let mut bytes = binary_ply(&tetrahedron());
        let at = bytes
            .windows(10)
            .position(|w| w == b"end_header")
            .expect("header");
        bytes.splice(at..at, b"element nothing 4294967295\n".iter().copied());
        let started = std::time::Instant::now();
        let err = parse_ply(&bytes).expect_err("refused");
        assert!(err.to_string().contains("nothing in them"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    /// A list count is a whole number no larger than what is left of the
    /// file; `1e30` used to be read as a float and cast.
    #[test]
    fn a_ply_list_count_of_1e30_is_an_error() {
        let bytes = b"ply\nformat ascii 1.0\nelement vertex 3\n\
            property float x\nproperty float y\nproperty float z\n\
            element face 1\nproperty list uchar int vertex_indices\nend_header\n\
            0 0 0\n1 0 0\n0 1 0\n1e30 0 1 2\n";
        let err = parse_ply(bytes).expect_err("refused");
        assert!(err.to_string().contains("bad list count"), "{err}");
    }

    /// The fixtures on disk (§8) are what the app opens, and they are the
    /// shapes the tests above build — so the zoo pins the numbers rather than
    /// only the fact that the files parse.
    #[test]
    fn the_model_fixtures_are_the_meshes_they_claim_to_be() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
        for (name, triangles, size, watertight) in [
            ("y-cube-20mm.stl", 12usize, [20.0f32, 20.0, 20.0], true),
            ("z-tetra.obj", 4, [10.0, 10.0, 10.0], true),
            ("za-pyramid.ply", 6, [30.0, 30.0, 24.0], true),
            ("zb-plate.3mf", 12, [25.4, 12.7, 6.35], true),
        ] {
            let mesh = load(&dir.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            let stats = mesh.stats();
            assert_eq!(stats.triangles, triangles, "{name}");
            assert_eq!(stats.watertight, watertight, "{name}");
            for (got, want) in stats.size_mm.iter().zip(size.iter()) {
                assert!((got - want).abs() < 0.01, "{name}: {:?}", stats.size_mm);
            }
        }
    }
}
