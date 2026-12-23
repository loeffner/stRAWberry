//! Copy the current image to the system clipboard, e.g. to paste into an
//! image search.
//!
//! Two formats are offered at once:
//! * `image/png`, downscaled to ~2000–2600 px on the long side. Browsers
//!   (Firefox in particular) only hand pasted images to web pages as PNG.
//! * `image/jpeg`, the camera's full-size JPEG, untouched apart from a
//!   lossless rotation. Image editors and chat apps can use this.
//!
//! On Wayland, a detached helper process (`strawberry __serve-clipboard`)
//! owns the clipboard, like `wl-copy` does, so the copy survives quitting the
//! app. On X11, `xclip` serves the PNG.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use turbojpeg::{Decompressor, Image, PixelFormat, Transform, TransformOp};

use crate::preview;

pub struct Copied {
    pub width: u32,
    pub height: u32,
    pub jpeg_bytes: usize,
    pub png_width: u32,
    pub png_height: u32,
    pub png_bytes: usize,
}

/// Long side of the PNG copy: big enough for any image search, small enough
/// to encode quickly and stay far below upload limits.
const PNG_LONG_SIDE: usize = 2048;

/// The largest embedded JPEG, physically rotated upright.
///
/// The rotation is lossless (DCT domain, no re-encoding). EXIF is dropped so
/// that viewers don't rotate the image a second time.
pub fn upright_jpeg(path: &Path) -> Result<(Vec<u8>, u32, u32)> {
    let file = preview::open(path)?;
    let info = preview::inspect_file(&file)?;
    let p = info.previews[0];
    let jpeg = preview::read_preview(&file, &p)?;
    let op = match info.orientation {
        2 => TransformOp::Hflip,
        3 => TransformOp::Rot180,
        4 => TransformOp::Vflip,
        5 => TransformOp::Transpose,
        6 => TransformOp::Rot90,
        7 => TransformOp::Transverse,
        8 => TransformOp::Rot270,
        _ => return Ok((jpeg, p.width, p.height)),
    };
    let mut t = Transform::op(op);
    t.trim = true; // drop partial edge blocks (a few pixels) instead of failing
    t.copy_none = true;
    let out = turbojpeg::transform(&t, &jpeg).context("rotate JPEG")?;
    let (w, h) = if info.orientation >= 5 { (p.height, p.width) } else { (p.width, p.height) };
    Ok((out.to_vec(), w, h))
}

/// Decode `jpeg` at the smallest DCT scale with a long side of at least
/// `PNG_LONG_SIDE` and encode it as PNG.
pub fn to_png(jpeg: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let mut d = Decompressor::new()?;
    let header = d.read_header(jpeg)?;
    let long = |f: turbojpeg::ScalingFactor| {
        let s = header.scaled(f);
        s.width.max(s.height)
    };
    let mut factors: Vec<_> =
        Decompressor::supported_scaling_factors().into_iter().filter(|f| f.num() <= f.denom()).collect();
    factors.sort_by_key(|f| long(*f));
    let f = factors
        .iter()
        .find(|f| long(**f) >= PNG_LONG_SIDE)
        .or(factors.last())
        .copied()
        .context("no scaling factor")?;
    d.set_scaling_factor(f)?;
    let s = header.scaled(f);
    let mut rgb = vec![0u8; s.width * s.height * 3];
    d.decompress(
        jpeg,
        Image { pixels: rgb.as_mut_slice(), width: s.width, pitch: s.width * 3, height: s.height, format: PixelFormat::RGB },
    )?;
    let mut png = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png, s.width as u32, s.height as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header()?.write_image_data(&rgb)?;
    }
    Ok((png, s.width as u32, s.height as u32))
}

pub fn copy_image(path: &Path) -> Result<Copied> {
    let (jpeg, width, height) = upright_jpeg(path)?;
    let (png, png_width, png_height) = to_png(&jpeg)?;
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        if let Err(e) = spawn_wayland_server(&png, &jpeg) {
            // Compositors without the data-control protocol: fall back to
            // wl-copy, which can offer only one type. PNG is the one that pastes
            // into browsers.
            run_tool("wl-copy", &["--type", "image/png"], &png)
                .with_context(|| format!("clipboard helper failed ({e:#}), and so did wl-copy"))?;
        }
    } else {
        run_tool("xclip", &["-selection", "clipboard", "-t", "image/png", "-i"], &png)?;
    }
    Ok(Copied { width, height, jpeg_bytes: jpeg.len(), png_width, png_height, png_bytes: png.len() })
}

/// Start a detached `strawberry __serve-clipboard` and stream both images
/// to it. Returns once the helper owns the clipboard.
fn spawn_wayland_server(png: &[u8], jpeg: &[u8]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let mut child = Command::new(exe)
        .arg("__serve-clipboard")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Own process group: keeps serving after the app (or its terminal) exits.
        .process_group(0)
        .spawn()
        .context("spawn clipboard helper")?;
    {
        let mut stdin = child.stdin.take().unwrap();
        for data in [png, jpeg] {
            stdin.write_all(&(data.len() as u64).to_le_bytes())?;
            stdin.write_all(data)?;
        }
    }
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line)?;
    match line.trim() {
        "ok" => {
            // Reap the helper when it is done (someone else copied), so it
            // doesn't linger as a zombie while the app is running.
            std::thread::spawn(move || child.wait());
            Ok(())
        }
        "" => bail!("clipboard helper exited: {:?}", child.wait()?),
        err => bail!("{err}"),
    }
}

/// Entry point of the helper process: read PNG and JPEG from stdin, take
/// the clipboard, report "ok" on stdout, then serve until someone else copies.
pub fn serve_from_stdin() -> Result<()> {
    use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};
    let mut stdin = std::io::stdin().lock();
    let mut read_blob = || -> Result<Vec<u8>> {
        let mut len = [0u8; 8];
        stdin.read_exact(&mut len)?;
        let mut buf = vec![0u8; u64::from_le_bytes(len) as usize];
        stdin.read_exact(&mut buf)?;
        Ok(buf)
    };
    let png = read_blob()?;
    let jpeg = read_blob()?;
    let sources = vec![
        MimeSource {
            source: Source::Bytes(png.into_boxed_slice()),
            mime_type: MimeType::Specific("image/png".into()),
        },
        MimeSource {
            source: Source::Bytes(jpeg.into_boxed_slice()),
            mime_type: MimeType::Specific("image/jpeg".into()),
        },
    ];
    let mut opts = Options::new();
    opts.foreground(true);
    let mut out = std::io::stdout();
    match opts.prepare_copy_multi(sources) {
        Ok(prepared) => {
            writeln!(out, "ok")?;
            out.flush()?;
            // SAFETY: closing our own stdout fd; nothing else uses it.
            unsafe { libc::close(1) };
            prepared.serve()?;
            Ok(())
        }
        Err(e) => {
            writeln!(out, "{e}")?;
            Err(e.into())
        }
    }
}

/// Pipe `data` into a clipboard tool (`wl-copy` / `xclip`).
fn run_tool(tool: &str, args: &[&str], data: &[u8]) -> Result<()> {
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {tool} (is it installed?)"))?;
    child.stdin.take().unwrap().write_all(data)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("{tool} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}
