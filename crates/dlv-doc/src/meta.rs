//! Everything the info panel (`i`, §5) shows about a file, gathered
//! headlessly so the app layer only has to lay it out.
//!
//! This is not in §3's file list for `dlv-doc`; it is here rather than in
//! `dlv-app/ui/info.rs` because it is all *file* knowledge — format, EXIF,
//! stat — and because `kamadak-exif` is already a `dlv-doc` dependency. The
//! panel that draws it stays in the app layer.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::classify::{sniff, DocKind, Family};

/// One labelled row of the info panel.
pub type Row = (String, String);

/// A file's metadata, ready to render.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub path: PathBuf,
    pub file_name: String,
    /// Human format name ("PNG", "JPEG", "AVIF"), or the codec for A/V.
    pub format: String,
    pub size_bytes: u64,
    pub dimensions: Option<(u32, u32)>,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    /// Selected EXIF fields, in the order they should be shown. Empty when the
    /// file carries none, which is most files.
    pub exif: Vec<Row>,
}

impl Meta {
    /// Gather what can be known without decoding. `dimensions` comes from the
    /// app layer, which already has the decoded frame; passing `None` simply
    /// omits that row.
    pub fn read(path: &Path, kind: Option<DocKind>, dimensions: Option<(u32, u32)>) -> Meta {
        let stat = std::fs::metadata(path).ok();
        Meta {
            path: path.to_path_buf(),
            file_name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            format: describe_format(path, kind),
            size_bytes: stat.as_ref().map(|m| m.len()).unwrap_or(0),
            dimensions,
            modified: stat.as_ref().and_then(|m| m.modified().ok()),
            created: stat.as_ref().and_then(|m| m.created().ok()),
            exif: read_exif_summary(path),
        }
    }

    /// The panel's rows, already formatted. Empty values are dropped rather
    /// than shown blank.
    pub fn rows(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        rows.push(("Format".into(), self.format.clone()));
        if let Some((w, h)) = self.dimensions {
            rows.push(("Dimensions".into(), format!("{w} × {h}")));
            rows.push(("Pixels".into(), format!("{} MP", megapixels(w, h))));
        }
        rows.push(("Size".into(), human_size(self.size_bytes)));
        if let Some(t) = self.modified {
            rows.push(("Modified".into(), format_time(t)));
        }
        if let Some(t) = self.created {
            rows.push(("Created".into(), format_time(t)));
        }
        rows.extend(self.exif.iter().cloned());
        rows
    }
}

fn megapixels(w: u32, h: u32) -> String {
    let mp = (w as f64 * h as f64) / 1_000_000.0;
    if mp < 10.0 {
        format!("{mp:.1}")
    } else {
        format!("{}", mp.round() as u64)
    }
}

/// Binary-prefix sizes with the unit people actually recognize. 1 decimal
/// below 10 units, none above — the same rule the dimension row uses.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

fn describe_format(path: &Path, kind: Option<DocKind>) -> String {
    let family = sniff_path(path);
    let base = match family {
        Family::Png => "PNG",
        Family::Jpeg => "JPEG",
        Family::Webp => "WebP",
        Family::Gif => "GIF",
        Family::Avif => "AVIF / HEIF",
        Family::Bmp => "BMP",
        Family::Tiff => "TIFF",
        Family::Pdf => "PDF",
        Family::Svg => "SVG",
        Family::Unknown => "",
    };
    // A recognized container plus "animated" is the whole story for a still;
    // anything else is worth asking ffmpeg about, once.
    if !base.is_empty() {
        return match kind {
            Some(DocKind::AnimatedStill) => format!("{base} (animated)"),
            _ => base.to_string(),
        };
    }
    match dv_media::probe(path) {
        Ok(info) => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(v) = info.video_codec.as_ref() {
                parts.push(v.to_uppercase());
            }
            if let Some(a) = info.audio_codec.as_ref() {
                parts.push(a.to_uppercase());
            }
            if parts.is_empty() {
                "unknown".to_string()
            } else {
                parts.join(" / ")
            }
        }
        Err(_) => "unknown".to_string(),
    }
}

/// The container family of a file on disk. `classify::sniff` works on bytes;
/// this is the "and read them for me" convenience the info panel wants.
pub fn sniff_path(path: &Path) -> Family {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return Family::Unknown;
    };
    let mut buf = [0u8; 512];
    let n = f.read(&mut buf).unwrap_or(0);
    sniff(&buf[..n], path)
}

/// The EXIF fields worth a line in a quick-look panel: what took the picture,
/// and how. Anything absent is simply skipped.
fn read_exif_summary(path: &Path) -> Vec<Row> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = std::io::BufReader::new(file);
    let Ok(exif) = exif::Reader::new().read_from_container(&mut reader) else {
        return Vec::new();
    };

    const FIELDS: &[(exif::Tag, &str)] = &[
        (exif::Tag::Make, "Camera"),
        (exif::Tag::Model, "Model"),
        (exif::Tag::LensModel, "Lens"),
        (exif::Tag::FNumber, "Aperture"),
        (exif::Tag::ExposureTime, "Shutter"),
        (exif::Tag::PhotographicSensitivity, "ISO"),
        (exif::Tag::FocalLength, "Focal length"),
        (exif::Tag::DateTimeOriginal, "Taken"),
        (exif::Tag::Orientation, "Orientation"),
    ];

    let mut rows = Vec::new();
    for (tag, label) in FIELDS {
        let Some(field) = exif
            .get_field(*tag, exif::In::PRIMARY)
            .or_else(|| exif.get_field(*tag, exif::In::THUMBNAIL))
        else {
            continue;
        };
        // `display_value` already renders rationals as "f/2.8" and "1/250".
        let value = field.display_value().with_unit(&exif).to_string();
        let value = value.trim().trim_matches('"').to_string();
        if value.is_empty() {
            continue;
        }
        rows.push((label.to_string(), value));
    }
    rows
}

/// `SystemTime` → "2026-08-05 14:32", in local time.
pub fn format_time(t: SystemTime) -> String {
    let Ok(dur) = t.duration_since(SystemTime::UNIX_EPOCH) else {
        return "—".to_string();
    };
    format_unix_secs(dur.as_secs() as i64 + local_offset_secs())
}

/// The machine's UTC offset in seconds, resolved once by asking `date`.
///
/// Zero-dependency is a project rule and time zones are not something to
/// hand-roll from `/etc/localtime`; one `date +%z` on the first info-panel
/// open is cheaper than a `chrono`/`jiff` dependency and cannot drift from
/// what the rest of the system believes. A failure just means UTC.
fn local_offset_secs() -> i64 {
    use std::sync::OnceLock;
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let Ok(out) = std::process::Command::new("date").arg("+%z").output() else {
            return 0;
        };
        parse_utc_offset(String::from_utf8_lossy(&out.stdout).trim()).unwrap_or(0)
    })
}

/// "+0200" / "-0530" → seconds.
fn parse_utc_offset(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours: i64 = s.get(1..3)?.parse().ok()?;
    let minutes: i64 = s.get(3..5)?.parse().ok()?;
    Some(sign * (hours * 3600 + minutes * 60))
}

/// Civil date from a Unix timestamp — Howard Hinnant's `civil_from_days`,
/// which is exact for every date this will ever see and is about fifteen lines.
fn format_unix_secs(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute) = (rem / 3600, (rem % 3600) / 60);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_the_way_people_say_them() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024 * 3 / 2), "1.5 MB");
        assert_eq!(human_size(1024 * 1024 * 42), "42 MB");
    }

    #[test]
    fn unix_timestamps_render_as_civil_dates() {
        // 2026-08-05T14:32:00Z = 1785940320 (checked against `date -u`)
        assert_eq!(format_unix_secs(1_785_940_320), "2026-08-05 14:32");
        assert_eq!(format_unix_secs(0), "1970-01-01 00:00");
        // A leap day, to exercise the era math.
        assert_eq!(format_unix_secs(1_709_164_800), "2024-02-29 00:00");
    }

    #[test]
    fn utc_offsets_parse_both_ways() {
        assert_eq!(parse_utc_offset("+0000"), Some(0));
        assert_eq!(parse_utc_offset("+0200"), Some(7200));
        assert_eq!(parse_utc_offset("-0530"), Some(-19800));
        assert_eq!(parse_utc_offset("nope"), None);
        assert_eq!(parse_utc_offset(""), None);
    }

    #[test]
    fn a_png_reports_its_format_and_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("swatch.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .expect("write png");

        let meta = Meta::read(&path, Some(DocKind::Still), Some((4, 2)));
        assert_eq!(meta.format, "PNG");
        assert_eq!(meta.file_name, "swatch.png");
        assert!(meta.size_bytes > 0);
        let rows = meta.rows();
        assert!(rows.iter().any(|(k, v)| k == "Dimensions" && v == "4 × 2"));
        assert!(rows.iter().any(|(k, _)| k == "Modified"));
    }

    #[test]
    fn an_animated_container_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("loop.gif");
        std::fs::write(&path, b"GIF89a\0\0\0\0").expect("write");
        let meta = Meta::read(&path, Some(DocKind::AnimatedStill), None);
        assert_eq!(meta.format, "GIF (animated)");
    }
}
