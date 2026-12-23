//! Decode an embedded preview straight to (roughly) display resolution.
//!
//! libjpeg-turbo can decode at n/8 scale, which skips most of the IDCT work: a
//! 6960x4640 preview is decoded at 3/8 for a 1440p window. The remaining
//! downscale (always between 0.5x and 1x) is left to the GPU's linear filter,
//! which is free, whereas a CPU resize costs ~10 ms per image.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use turbojpeg::{Decompressor, Image, PixelFormat};

use crate::preview::{self, Preview};

/// RGBA image in *stored* orientation; `orientation` says how to display it.
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    /// RGBA pixels, one `u32` per pixel in memory order R, G, B, A (4-byte
    /// aligned so it can be reinterpreted as `egui::Color32` without a copy).
    pub rgba: Vec<u32>,
    pub orientation: u8,
    /// Size of the largest embedded JPEG (what 100% zoom shows).
    pub full_width: u32,
    pub full_height: u32,
    /// Size of the embedded JPEG this came from.
    pub source_width: u32,
    pub source_height: u32,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Timings {
    pub inspect: Duration,
    pub read: Duration,
    pub decode: Duration,
    pub bytes_read: u64,
}

impl Timings {
    pub fn total(&self) -> Duration {
        self.inspect + self.read + self.decode
    }
}

/// What resolution to load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// Smallest embedded preview covering half the target: shown instantly
    /// while the sharp version loads.
    Quick(u32, u32),
    /// Sharp at the given display size (display orientation).
    Fit(u32, u32),
    /// Largest preview at full resolution (for 100% zoom).
    Full,
    /// The actual raw data rendered by LibRaw, for the given display size
    /// (uses half-size demosaicing when that is enough).
    Raw(u32, u32),
    /// The actual raw data at full resolution (100% zoom).
    RawFull,
}

impl Level {
    pub fn is_raw(self) -> bool {
        matches!(self, Level::Raw(..) | Level::RawFull)
    }
}

/// Orientations 5..=8 swap width and height for display.
pub fn swaps_axes(orientation: u8) -> bool {
    orientation >= 5
}

pub fn load(path: &Path, level: Level, max_side: u32) -> Result<(Decoded, Timings)> {
    load_cancellable(path, level, max_side, &|| false)
}

/// Like [`load`]; `cancelled` is polled during long raw reads (see
/// [`crate::raw::Cancelled`]).
pub fn load_cancellable(
    path: &Path,
    level: Level,
    max_side: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Decoded, Timings)> {
    if level.is_raw() {
        return load_raw(path, level, max_side, cancelled);
    }
    let mut t = Timings::default();

    let t0 = Instant::now();
    let file = preview::open(path)?;
    let info = preview::inspect_file(&file)?;
    let orientation = info.orientation;
    let stored = |w: u32, h: u32| if swaps_axes(orientation) { (h, w) } else { (w, h) };
    let largest = info.previews[0];
    let (p, (tw, th)): (Preview, (u32, u32)) = match level {
        Level::Full => (largest, (u32::MAX, u32::MAX)),
        Level::Raw(..) | Level::RawFull => unreachable!("handled by load_raw"),
        Level::Fit(w, h) => {
            let (w, h) = stored(w, h);
            let (fw, fh) = fit(largest.width, largest.height, w, h);
            (smallest_covering(&info, fw, fh), (w, h))
        }
        Level::Quick(w, h) => {
            let (w, h) = stored(w, h);
            let (fw, fh) = fit(largest.width, largest.height, w / 2, h / 2);
            (smallest_covering(&info, fw, fh), (w, h))
        }
    };
    t.inspect = t0.elapsed();

    let t0 = Instant::now();
    let jpeg = preview::read_preview(&file, &p)?;
    t.read = t0.elapsed();
    t.bytes_read = jpeg.len() as u64;

    let (tw, th) = fit(p.width, p.height, tw, th);
    let t0 = Instant::now();
    let (w, h, rgba) = decode_scaled(&jpeg, tw, th, max_side)?;
    t.decode = t0.elapsed();

    Ok((
        Decoded {
            width: w,
            height: h,
            rgba,
            orientation,
            full_width: largest.width,
            full_height: largest.height,
            source_width: p.width,
            source_height: p.height,
        },
        t,
    ))
}

fn smallest_covering(info: &preview::RawInfo, w: u32, h: u32) -> Preview {
    info.previews
        .iter()
        .rev()
        .find(|p| p.width >= w && p.height >= h)
        .copied()
        .unwrap_or(info.previews[0])
}

/// Fit `w`x`h` into `tw`x`th` keeping aspect ratio; never upscales.
pub fn fit(w: u32, h: u32, tw: u32, th: u32) -> (u32, u32) {
    let s = (tw as f64 / w as f64).min(th as f64 / h as f64).min(1.0);
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

/// Decode with the smallest DCT scaling factor that still yields >= `tw`x`th`
/// (and stays within the GPU's `max_side`).
fn decode_scaled(jpeg: &[u8], tw: u32, th: u32, max_side: u32) -> Result<(u32, u32, Vec<u32>)> {
    thread_local! {
        static DEC: std::cell::RefCell<Option<Decompressor>> = const { std::cell::RefCell::new(None) };
    }
    DEC.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(Decompressor::new()?);
        }
        let d = slot.as_mut().unwrap();
        let header = d.read_header(jpeg).context("jpeg header")?;
        let mut factors: Vec<_> = Decompressor::supported_scaling_factors()
            .into_iter()
            .filter(|f| f.num() <= f.denom())
            .filter(|f| {
                let s = header.scaled(*f);
                s.width.max(s.height) <= max_side as usize
            })
            .collect();
        factors.sort_by_key(|f| header.scaled(*f).width);
        let best = factors
            .iter()
            .find(|f| {
                let s = header.scaled(**f);
                s.width >= tw as usize && s.height >= th as usize
            })
            .or(factors.last())
            .copied()
            .context("no usable scaling factor")?;
        d.set_scaling_factor(best)?;
        let s = header.scaled(best);
        let (w, h) = (s.width, s.height);
        let mut pixels = vec![0u32; w * h];
        d.decompress(
            jpeg,
            Image { pixels: bytemuck::cast_slice_mut(pixels.as_mut_slice()), width: w, pitch: w * 4, height: h, format: PixelFormat::RGBA },
        )?;
        Ok((w as u32, h as u32, pixels))
    })
}


fn load_raw(
    path: &Path,
    level: Level,
    max_side: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Decoded, Timings)> {
    let t0 = Instant::now();
    let fit = |orientation: u8| match level {
        Level::Raw(w, h) if swaps_axes(orientation) => Some((h, w)),
        Level::Raw(w, h) => Some((w, h)),
        _ => None,
    };
    let r = crate::raw::render(path, fit, cancelled)?;
    if r.width.max(r.height) > max_side {
        anyhow::bail!("raw image {}x{} exceeds the GPU texture limit", r.width, r.height);
    }
    let t = Timings { decode: t0.elapsed(), ..Default::default() };
    Ok((
        Decoded {
            width: r.width,
            height: r.height,
            rgba: r.rgba,
            orientation: r.orientation,
            full_width: r.full_width,
            full_height: r.full_height,
            source_width: r.full_width,
            source_height: r.full_height,
        },
        t,
    ))
}
