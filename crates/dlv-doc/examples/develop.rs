//! Develop a CR2 through the still pipeline and write it as a JPEG or PNG, for
//! looking at.
//!
//! ```text
//! cargo run --release -p dlv-doc --example develop -- <in.CR2> <out.jpg|png> \
//!     [--temperature v] [--tint v] [--exposure v] [--highlights v] \
//!     [--contrast v] [--saturation v] [--shadows v] [--vibrance v] \
//!     [--sharpen v] [--denoise v] [--pop v] [--vignette v] \
//!     [--mix band=hue,sat,lum]… [--max-edge N] [--crop x,y,w,h] \
//!     [--preview <out>] [--compare <out.png>] [--before <out.png>] \
//!     [--simulate-iso N]
//! ```
//!
//! The develop is `grade::develop_still` — the front end, the body, the
//! mixer, pop, sharpen, the vignette — with the grade's sliders as given,
//! turned upright by the file's orientation and box-downsized so its long
//! edge is N (default 1600). `--mix` sets one mixer band (red, orange,
//! yellow, green, aqua, blue, purple, magenta) and may be repeated.
//!
//! `--crop x,y,w,h` cuts a rectangle of the upright picture at 100 % instead
//! of shrinking it. `--preview` also writes the camera's own full-size JPEG
//! (IFD0's), turned, cropped and sized the same way. `--compare` writes one
//! PNG of three panels side by side — the camera's JPEG, the develop with
//! sharpen and denoise off, and the develop as asked — which is what the
//! detail review crops are.
//!
//! `--before` writes two panels — the develop as it was before the highlight
//! headroom (every white-balanced channel clipped at the reference white,
//! then the grade's body, highlights and all) and the develop as asked — for
//! the same sliders, both with no sharpen, denoise or finish, so the two
//! differ only in what happens to the highlights.
//!
//! `--simulate-iso N` adds the noise model's extra noise for ISO N to the
//! camera data before developing, and tells the denoise the file is ISO N:
//! a way to look at what the denoise would do on a high-ISO frame when only
//! ISO 100 frames are to hand. Deterministic, so the same N gives the same
//! picture.

use std::path::PathBuf;
use std::process::ExitCode;

use dlv_doc::grade::{self, Band, Finish, Frame, GradeParams, BAND_NAMES};
use dlv_doc::rawdev;

struct Args {
    input: PathBuf,
    output: PathBuf,
    grade: GradeParams,
    finish: Finish,
    max_edge: u32,
    crop: Option<[u32; 4]>,
    preview: Option<PathBuf>,
    compare: Option<PathBuf>,
    before: Option<PathBuf>,
    simulate_iso: Option<u32>,
}

fn usage() -> String {
    "usage: develop <in.CR2> <out.jpg|png> [--temperature v] [--tint v] [--exposure v] \
     [--highlights v] [--contrast v] [--saturation v] [--shadows v] [--vibrance v] \
     [--sharpen v] [--denoise v] [--pop v] [--vignette v] [--mix band=hue,sat,lum]... \
     [--max-edge N] [--crop x,y,w,h] [--preview <out>] [--compare <out.png>] \
     [--before <out.png>] [--simulate-iso N]"
        .to_string()
}

fn parse() -> Result<Args, String> {
    let mut positional = Vec::new();
    let mut args = Args {
        input: PathBuf::new(),
        output: PathBuf::new(),
        grade: GradeParams::default(),
        finish: Finish::default(),
        max_edge: 1600,
        crop: None,
        preview: None,
        compare: None,
        before: None,
        simulate_iso: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        let number = |name: &str, v: String| {
            v.parse::<f64>()
                .map_err(|_| format!("{name}: not a number: {v}"))
        };
        match a.as_str() {
            "--temperature" => args.grade.temperature = number(&a, value(&a)?)?,
            "--tint" => args.grade.tint = number(&a, value(&a)?)?,
            "--exposure" => args.grade.exposure = number(&a, value(&a)?)?,
            "--highlights" => args.grade.highlights = number(&a, value(&a)?)?,
            "--contrast" => args.grade.contrast = number(&a, value(&a)?)?,
            "--saturation" => args.grade.saturation = number(&a, value(&a)?)?,
            "--shadows" => args.grade.shadows = number(&a, value(&a)?)?,
            "--vibrance" => args.grade.vibrance = number(&a, value(&a)?)?,
            "--sharpen" => args.finish.sharpen = number(&a, value(&a)?)?,
            "--denoise" => args.finish.denoise = number(&a, value(&a)?)?,
            "--pop" => args.finish.pop = number(&a, value(&a)?)?,
            "--vignette" => args.finish.vignette = number(&a, value(&a)?)?,
            "--mix" => {
                let v = value(&a)?;
                let (name, rest) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--mix: expected band=hue,sat,lum, got {v}"))?;
                let i = BAND_NAMES
                    .iter()
                    .position(|n| *n == name)
                    .ok_or_else(|| format!("--mix: no band called {name}"))?;
                let n: Vec<f64> = rest
                    .split(',')
                    .map(|s| number("--mix", s.to_string()))
                    .collect::<Result<_, _>>()?;
                let [hue, sat, lum] = <[f64; 3]>::try_from(n)
                    .map_err(|_| "--mix: three numbers, hue,sat,lum".to_string())?;
                args.finish.mixer.bands[i] = Band { hue, sat, lum };
            }
            "--max-edge" => {
                let v = value(&a)?;
                args.max_edge = v
                    .parse()
                    .map_err(|_| format!("--max-edge: not a whole number: {v}"))?;
            }
            "--crop" => {
                let v = value(&a)?;
                let n: Vec<u32> = v
                    .split(',')
                    .map(|s| s.trim().parse::<u32>())
                    .collect::<Result<_, _>>()
                    .map_err(|_| format!("--crop: expected x,y,w,h, got {v}"))?;
                args.crop =
                    Some(<[u32; 4]>::try_from(n).map_err(|_| "--crop: four numbers".to_string())?);
            }
            "--simulate-iso" => {
                let v = value(&a)?;
                args.simulate_iso = Some(
                    v.parse()
                        .map_err(|_| format!("--simulate-iso: not a whole number: {v}"))?,
                );
            }
            "--preview" => args.preview = Some(PathBuf::from(value(&a)?)),
            "--compare" => args.compare = Some(PathBuf::from(value(&a)?)),
            "--before" => args.before = Some(PathBuf::from(value(&a)?)),
            "-h" | "--help" => return Err(usage()),
            _ if a.starts_with("--") => return Err(format!("unknown option {a}\n{}", usage())),
            _ => positional.push(PathBuf::from(a)),
        }
    }
    let [input, output] = <[PathBuf; 2]>::try_from(positional).map_err(|_| usage())?;
    args.input = input;
    args.output = output;
    Ok(args)
}

/// Box-average an RGBA8 picture down so its long edge is `max_edge` (a
/// picture already that small is left alone). Each output pixel is the mean of
/// the source area it covers, partial source pixels weighted by how much of
/// them it covers — a box filter at a fractional scale — done one axis at a
/// time.
fn shrink(w: u32, h: u32, rgba: &[u8], max_edge: u32) -> (u32, u32, Vec<u8>) {
    let long = w.max(h);
    if long <= max_edge || max_edge == 0 {
        return (w, h, rgba.to_vec());
    }
    let scale = max_edge as f64 / long as f64;
    let ow = ((w as f64 * scale).round() as u32).max(1);
    let oh = ((h as f64 * scale).round() as u32).max(1);
    let wide: Vec<f32> = rgba.iter().map(|&v| v as f32).collect();
    let across = resample(&wide, w as usize, h as usize, ow as usize, true);
    let down = resample(&across, ow as usize, h as usize, oh as usize, false);
    (
        ow,
        oh,
        down.iter()
            .map(|v| (v + 0.5).clamp(0.0, 255.0) as u8)
            .collect(),
    )
}

/// One axis of [`shrink`]: `w × h` RGBA floats to `to` pixels along x
/// (`horizontal`) or y.
fn resample(src: &[f32], w: usize, h: usize, to: usize, horizontal: bool) -> Vec<f32> {
    let from = if horizontal { w } else { h };
    let step = from as f64 / to as f64;
    let (ow, oh) = if horizontal { (to, h) } else { (w, to) };
    let mut out = vec![0f32; ow * oh * 4];
    for o in 0..to {
        let (start, end) = (o as f64 * step, (o + 1) as f64 * step);
        let mut taps = Vec::new();
        let mut i = start.floor() as usize;
        while (i as f64) < end && i < from {
            let cover = (end.min(i as f64 + 1.0) - start.max(i as f64)) / step;
            taps.push((i, cover as f32));
            i += 1;
        }
        let lines = if horizontal { h } else { w };
        for line in 0..lines {
            let mut acc = [0f32; 4];
            for &(i, weight) in &taps {
                let at = if horizontal {
                    line * w + i
                } else {
                    i * w + line
                };
                for (k, a) in acc.iter_mut().enumerate() {
                    *a += src[at * 4 + k] * weight;
                }
            }
            let at = if horizontal {
                line * ow + o
            } else {
                o * ow + line
            };
            out[at * 4..at * 4 + 4].copy_from_slice(&acc);
        }
    }
    out
}

/// The rectangle `[x, y, w, h]` of a `pw × ph` RGBA8 picture, held inside it.
fn cut(pw: u32, ph: u32, rgba: &[u8], c: [u32; 4]) -> (u32, u32, Vec<u8>) {
    let x = c[0].min(pw.saturating_sub(1));
    let y = c[1].min(ph.saturating_sub(1));
    let w = c[2].min(pw - x).max(1);
    let h = c[3].min(ph - y).max(1);
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let at = ((row * pw + x) * 4) as usize;
        out.extend_from_slice(&rgba[at..at + (w * 4) as usize]);
    }
    (w, h, out)
}

/// Upright, then cropped at 100 % or shrunk to the long edge.
fn present(
    args: &Args,
    w: u32,
    h: u32,
    rgba: &[u8],
    o: dlv_doc::Orientation,
) -> (u32, u32, Vec<u8>) {
    let (w, h, upright) = dlv_doc::save::orient(w, h, rgba, o);
    match args.crop {
        Some(c) => cut(w, h, &upright, c),
        None => shrink(w, h, &upright, args.max_edge),
    }
}

fn write(path: &PathBuf, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let rgb: Vec<u8> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let img = image::RgbImage::from_raw(w, h, rgb).ok_or("picture buffer is the wrong size")?;
    let png = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if png {
        return img
            .save_with_format(path, image::ImageFormat::Png)
            .map_err(|e| format!("{}: {e}", path.display()));
    }
    let mut file = std::io::BufWriter::new(
        std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?,
    );
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 92)
        .encode_image(&img)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The camera's own JPEG, as RGBA8 in sensor orientation.
fn camera_jpeg(args: &Args) -> Result<(u32, u32, Vec<u8>), String> {
    // IFD0's picture, which is in sensor order like the develop and carries
    // no orientation of its own: the file's is the one to apply.
    let jpeg = dlv_doc::raw::preview(&args.input)
        .map_err(|e| e.to_string())?
        .jpeg;
    let img = image::load_from_memory(&jpeg)
        .map_err(|e| e.to_string())?
        .to_rgba8();
    let (pw, ph) = img.dimensions();
    Ok((pw, ph, img.into_raw()))
}

/// Add the noise ISO `iso` has and ISO 100 does not, by the noise model: per
/// sample, Gaussian with variance `(a_iso − a_100)·L + (b_iso − b_100)`, from
/// a fixed seed. Applied per demosaiced channel, so it is a little finer
/// grained than real sensor noise, which the demosaic spreads over a few
/// pixels.
fn simulate(raw: &mut rawdev::RawImage, iso: u32) {
    let base = raw.noise;
    let gain = iso as f32 / 100.0;
    let target = [base[0] * gain, base[1] * gain * gain];
    let extra = [
        (target[0] - base[0]).max(0.0),
        (target[1] - base[1]).max(0.0),
    ];
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut gauss = || {
        // Box–Muller on a xorshift.
        let mut u = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        };
        let (a, b) = (u(), u());
        ((-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()) as f32
    };
    let k = rawdev::CAM_ONE;
    for px in raw.cam.as_chunks_mut::<4>().0 {
        for s in &mut px[..3] {
            let v = *s as f32 / k;
            let sd = (extra[0] * v.max(0.0) + extra[1]).sqrt();
            *s = ((v + sd * gauss()) * k).clamp(0.0, 65535.0).round() as u16;
        }
    }
    raw.iso = iso;
    raw.noise = target;
}

/// Panels side by side, eight white pixels apart.
fn side_by_side(panels: &[(u32, u32, Vec<u8>)]) -> (u32, u32, Vec<u8>) {
    let gap = 8u32;
    let height = panels.iter().map(|p| p.1).max().unwrap_or(1);
    let width = panels.iter().map(|p| p.0).sum::<u32>() + gap * (panels.len() as u32 - 1);
    let mut out = vec![255u8; (width * height * 4) as usize];
    let mut left = 0u32;
    for (w, h, px) in panels {
        for y in 0..*h {
            let src = &px[(y * w * 4) as usize..][..(w * 4) as usize];
            let at = ((y * width + left) * 4) as usize;
            out[at..at + (w * 4) as usize].copy_from_slice(src);
        }
        left += w + gap;
    }
    (width, height, out)
}

/// The develop before the headroom: the fitted front end, which clips every
/// white-balanced channel at the reference white (and so everything the
/// decode rebuilt above it), then the grade's body — whose highlights law,
/// at −1, takes white toward black.
fn legacy(raw: &rawdev::RawImage, p: &GradeParams) -> Vec<u8> {
    let wb = rawdev::white_balance(raw.wb_as_shot, p.temperature as f32, p.tint as f32);
    let body = GradeParams {
        exposure: 0.0,
        temperature: 0.0,
        tint: 0.0,
        ..*p
    };
    let mut out = vec![255u8; raw.cam.len()];
    for (o, c) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(raw.cam.as_chunks::<4>().0)
    {
        let cam = [c[0], c[1], c[2]].map(|v| (v as f32 / rawdev::CAM_ONE).min(1.0));
        let lin = rawdev::front(cam, wb, &raw.cam_to_srgb, p.exposure as f32);
        let lin = grade::apply_linear(lin, &body);
        for (o, v) in o.iter_mut().zip(lin) {
            *o = (grade::linear_to_srgb(v) * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn run(args: &Args) -> Result<(), String> {
    let t0 = std::time::Instant::now();
    let mut raw = rawdev::decode(&args.input).map_err(|e| e.to_string())?;
    let decoded = t0.elapsed();
    if let Some(iso) = args.simulate_iso {
        simulate(&mut raw, iso);
    }

    let whole = Frame::whole(raw.width, raw.height);
    let t1 = std::time::Instant::now();
    let rgba = grade::develop_still(&raw, &args.grade, &args.finish, whole);
    let developed = t1.elapsed();
    let (sw, sh, small) = present(args, raw.width, raw.height, &rgba, raw.orientation);
    write(&args.output, sw, sh, &small)?;
    println!(
        "{}: {} {}×{} ISO {} clip {:.4?} noise {:?} as-shot {:.0} K, \
         decoded in {:.0?}, developed in {:.0?}, wrote {}×{} to {}",
        args.input.display(),
        raw.model,
        raw.width,
        raw.height,
        raw.iso,
        raw.clip,
        raw.noise,
        rawdev::kelvin(&raw, 0.0, 0.0),
        decoded,
        developed,
        sw,
        sh,
        args.output.display()
    );

    if let Some(path) = &args.before {
        let plain = Finish {
            sharpen: -1.0,
            denoise: -1.0,
            ..Finish::default()
        };
        let old = legacy(&raw, &args.grade);
        let new = grade::develop_still(&raw, &args.grade, &plain, whole);
        let a = present(args, raw.width, raw.height, &old, raw.orientation);
        let b = present(args, raw.width, raw.height, &new, raw.orientation);
        let (width, height, out) = side_by_side(&[a, b]);
        write(path, width, height, &out)?;
        println!("  before the headroom | after → {}", path.display());
    }

    if args.preview.is_some() || args.compare.is_some() {
        let (pw, ph, cam) = camera_jpeg(args)?;
        let (cw, ch, camera) = present(args, pw, ph, &cam, raw.orientation);
        if let Some(path) = &args.preview {
            write(path, cw, ch, &camera)?;
            println!(
                "  camera preview {pw}×{ph} → {cw}×{ch} to {}",
                path.display()
            );
        }
        if let Some(path) = &args.compare {
            let flat = Finish {
                sharpen: -1.0,
                denoise: -1.0,
                ..args.finish
            };
            let bare = grade::develop_still(&raw, &args.grade, &flat, whole);
            let (bw, bh, bare) = present(args, raw.width, raw.height, &bare, raw.orientation);
            let (width, height, out) =
                side_by_side(&[(cw, ch, camera), (bw, bh, bare), (sw, sh, small.clone())]);
            write(path, width, height, &out)?;
            println!(
                "  camera JPEG | sharpen = denoise = −1 | as asked → {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match parse().and_then(|a| run(&a)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
