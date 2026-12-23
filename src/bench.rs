//! `strawberry bench <folder>`: measure the image pipeline without a GUI.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::decode::{self, Level, Timings};
use crate::folder;

pub struct Opts {
    pub dir: PathBuf,
    pub size: (u32, u32),
    pub threads: usize,
    pub cold: bool,
}

/// Drop a file from the page cache so the next read hits the disk / network.
pub fn evict(path: &Path) {
    use std::os::fd::AsRawFd;
    if let Ok(f) = std::fs::File::open(path) {
        // SAFETY: plain syscall on a valid, open file descriptor.
        unsafe {
            libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    let i = ((sorted.len().max(1) - 1) as f64 * p).round() as usize;
    sorted.get(i).copied().unwrap_or(0.0)
}

fn row(name: &str, mut v: Vec<f64>) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
    println!(
        "  {name:<8} mean {mean:6.1} ms   p50 {:6.1}   p95 {:6.1}   max {:6.1}",
        pct(&v, 0.5),
        pct(&v, 0.95),
        v.last().copied().unwrap_or(0.0)
    );
}

pub fn run(o: Opts) -> Result<()> {
    let files = folder::scan(&o.dir)?;
    if files.is_empty() {
        bail!("no raw files in {}", o.dir.display());
    }
    let max_side = 16384;
    println!(
        "{} raw files in {}  |  display {}x{}  |  page cache: {}",
        files.len(),
        o.dir.display(),
        o.size.0,
        o.size.1,
        if o.cold { "evicted before each pass (cold)" } else { "warm" }
    );

    let (w, h) = o.size;
    let mut failures = 0;
    for (name, level) in [
        ("QUICK (instant placeholder)", Level::Quick(w, h)),
        ("FIT (sharp, display resolution)", Level::Fit(w, h)),
        ("FULL (100% zoom)", Level::Full),
        ("RAW (LibRaw, display resolution)", Level::Raw(w, h)),
        ("RAW FULL (LibRaw, 100% zoom)", Level::RawFull),
    ] {
        println!("\n== {name}");
        // Warm-up: thread-local decompressor, and the page cache when warm.
        for f in files.iter().take(if o.cold { 1 } else { files.len() }) {
            let _ = decode::load(f, level, max_side);
        }

        if o.cold {
            evict_all(&files);
        }
        let mut all: Vec<Timings> = Vec::new();
        let mut sizes = std::collections::BTreeMap::<String, usize>::new();
        for f in &files {
            match decode::load(f, level, max_side) {
                Ok((d, t)) => {
                    let k = format!("{}x{} -> {}x{}", d.source_width, d.source_height, d.width, d.height);
                    *sizes.entry(k).or_default() += 1;
                    all.push(t);
                }
                Err(e) => {
                    failures += 1;
                    eprintln!("  FAILED {}: {e:#}", f.display());
                }
            }
        }
        println!("  latency per image (1 thread):");
        row("inspect", all.iter().map(|t| ms(t.inspect)).collect());
        row("read", all.iter().map(|t| ms(t.read)).collect());
        row("decode", all.iter().map(|t| ms(t.decode)).collect());
        row("TOTAL", all.iter().map(|t| ms(t.total())).collect());
        let mb = all.iter().map(|t| t.bytes_read as f64).sum::<f64>() / all.len().max(1) as f64 / 1e6;
        println!("  avg bytes read: {mb:.2} MB;  embedded JPEG -> decoded size:");
        for (k, v) in &sizes {
            println!("    {v:3}x  {k}");
        }

        if o.cold {
            evict_all(&files);
        }
        let next = AtomicUsize::new(0);
        let par: std::sync::Mutex<Vec<Timings>> = Default::default();
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..o.threads {
                s.spawn(|| {
                    while let Some(f) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                        if let Ok((_, t)) = decode::load(f, level, max_side) {
                            par.lock().unwrap().push(t);
                        }
                    }
                });
            }
        });
        let el = t0.elapsed();
        let par = par.into_inner().unwrap();
        let avg = |g: fn(&Timings) -> Duration| {
            par.iter().map(|t| ms(g(t))).sum::<f64>() / par.len().max(1) as f64
        };
        println!(
            "  throughput ({} threads): {:.0} images/s   (per image while parallel: inspect {:.1} ms, read {:.1} ms, decode {:.1} ms)",
            o.threads,
            files.len() as f64 / el.as_secs_f64(),
            avg(|t| t.inspect),
            avg(|t| t.read),
            avg(|t| t.decode),
        );
    }
    if failures > 0 {
        bail!("{failures} loads failed");
    }
    Ok(())
}

/// Evict all files, then wait so that network filesystems drop the handles
/// they keep open after close (CIFS `closetimeo`): the timed open must be cold.
pub fn evict_all(files: &[PathBuf]) {
    files.iter().for_each(|f| evict(f));
    std::thread::sleep(Duration::from_millis(1500));
}
