//! Dump synthetic input frames and one encoded image as PPM (P6) files so that
//! an independent reviewer can recompute the expected pixels (see
//! `docs/ENCODINGS.md`, appendix B).
//!
//! Usage:
//!   encode_dump <format> <out_dir> [motion|scroll|scroll16|still|pointer] [variant]
//!   encode_dump bench [iterations] [scene]
//!   encode_dump check-alpha
//!
//! `variant` is `overlay|ribbon` for boxes and `yt|xt` for slit. `bench`
//! measures every encoding on its default scene, or on `scene` when given.
//! `check-alpha` re-encodes every format from non-opaque input and reports the
//! alpha range of the output; it exits non-zero when a non-raw format leaks alpha.
//! Files written into `<out_dir>`: `in_NN.ppm` (input frames, RGB), `out.ppm`
//! (encoded image, RGB), `events.tsv`, `annotations.tsv` and `meta.txt`.
use hyperreactor_kernel::media::encode::{
    BoxesLayout, EncodeParams, Encoding, SlitAxis, encode, synthetic,
};
use hyperreactor_kernel::media::frame::InteractionEvent;
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const FRAMES: usize = 8;
const PERIOD_US: u64 = 33_333;
/// 16 Hz, the default slit sample rate; 64 frames fill a 64 px band.
const SLIT_FRAMES: usize = 64;
const SLIT_PERIOD_US: u64 = 62_500;
/// Frames used by `bench` for the scrolling scenes: one second at 16 Hz.
const BENCH_SCROLL_FRAMES: usize = 16;

fn usage() -> ! {
    eprintln!("usage: encode_dump <format> <out_dir> [motion|scroll|scroll16|still|pointer] [variant]");
    eprintln!("       encode_dump bench [iterations] [motion|scroll|scroll16|still|pointer]");
    eprintln!("       encode_dump check-alpha");
    eprintln!("formats: {}", Encoding::ALL.map(Encoding::name).join(", "));
    eprintln!("variant: overlay|ribbon (boxes), yt|xt (slit)");
    std::process::exit(2);
}

fn scene(kind: &str, width: u32, height: u32, frames: usize) -> synthetic::Scene {
    match kind {
        "motion" => synthetic::horizontal_motion(width, height, frames, 10, PERIOD_US),
        "scroll" => synthetic::vertical_scroll(width, height, frames, 12, PERIOD_US),
        "scroll16" => synthetic::vertical_scroll(width, height, frames, 12, SLIT_PERIOD_US),
        "still" => synthetic::still(width, height, frames, PERIOD_US),
        "pointer" => synthetic::pointer(width, height),
        _ => usage(),
    }
}

fn default_scene(format: Encoding) -> &'static str {
    match format {
        Encoding::Flow | Encoding::Rgb | Encoding::Rank | Encoding::Trail | Encoding::Grid => "motion",
        Encoding::Slit => "scroll16",
        Encoding::Raw | Encoding::Boxes | Encoding::Glyph => "pointer",
    }
}

fn default_frames(format: Encoding) -> usize {
    match format {
        Encoding::Slit => SLIT_FRAMES,
        _ => FRAMES,
    }
}

fn params(format: Encoding, variant: Option<&str>) -> EncodeParams {
    let mut params = EncodeParams::default();
    match (format, variant) {
        (_, None) => {}
        (Encoding::Boxes, Some("overlay")) => params.boxes.layout = BoxesLayout::Overlay,
        (Encoding::Boxes, Some("ribbon")) => params.boxes.layout = BoxesLayout::Ribbon,
        (Encoding::Slit, Some("yt")) => params.slit.axis = SlitAxis::YT,
        (Encoding::Slit, Some("xt")) => params.slit.axis = SlitAxis::XT,
        _ => usage(),
    }
    params
}

fn write_ppm(path: &Path, width: u32, height: u32, rgba: &[u8]) -> std::io::Result<()> {
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(out, "P6\n{width} {height}\n255\n")?;
    for pixel in rgba.chunks_exact(4) {
        out.write_all(&pixel[..3])?;
    }
    out.flush()
}

fn event_kind(event: &InteractionEvent) -> &'static str {
    use hyperreactor_kernel::media::frame::InteractionKind as Kind;
    match event.kind {
        Kind::Move => "move",
        Kind::Click => "click",
        Kind::DoubleClick => "double_click",
        Kind::Hover => "hover",
        Kind::Key => "key",
        Kind::Text => "text",
        Kind::Voice => "voice",
    }
}

fn dump(format: Encoding, out_dir: &Path, kind: &str, variant: Option<&str>) -> std::io::Result<()> {
    let params = params(format, variant);
    let scene = scene(kind, WIDTH, HEIGHT, default_frames(format));
    let views = scene.views();
    let request = scene.request(&views, format, params);
    let image = match encode(&request) {
        Ok(image) => image,
        Err(error) => {
            eprintln!("encode failed: {error}");
            std::process::exit(1);
        }
    };
    std::fs::create_dir_all(out_dir)?;
    for (k, frame) in scene.frames.iter().enumerate() {
        write_ppm(&out_dir.join(format!("in_{k:02}.ppm")), WIDTH, HEIGHT, frame)?;
    }
    write_ppm(&out_dir.join("out.ppm"), image.width, image.height, &image.pixels)?;

    let mut events = std::io::BufWriter::new(std::fs::File::create(out_dir.join("events.tsv"))?);
    writeln!(events, "kind\tat_us\tx\ty\ttext\tuntil_us")?;
    for event in &scene.events {
        writeln!(
            events,
            "{}\t{}\t{}\t{}\t{}\t{}",
            event_kind(event),
            event.at_us,
            event.x,
            event.y,
            event.text.as_deref().unwrap_or(""),
            event.until_us.map(|v| v.to_string()).unwrap_or_default()
        )?;
    }
    events.flush()?;

    let mut notes = std::io::BufWriter::new(std::fs::File::create(out_dir.join("annotations.tsv"))?);
    writeln!(notes, "kind\tx\ty\tw\th\tclickable\tlabel")?;
    for note in &image.annotations {
        let bbox = note
            .bbox
            .map(|roi| {
                let (x, y) = roi.desktop(0, 0).unwrap_or((0, 0));
                let (w, h) = roi.dimensions();
                format!("{x}\t{y}\t{w}\t{h}")
            })
            .unwrap_or_else(|| "-\t-\t-\t-".to_owned());
        writeln!(notes, "{}\t{}\t{}\t{}", note.kind, bbox, note.clickable, note.label)?;
    }
    notes.flush()?;

    let mut meta = std::io::BufWriter::new(std::fs::File::create(out_dir.join("meta.txt"))?);
    writeln!(meta, "format: {}", format.name())?;
    writeln!(meta, "scene: {kind}")?;
    writeln!(meta, "variant: {}", variant.unwrap_or("default"))?;
    writeln!(meta, "input: {WIDTH}x{HEIGHT}, {} frames", scene.frames.len())?;
    writeln!(meta, "captured_us: {:?}", scene.times_us)?;
    writeln!(meta, "output: {}x{}", image.width, image.height)?;
    writeln!(meta, "params: {:#?}", request.params)?;
    writeln!(meta, "file order: in_00.ppm is the oldest frame")?;
    meta.flush()?;
    println!(
        "{}: wrote {} input frame(s) and a {}x{} image to {}",
        format.name(),
        scene.frames.len(),
        image.width,
        image.height,
        out_dir.display()
    );
    Ok(())
}

/// Time every encoding at two sizes, on its default scene or on `kind`.
fn bench(iterations: usize, kind: Option<&str>) {
    println!("| 编码 | 素材 | 帧数 | 1280x720 均值 ms | 1280x720 最小 ms | 640x360 均值 ms | 640x360 最小 ms |");
    println!("|---|---|---:|---:|---:|---:|---:|");
    for format in Encoding::ALL {
        let kind = kind.unwrap_or_else(|| default_scene(format));
        let frames = if kind.starts_with("scroll") {
            BENCH_SCROLL_FRAMES
        } else {
            FRAMES
        };
        let mut cells = Vec::new();
        let mut count = 0;
        for (width, height) in [(1280u32, 720u32), (640, 360)] {
            let scene = scene(kind, width, height, frames);
            count = scene.frames.len();
            let views = scene.views();
            let request = scene.request(&views, format, EncodeParams::default());
            let mut best = f64::MAX;
            let mut total = 0.0;
            for _ in 0..iterations {
                let started = Instant::now();
                let image = encode(&request).expect("synthetic scene encodes");
                let elapsed = started.elapsed().as_secs_f64() * 1e3;
                assert_eq!(image.pixels.len(), image.width as usize * image.height as usize * 4);
                best = best.min(elapsed);
                total += elapsed;
            }
            cells.push((total / iterations as f64, best));
        }
        println!(
            "| {} | {} | {} | {:.3} | {:.3} | {:.3} | {:.3} |",
            format.name(),
            kind,
            count,
            cells[0].0,
            cells[0].1,
            cells[1].0,
            cells[1].1
        );
    }
}

/// Encode every format from input whose alpha is 0, 7, 255 or mixed, and
/// report the alpha range of the output. PPM files carry no alpha, so this is
/// how the alpha contract is checked from the command line.
fn check_alpha() -> bool {
    let mut ok = true;
    for format in Encoding::ALL {
        let mut scene = scene(default_scene(format), WIDTH, HEIGHT, default_frames(format));
        for (index, frame) in scene.frames.iter_mut().enumerate() {
            for (i, pixel) in frame.chunks_exact_mut(4).enumerate() {
                pixel[3] = [0u8, 7, 255, (i % 251) as u8][(i + index) % 4];
            }
        }
        let views = scene.views();
        let image = encode(&scene.request(&views, format, EncodeParams::default()))
            .expect("synthetic scene encodes");
        let (mut low, mut high) = (255u8, 0u8);
        for pixel in image.pixels.chunks_exact(4) {
            low = low.min(pixel[3]);
            high = high.max(pixel[3]);
        }
        if format == Encoding::Raw {
            println!("raw: output alpha min={low} max={high} (kept from the input, as documented)");
        } else {
            println!("{}: output alpha min={low} max={high} (must be 255)", format.name());
            ok &= low == 255 && high == 255;
        }
    }
    ok
}

enum Command<'a> {
    CheckAlpha,
    Bench { iterations: usize, kind: Option<&'a str> },
    Dump { format: Encoding, out_dir: &'a Path, kind: &'a str, variant: Option<&'a str> },
}

fn parse_args(args: &[OsString]) -> Result<Command<'_>, String> {
    // The directory is a native path. Only the other arguments are text.
    fn text(arg: &OsString) -> Result<&str, &'static str> {
        arg.to_str().ok_or("expected a UTF-8 command or option")
    }

    match args {
        [cmd] if cmd == "check-alpha" => Ok(Command::CheckAlpha),
        [cmd, rest @ ..] if cmd == "bench" && rest.len() <= 2 => {
            let iterations = match rest.first() {
                None => 20,
                Some(n) => text(n)?
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or("iterations must be a positive integer")?,
            };
            Ok(Command::Bench { iterations, kind: rest.get(1).map(text).transpose()? })
        }
        [name, dir, rest @ ..] if rest.len() <= 2 => {
            let format = Encoding::parse(text(name)?).map_err(|error| error.to_string())?;
            if dir.is_empty() {
                return Err("empty output directory (use . for the current directory)".to_owned());
            }
            let kind = rest.first().map(text).transpose()?.unwrap_or_else(|| default_scene(format));
            let variant = rest.get(1).map(text).transpose()?;
            Ok(Command::Dump { format, out_dir: Path::new(dir), kind, variant })
        }
        _ => Err("invalid command or argument count".to_owned()),
    }
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let command = parse_args(&args).unwrap_or_else(|error| {
        eprintln!("{error}");
        usage()
    });
    match command {
        Command::CheckAlpha => {
            if !check_alpha() {
                std::process::exit(1);
            }
        }
        Command::Bench { iterations, kind } => bench(iterations, kind),
        Command::Dump { format, out_dir, kind, variant } => {
            if let Err(error) = dump(format, out_dir, kind, variant) {
                eprintln!("io error: {error}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_keep_their_defaults_and_explicit_options() {
        assert!(matches!(parse_args(&["check-alpha".into()]), Ok(Command::CheckAlpha)));
        assert!(matches!(parse_args(&["bench".into()]), Ok(Command::Bench { iterations: 20, kind: None })));
        assert!(matches!(
            parse_args(&["bench".into(), "1".into(), "scroll".into()]),
            Ok(Command::Bench { iterations: 1, kind: Some("scroll") })
        ));
        assert!(matches!(
            parse_args(&["slit".into(), "out".into()]),
            Ok(Command::Dump { format: Encoding::Slit, kind: "scroll16", variant: None, .. })
        ));
        assert!(matches!(
            parse_args(&["boxes".into(), "out".into(), "pointer".into(), "ribbon".into()]),
            Ok(Command::Dump { format: Encoding::Boxes, kind: "pointer", variant: Some("ribbon"), .. })
        ));
    }

    #[test]
    fn rejects_an_empty_destination_and_invalid_benchmark_counts() {
        assert!(parse_args(&["raw".into(), "".into()]).is_err());
        for value in ["0", "-1", "many"] {
            assert!(parse_args(&["bench".into(), value.into()]).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_output_path_accepts_non_utf8_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let native = OsString::from_vec(b"dump-\xff".to_vec());
        let args = ["raw".into(), native.clone(), "still".into()];
        let Ok(Command::Dump { out_dir, .. }) = parse_args(&args) else { panic!("valid path") };
        assert_eq!(out_dir.as_os_str(), native);
        assert!(parse_args(&[native.clone(), "out".into()]).is_err());
        assert!(parse_args(&["bench".into(), native.clone()]).is_err());
        assert!(parse_args(&["raw".into(), "out".into(), native.clone()]).is_err());
        assert!(parse_args(&["slit".into(), "out".into(), "motion".into(), native]).is_err());
    }
}
