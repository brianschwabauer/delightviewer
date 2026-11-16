//! Save a still to JPEG the way `s` does, carrying its EXIF, and set
//! `exiftool`'s reading of the source beside its reading of the result.
//!
//! ```text
//! cargo run --release -p dlv-doc --example exifcarry -- [<in>] <out.jpg>
//! ```
//!
//! With no `<in>`, the first CR2 in `$DLV_RAW_DIR` by name. A RAW that
//! `rawdev::decode` can develop is baked from its camera data, as edit mode
//! bakes it; anything else from `decode_still`. No edit: the save is the
//! picture upright, which is the case the EXIF has to be true for.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use dlv_doc::edit::EditDoc;
use dlv_doc::rawdev;
use dlv_doc::save::{self, Format, Source};

fn first_cr2() -> Result<PathBuf, String> {
    let dir = std::env::var_os("DLV_RAW_DIR").ok_or("no <in>, and DLV_RAW_DIR is not set")?;
    let mut raws: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", Path::new(&dir).display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("cr2"))
        })
        .collect();
    raws.sort();
    raws.into_iter()
        .next()
        .ok_or_else(|| "no CR2 in DLV_RAW_DIR".to_string())
}

/// `exiftool`'s EXIF and GPS groups, by `[group] name`.
fn exiftool(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let out = Command::new("exiftool")
        .args(["-s", "-G1", "-a", "-EXIF:all", "-GPS:all"])
        .arg(path)
        .output()
        .map_err(|e| format!("exiftool: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(" : ")?;
            let key = key.split_whitespace().collect::<Vec<_>>().join(" ");
            Some((key, value.trim().to_string()))
        })
        .collect())
}

fn run() -> Result<(), String> {
    let mut args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let (input, output) = match args.len() {
        1 => (first_cr2()?, args.remove(0)),
        2 => {
            let output = args.remove(1);
            (args.remove(0), output)
        }
        _ => return Err("usage: exifcarry [<in>] <out.jpg>".to_string()),
    };

    let developed = if dlv_doc::raw::is_raw_extension(&input) {
        rawdev::decode(&input).ok()
    } else {
        None
    };
    let (width, height, orientation, rgba) = match &developed {
        Some(raw) => (raw.width, raw.height, raw.orientation, Vec::new()),
        None => {
            let still =
                dlv_doc::decode_still(&input).map_err(|e| format!("{}: {e}", input.display()))?;
            (still.width, still.height, still.orientation, still.rgba)
        }
    };
    let source = match &developed {
        Some(raw) => Source::Raw(raw),
        None => Source::Srgb(&rgba),
    };
    save::save_cancellable_with_exif(
        &output,
        Format::Jpeg(save::JPEG_DEFAULT_QUALITY),
        width,
        height,
        source,
        orientation,
        &EditDoc::default(),
        &input,
        &|| false,
    )
    .map_err(|e| format!("{}: {e}", output.display()))?;
    println!(
        "{} ({}) → {}",
        input.display(),
        if developed.is_some() {
            "developed"
        } else {
            "decoded"
        },
        output.display()
    );

    let before = exiftool(&input)?;
    let after = exiftool(&output)?;
    let keys: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let dash = "—".to_string();
    println!("{:<44} {:<34} result", "tag", "source");
    for key in keys {
        let a = before.get(key).unwrap_or(&dash);
        let b = after.get(key).unwrap_or(&dash);
        let mark = if a == b { ' ' } else { '*' };
        println!("{mark}{key:<43} {:<34} {b}", truncate(a, 33));
    }
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n - 1).chain(['…']).collect()
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
