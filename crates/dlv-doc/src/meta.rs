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

/// The mark on a **modification** time, when a file's two stamps differ: a
/// clockwise open-circle arrow, which already means "revised" wherever it
/// appears.
///
/// **One mark, not two.** The creation date is left bare, because it is the
/// same thing the single-stamp case already prints — *the file's date* — and
/// this says "…and it was changed again here". Marking both would mean picking
/// a second symbol that sits beside this one at the same weight, and egui has
/// no such pair: the handful of marks its font can draw at all come from an
/// icon fallback face whose rings and asterisks are far heavier than its
/// arrows, so any pairing reads as one bold blob next to one hairline. One
/// mark also means one thing to learn.
///
/// Public so the app layer's glyph-coverage test can check it against the font
/// it will be drawn in — a missing glyph here is a tofu box on the info bar,
/// which is what this replaced.
pub const EDITED_MARK: &str = "\u{21BB}";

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

    /// The dates, the way the info bar says them: a short human line, and the
    /// raw timestamps behind it for the tooltip.
    ///
    /// Created and modified are usually the same moment, and printing one
    /// instant twice is the info panel's oldest piece of noise — so when they
    /// agree to the minute there is **one bare date and no mark at all**, and
    /// when they do not the second one wears [`EDITED_MARK`]. A lone date
    /// carrying a symbol would be asking the reader to decode something that
    /// had nothing to distinguish it from.
    pub fn dates(&self) -> Option<(String, String)> {
        let (c, m) = (self.created, self.modified);
        match (c, m) {
            (None, None) => None,
            (Some(t), None) | (None, Some(t)) => Some((friendly_time(t), format_time(t))),
            (Some(c), Some(m)) => {
                if format_time(c) == format_time(m) {
                    Some((friendly_time(m), format_time(m)))
                } else {
                    // Marked, not spelled out. `created`/`edited` in words was
                    // twelve characters of label on a bar whose whole job is
                    // to be glanceable, and it made the uncommon case the
                    // longest thing on the line. The mark is the same bargain
                    // the toolbar makes — a picture on the thing, its name in
                    // the tooltip — and the tooltip is the second string here.
                    Some((
                        format!("{} · {EDITED_MARK} {}", friendly_time(c), friendly_time(m)),
                        format!("Created {}  ·  Modified {}", format_time(c), format_time(m)),
                    ))
                }
            }
        }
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

/// The same instant, the way a person would say it: today is a time of day,
/// and anything older is a date with no time on it at all.
///
/// A screenshot taken four minutes ago and one taken last September are two
/// different questions — "when today" and "which day" — and a fixed
/// `2026-08-05 14:32` answers neither without being read character by
/// character. The raw stamp is still one hover away (`Meta::dates`).
pub fn friendly_time(t: SystemTime) -> String {
    let Ok(dur) = t.duration_since(SystemTime::UNIX_EPOCH) else {
        return "—".to_string();
    };
    let local = dur.as_secs() as i64 + local_offset_secs();
    let now_local = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 + local_offset_secs())
        .unwrap_or(local);
    if local.div_euclid(86_400) == now_local.div_euclid(86_400) {
        clock_time(local)
    } else {
        civil_date(local)
    }
}

/// `4:21pm`, in local time — no leading zero, no seconds, no space.
fn clock_time(local_secs: i64) -> String {
    let rem = local_secs.rem_euclid(86_400);
    let (h24, minute) = (rem / 3600, (rem % 3600) / 60);
    let suffix = if h24 < 12 { "am" } else { "pm" };
    let h12 = match h24 % 12 {
        0 => 12,
        h => h,
    };
    format!("{h12}:{minute:02}{suffix}")
}

/// `Sept 15, 2025` — AP-style month abbreviations, which is how the months
/// with short names are written out in full and the long ones are not.
fn civil_date(local_secs: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "June", "July", "Aug", "Sept", "Oct", "Nov", "Dec",
    ];
    let (y, m, d) = civil_from_secs(local_secs);
    let name = MONTHS[(m as usize).clamp(1, 12) - 1];
    format!("{name} {d}, {y}")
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
    let rem = secs.rem_euclid(86_400);
    let (hour, minute) = (rem / 3600, (rem % 3600) / 60);
    let (y, m, d) = civil_from_secs(secs);
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}

/// `(year, month, day)` for a Unix timestamp.
///
/// Public because it is the crate's only civil calendar and the app layer needs
/// one too: a signature adopted today wears the date it was adopted
/// (`dlv-app/ui/signature.rs`). Two copies of era arithmetic is exactly the
/// kind of duplication that is worth a shared home — it is not obvious, it is
/// not short, and a divergence between the two would be a wrong date nobody
/// would ever look for.
pub fn civil_from_secs(secs: i64) -> (i64, i64, i64) {
    let days = secs.div_euclid(86_400);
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
    (y, m, d)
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

    /// The bar's reading of the same instants: a clock for today, a date for
    /// anything else, and no time on the date at all.
    #[test]
    fn friendly_times_are_a_clock_today_and_a_date_otherwise() {
        assert_eq!(clock_time(16 * 3600 + 21 * 60), "4:21pm");
        assert_eq!(clock_time(0), "12:00am");
        assert_eq!(clock_time(12 * 3600), "12:00pm");
        assert_eq!(clock_time(9 * 3600 + 5 * 60), "9:05am");
        // 2025-09-15, and a month whose abbreviation is the whole word.
        assert_eq!(civil_date(1_757_894_400), "Sept 15, 2025");
        assert_eq!(civil_date(1_785_940_320), "Aug 5, 2026");
    }

    /// One instant, one date — the panel's oldest piece of noise was printing
    /// the same minute twice under two labels.
    #[test]
    fn identical_created_and_modified_collapse_to_one_date() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_757_894_400);
        let later = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_785_940_320);
        let same = Meta {
            created: Some(t),
            modified: Some(t),
            ..Default::default()
        };
        let (friendly, raw) = same.dates().expect("dates");
        assert!(!friendly.contains(EDITED_MARK), "{friendly}");
        assert_eq!(friendly, friendly_time(t), "one stamp is one bare date");
        assert_eq!(raw, format_time(t));

        let differing = Meta {
            created: Some(t),
            modified: Some(later),
            ..Default::default()
        };
        let (friendly, raw) = differing.dates().expect("dates");
        assert!(friendly.contains(EDITED_MARK), "{friendly}");
        // The creation half stays bare — it is the same thing the one-stamp
        // case prints, and the mark is what the *change* wears.
        assert!(friendly.starts_with(&friendly_time(t)), "{friendly}");
        assert!(raw.contains("Created") && raw.contains("Modified"), "{raw}");

        assert!(Meta::default().dates().is_none());

        // One stamp, from a filesystem that does not record creation: still a
        // bare date, because there is nothing for a mark to distinguish it
        // from.
        let one = Meta {
            modified: Some(t),
            ..Default::default()
        };
        let (friendly, _) = one.dates().expect("dates");
        assert_eq!(friendly, friendly_time(t));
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
        // Megapixels was a number nobody acts on, computed from the dimensions
        // printed directly above it.
        assert!(!rows.iter().any(|(k, _)| k == "Pixels"));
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
