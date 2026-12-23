//! Render the actual raw sensor data with LibRaw (demosaic, camera white
//! balance, sRGB). Much slower than the embedded JPEG, so it is only used on
//! request (`r` in the UI).

use std::ffi::CStr;
use std::path::Path;

use anyhow::{Context, Result, bail};

#[allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code, clippy::all)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/libraw.rs"));
}

pub struct RawImage {
    /// Output size (stored orientation).
    pub width: u32,
    pub height: u32,
    /// RGBA, one `u32` per pixel in memory order R, G, B, A.
    pub rgba: Vec<u32>,
    /// EXIF-style orientation (1..=8).
    pub orientation: u8,
    /// Full-resolution output size (stored orientation): what 100% zoom shows.
    pub full_width: u32,
    pub full_height: u32,
}

struct Handle(*mut ffi::libraw_data_t);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: created by libraw_init, closed exactly once.
        unsafe { ffi::libraw_close(self.0) }
    }
}

fn check(code: i32, what: &str) -> Result<()> {
    if code != 0 {
        // SAFETY: libraw_strerror returns a static C string.
        let msg = unsafe { CStr::from_ptr(ffi::libraw_strerror(code)) };
        bail!("LibRaw {what}: {}", msg.to_string_lossy());
    }
    Ok(())
}

/// Decode and render `path`. With `fit = Some((w, h))` (stored orientation)
/// LibRaw's fast half-size mode is used when it still covers `w`x`h`;
/// `None` renders at full resolution.
pub fn render(
    path: &Path,
    fit: impl Fn(u8) -> Option<(u32, u32)>,
    cancelled: &dyn Fn() -> bool,
) -> Result<RawImage> {
    // One big sequential read: LibRaw reading the file itself issues many
    // small reads, each a round trip on network shares (3x slower over SMB).
    let data = read_cancellable(path, cancelled)?;
    // SAFETY: straightforward use of the LibRaw C API; the handle is owned by
    // `Handle` and every returned pointer is checked before use.
    unsafe {
        let h = Handle(ffi::libraw_init(0));
        if h.0.is_null() {
            bail!("libraw_init failed");
        }
        let lr = &mut *h.0;
        check(ffi::libraw_open_buffer(lr, data.as_ptr().cast(), data.len()), "open")?;

        let orientation = match lr.sizes.flip {
            3 => 3,
            5 => 8,
            6 => 6,
            _ => 1,
        };
        let (full_w, full_h) = (lr.sizes.width as u32, lr.sizes.height as u32);
        let half = fit(orientation).is_some_and(|(w, h)| {
            let s = (w as f64 / full_w as f64).min(h as f64 / full_h as f64);
            s <= 0.5
        });

        let p = &mut lr.params;
        p.half_size = half as i32;
        p.use_camera_wb = 1;
        p.use_auto_wb = 0;
        p.output_color = 1; // sRGB
        p.output_bps = 8;
        p.user_flip = 0; // we rotate on the GPU like for previews
        check(ffi::libraw_unpack(lr), "unpack")?;
        check(ffi::libraw_dcraw_process(lr), "process")?;

        let mut err = 0;
        let img = ffi::libraw_dcraw_make_mem_image(lr, &mut err);
        check(err, "make image")?;
        if img.is_null() {
            bail!("LibRaw returned no image");
        }
        let im = &*img;
        let result = if im.type_ != ffi::LibRaw_image_formats_LIBRAW_IMAGE_BITMAP
            || im.colors != 3
            || im.bits != 8
        {
            Err(anyhow::anyhow!("unexpected LibRaw output ({} colors, {} bits)", im.colors, im.bits))
        } else {
            let (w, hgt) = (im.width as usize, im.height as usize);
            let src = std::slice::from_raw_parts(im.data.as_ptr(), w * hgt * 3);
            let rgba = src
                .as_chunks::<3>()
                .0
                .iter()
                .map(|[r, g, b]| u32::from_ne_bytes([*r, *g, *b, 255]))
                .collect();
            Ok(RawImage {
                width: w as u32,
                height: hgt as u32,
                rgba,
                orientation,
                full_width: full_w,
                full_height: full_h,
            })
        };
        ffi::libraw_dcraw_clear_mem(img);
        result
    }
}

/// Limits *prefetch* renders (the image on screen never waits for this).
/// LibRaw already uses all cores (OpenMP) for one image. Running many renders
/// at once would only make each of them, including the one on screen, slower;
/// two at a time keeps the CPU busy while I/O and unpacking overlap.
pub mod gate {
    use std::sync::{Condvar, Mutex};

    const MAX_CONCURRENT: usize = 2;
    static RUNNING: Mutex<usize> = Mutex::new(0);
    static FREED: Condvar = Condvar::new();

    pub struct Slot(());

    impl Drop for Slot {
        fn drop(&mut self) {
            *RUNNING.lock().unwrap() -= 1;
            FREED.notify_one();
        }
    }

    pub fn acquire() -> Slot {
        let mut n = RUNNING.lock().unwrap();
        while *n >= MAX_CONCURRENT {
            n = FREED.wait(n).unwrap();
        }
        *n += 1;
        Slot(())
    }
}

/// Returned (inside `anyhow::Error`) when a render was abandoned because the
/// image is no longer needed.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Read the whole file in 4 MB chunks (~40 ms each on 1 GbE), checking
/// `cancelled` in between, so an unwanted prefetch frees the link quickly.
fn read_cancellable(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>> {
    use std::io::Read;
    const CHUNK: usize = 4 << 20;
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let len = f.metadata()?.len() as usize;
    let mut data = vec![0u8; len];
    let mut pos = 0;
    while pos < len {
        if cancelled() {
            return Err(Cancelled.into());
        }
        let end = (pos + CHUNK).min(len);
        f.read_exact(&mut data[pos..end]).with_context(|| format!("read {}", path.display()))?;
        pos = end;
    }
    Ok(data)
}
