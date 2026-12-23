use std::path::PathBuf;

use anyhow::{Context, Result, bail};

mod app;
mod browser;

const USAGE: &str = "\
stRAWberry - fast raw photo culling

USAGE:
  strawberry [FOLDER]                       open the culling UI
  strawberry bench FOLDER [OPTIONS]         benchmark the loading pipeline
      --size WxH     target display size (default 2560x1440)
      --threads N    worker threads for the throughput test (default 6)
      --cold         evict each file from the page cache before reading
  strawberry inspect FILE...                list embedded previews
  strawberry scenes FOLDER [--gap SECONDS]  print how the folder splits into scenes
  strawberry export FILE OUT.jpg [--raw]    save what the UI shows (1600 px, unrotated)

UI OPTIONS:
  --flick-bench MS   step through the folder every MS milliseconds, print
                     display-latency statistics and exit
  --cold             evict the folder from the page cache first
  --raw              start in RAW mode
";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            print!("{USAGE}");
            Ok(())
        }
        Some("bench") => bench(&args[1..]),
        Some("export") => export(&args[1..]),
        Some("scenes") => scenes(&args[1..]),
        // Internal: detached process that owns the clipboard (see clipboard.rs).
        Some("__serve-clipboard") => strawberry::clipboard::serve_from_stdin(),
        Some("inspect") => {
            for f in &args[1..] {
                match strawberry::preview::inspect(f.as_ref()) {
                    Ok(i) => {
                        println!("{f}: orientation {}, captured {:?}", i.orientation, i.captured);
                        for p in i.previews {
                            println!(
                                "  {:>5}x{:<5} {:>9} bytes @ {}",
                                p.width, p.height, p.len, p.offset
                            );
                        }
                    }
                    Err(e) => println!("{f}: ERROR {e:#}"),
                }
            }
            Ok(())
        }
        _ => {
            let mut dir = None;
            let mut flick = None;
            let mut cold = false;
            let mut raw = false;
            let mut it = args.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--flick-bench" => {
                        flick = Some(it.next().context("--flick-bench MS")?.parse::<u64>()?)
                    }
                    "--cold" => cold = true,
                    "--raw" => raw = true,
                    s if s.starts_with('-') => bail!("unknown option {s}\n\n{USAGE}"),
                    s => dir = Some(PathBuf::from(s)),
                }
            }
            if cold && let Some(d) = &dir {
                strawberry::bench::evict_all(&strawberry::folder::scan(d)?);
            }
            app::run(dir, flick, raw)
        }
    }
}

fn bench(args: &[String]) -> Result<()> {
    let mut o = strawberry::bench::Opts {
        dir: PathBuf::new(),
        size: (2560, 1440),
        threads: 6,
        cold: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--size" => {
                let s = it.next().context("--size WxH")?;
                let (w, h) = s.split_once('x').context("--size WxH")?;
                o.size = (w.parse()?, h.parse()?);
            }
            "--threads" => o.threads = it.next().context("--threads N")?.parse()?,
            "--cold" => o.cold = true,
            s if s.starts_with('-') => bail!("unknown option {s}"),
            s => o.dir = PathBuf::from(s),
        }
    }
    if o.dir.as_os_str().is_empty() {
        bail!("bench needs a FOLDER\n\n{USAGE}");
    }
    strawberry::bench::run(o)
}

fn export(args: &[String]) -> Result<()> {
    use strawberry::decode::{self, Level};
    let raw = args.iter().any(|a| a == "--raw");
    let paths: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let [input, output] = paths[..] else { bail!("export FILE OUT.jpg [--raw]") };
    let level = if raw { Level::Raw(1600, 1600) } else { Level::Fit(1600, 1600) };
    let (d, t) = decode::load(input.as_ref(), level, 16384)?;
    let rgba: &[u8] = bytemuck::cast_slice(&d.rgba);
    let img = turbojpeg::Image {
        pixels: rgba,
        width: d.width as usize,
        pitch: d.width as usize * 4,
        height: d.height as usize,
        format: turbojpeg::PixelFormat::RGBA,
    };
    let jpeg = turbojpeg::compress(img, 90, turbojpeg::Subsamp::Sub2x2)?;
    std::fs::write(output, &jpeg[..])?;
    println!(
        "{}x{} (orientation {}) in {:.0} ms -> {output}",
        d.width,
        d.height,
        d.orientation,
        t.total().as_secs_f64() * 1000.0
    );
    Ok(())
}

/// `strawberry scenes FOLDER [--gap SECONDS]`: print how the folder splits
/// into scenes.
fn scenes(args: &[String]) -> Result<()> {
    use strawberry::scene;
    let mut dir = None;
    let mut gap = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--gap" => gap = Some(it.next().context("--gap SECONDS")?.parse::<f64>()?),
            s if s.starts_with('-') => bail!("unknown option {s}"),
            s => dir = Some(PathBuf::from(s)),
        }
    }
    let dir = dir.context("scenes needs a FOLDER")?;
    let files = strawberry::folder::scan(&dir)?;
    let t0 = std::time::Instant::now();
    let stamps: Vec<scene::Stamp> = files.iter().map(|f| scene::stamp(f)).collect();
    let read = t0.elapsed();
    let times = scene::times(&stamps);
    let auto = scene::auto_gap(&times);
    let gap = gap.unwrap_or(auto);
    let scenes = scene::split(&times, gap);
    println!(
        "{} photos, {} scenes (gap {}{}, read in {:.0} ms)",
        files.len(),
        scenes.len(),
        scene::duration(gap),
        if (gap - auto).abs() < 0.5 { ", auto" } else { "" },
        read.as_secs_f64() * 1000.0
    );
    for (i, s) in scenes.iter().enumerate() {
        let name = |j: usize| files[j].file_name().unwrap().to_string_lossy().into_owned();
        let span = match (times[s.start], times[s.end - 1]) {
            (Some(a), Some(b)) => format!("{}-{} ({})", scene::clock(a), scene::clock(b), scene::duration(b - a)),
            _ => "no time".into(),
        };
        println!("{:>3}  {:>4} photos  {span:<22} {} .. {}", i + 1, s.len(), name(s.start), name(s.end - 1));
    }
    Ok(())
}
