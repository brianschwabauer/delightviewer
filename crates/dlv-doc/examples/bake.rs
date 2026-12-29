//! Bake a still through the save path with a grade and a finish, and write it
//! as a JPEG, for looking at.
//!
//! ```text
//! cargo run --release -p dlv-doc --example bake -- <in> <out.jpg> \
//!     [--exposure v --contrast v --temperature v --tint v --saturation v \
//!      --vibrance v --highlights v --shadows v --vignette v --pop v] \
//!     [--straighten deg] [--vertical k] [--horizontal k] \
//!     [--crop x0,y0,x1,y1] [--box x0,y0,x1,y1] [--max-edge N]
//! ```
//!
//! The pixels are `decode_still`'s and the bake is `save::bake` — exactly what
//! `s` writes — then box-downsized so the long edge is at most N, if one is
//! given. Any slider left out stays neutral. `--crop` and `--box` (a red box
//! annotation) are fractions, 0–1, of the frame the straighten and the
//! keystones (`--vertical`, `--horizontal`, −100…100) leave — the whole
//! picture when there are none — so one command line means the same part of
//! the picture at any angle. A crop's fractions may run past 0–1, out of the
//! frame and across the rest of the corrected picture; one that runs off the
//! picture is brought back onto it as a change of geometry would bring it.
//!
//! A RAW that `rawdev::decode` can develop is baked the way edit mode bakes
//! it: from its camera data, through the RAW front end (`save::bake_source`
//! with `Source::Raw`). One it cannot — any other make, a CR3, an sRAW — is
//! baked from its embedded preview, and says so.

use std::path::PathBuf;
use std::process::ExitCode;

use dlv_doc::edit::EditDoc;
use dlv_doc::rawdev;
use dlv_doc::save::{self, Baked, Format, Source};

struct Args {
    input: PathBuf,
    output: PathBuf,
    edit: EditDoc,
    max_edge: Option<u32>,
    crop: Option<[f32; 4]>,
    mark: Option<[f32; 4]>,
}

fn usage() -> String {
    "usage: bake <in> <out.jpg> [--exposure v --contrast v --temperature v --tint v \
     --saturation v --vibrance v --highlights v --shadows v --vignette v --pop v] \
     [--straighten deg] [--vertical k] [--horizontal k] [--crop x0,y0,x1,y1] \
     [--box x0,y0,x1,y1] [--max-edge N]"
        .to_string()
}

fn parse() -> Result<Args, String> {
    let mut positional = Vec::new();
    let mut edit = EditDoc::default();
    let mut max_edge = None;
    let (mut crop, mut mark) = (None, None);
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let Some(name) = arg.strip_prefix("--") else {
            positional.push(PathBuf::from(arg));
            continue;
        };
        let value = it
            .next()
            .ok_or_else(|| format!("--{name} needs a value\n{}", usage()))?;
        if name == "max-edge" {
            let n: u32 = value
                .parse()
                .map_err(|_| format!("--max-edge: not a whole number: {value}"))?;
            max_edge = Some(n.max(1));
            continue;
        }
        if name == "crop" || name == "box" {
            let parts: Vec<f32> = value
                .split(',')
                .filter_map(|p| p.trim().parse().ok())
                .collect();
            let rect = <[f32; 4]>::try_from(parts)
                .map_err(|_| format!("--{name}: four fractions x0,y0,x1,y1: {value}"))?;
            match name {
                "crop" => crop = Some(rect),
                _ => mark = Some(rect),
            }
            continue;
        }
        let v: f64 = value
            .parse()
            .map_err(|_| format!("--{name}: not a number: {value}"))?;
        let (g, f) = (&mut edit.grade, &mut edit.finish);
        match name {
            "exposure" => g.exposure = v,
            "contrast" => g.contrast = v,
            "temperature" => g.temperature = v,
            "tint" => g.tint = v,
            "saturation" => g.saturation = v,
            "vibrance" => g.vibrance = v,
            "highlights" => g.highlights = v,
            "shadows" => g.shadows = v,
            "vignette" => f.vignette = v,
            "pop" => f.pop = v,
            "straighten" => edit.straighten = dlv_doc::edit::straighten_clamped(v),
            "vertical" => edit.keystone_v = dlv_doc::edit::keystone_clamped(v),
            "horizontal" => edit.keystone_h = dlv_doc::edit::keystone_clamped(v),
            _ => return Err(format!("unknown option --{name}\n{}", usage())),
        }
    }
    let [input, output] = <[PathBuf; 2]>::try_from(positional).map_err(|_| usage())?;
    Ok(Args {
        input,
        output,
        edit,
        max_edge,
        crop,
        mark,
    })
}

/// Shrink so the long edge is `edge`, each output pixel the plain mean of the
/// source pixels under it. Never enlarges.
fn downsize(baked: Baked, edge: u32) -> Baked {
    let (w, h) = (baked.width as usize, baked.height as usize);
    let long = w.max(h);
    if long <= edge as usize || w == 0 || h == 0 {
        return baked;
    }
    let ow = ((w * edge as usize) / long).max(1);
    let oh = ((h * edge as usize) / long).max(1);
    let mut out = Vec::with_capacity(ow * oh * 4);
    for oy in 0..oh {
        let (y0, y1) = (oy * h / oh, ((oy + 1) * h / oh).max(oy * h / oh + 1));
        for ox in 0..ow {
            let (x0, x1) = (ox * w / ow, ((ox + 1) * w / ow).max(ox * w / ow + 1));
            let mut sum = [0u64; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = (y * w + x) * 4;
                    for (s, v) in sum.iter_mut().zip(&baked.rgba[i..i + 4]) {
                        *s += *v as u64;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            out.extend(sum.iter().map(|s| ((s + n / 2) / n) as u8));
        }
    }
    Baked {
        width: ow as u32,
        height: oh as u32,
        rgba: out,
    }
}

fn run(args: Args) -> Result<(), String> {
    let developed = if dlv_doc::raw::is_raw_extension(&args.input) {
        let t = std::time::Instant::now();
        match rawdev::decode(&args.input) {
            Ok(raw) => {
                eprintln!("developed {} in {:.2?}", raw.model, t.elapsed());
                Some(raw)
            }
            Err(e) => {
                eprintln!("not developed ({e}); baking the embedded preview");
                None
            }
        }
    } else {
        None
    };
    let (width, height, orientation, rgba) = match &developed {
        Some(raw) => (raw.width, raw.height, raw.orientation, Vec::new()),
        None => {
            let still = dlv_doc::decode_still(&args.input)
                .map_err(|e| format!("{}: {e}", args.input.display()))?;
            (still.width, still.height, still.orientation, still.rgba)
        }
    };
    let source = match &developed {
        Some(raw) => Source::Raw(raw),
        None => Source::Srgb(&rgba),
    };
    // The fractions, placed in the frame of the picture as it is shown.
    let mut edit = args.edit.clone();
    let (dw, dh) = orientation.apply_to_size(width, height);
    let frame = edit.straightening(dw as f32, dh as f32).frame();
    let place = |r: [f32; 4]| dlv_doc::edit::Rect {
        x0: frame.x0 + r[0] * frame.width(),
        y0: frame.y0 + r[1] * frame.height(),
        x1: frame.x0 + r[2] * frame.width(),
        y1: frame.y0 + r[3] * frame.height(),
    };
    // A fraction past 0–1 reaches past the frame, which a turned or
    // keystoned picture allows as far as its outline: held there, as the
    // crop tool holds it.
    let outline = edit.straightening(dw as f32, dh as f32).outline();
    edit.crop = args.crop.map(|r| outline.carry(place(r)));
    if let Some(r) = args.mark {
        edit.annots.push(
            dlv_doc::edit::AnnotOp::Rect {
                rect: place(r),
                style: dlv_doc::edit::Style {
                    color: dlv_doc::edit::PALETTE[0].1,
                    width: dlv_doc::edit::StrokeSize::default()
                        .width_for(frame.width(), frame.height()),
                },
                angle: 0.0,
            }
            .into(),
        );
    }
    let t = std::time::Instant::now();
    let baked = save::bake_source(width, height, source, orientation, &edit)
        .map_err(|e| format!("bake: {e}"))?;
    let took = t.elapsed();
    let baked = match args.max_edge {
        Some(edge) => downsize(baked, edge),
        None => baked,
    };
    save::write(
        &args.output,
        &baked,
        Format::Jpeg(save::JPEG_DEFAULT_QUALITY),
    )
    .map_err(|e| format!("{}: {e}", args.output.display()))?;
    eprintln!(
        "{} → {} ({}×{} {}, bake {took:.2?}, {}×{} written)",
        args.input.display(),
        args.output.display(),
        width,
        height,
        if developed.is_some() { "RAW" } else { "source" },
        baked.width,
        baked.height
    );
    Ok(())
}

fn main() -> ExitCode {
    match parse().and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
