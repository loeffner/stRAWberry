//! Locate the JPEG previews embedded in raw files without decoding the raw data.
//!
//! Every mainstream raw format carries at least one embedded JPEG rendered by the
//! camera. Reading only that JPEG (a few MB out of a 45 MB CR3) is what makes
//! culling fast. Supported containers:
//!
//! * ISO-BMFF (Canon CR3): full-size JPEG in track 1, 1620x1080 `PRVW` box.
//! * TIFF-based (CR2, NEF, ARW, DNG, PEF, SRW, RW2, ORF, 3FR, ERF, …):
//!   `JPEGInterchangeFormat` tags, single-strip JPEG IFDs, Panasonic `JpgFromRaw`.
//! * Fujifilm RAF: fixed header pointing at the JPEG.
//!
//! Every candidate is validated by parsing its JPEG header: only 8-bit baseline /
//! progressive JPEGs count, which filters out lossless-JPEG raw data (CR2, DNG).

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// An embedded JPEG inside a raw file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preview {
    pub offset: u64,
    pub len: u64,
    pub width: u32,
    pub height: u32,
}

/// All embedded previews (largest first) plus the EXIF orientation (1..=8)
/// and the capture time.
#[derive(Debug, Clone)]
pub struct RawInfo {
    pub previews: Vec<Preview>,
    pub orientation: u8,
    /// When the photo was taken (EXIF `DateTimeOriginal`, else `DateTime`):
    /// seconds since 1970-01-01 00:00 on the camera's clock. The camera's
    /// time zone is unknown, so only differences are meaningful.
    pub captured: Option<f64>,
}

/// Metadata collected while walking a container.
#[derive(Default)]
struct Meta {
    orientation: Option<u8>,
    original: Option<f64>,
    modified: Option<f64>,
}

/// Parse an EXIF date `YYYY:MM:DD HH:MM:SS` (NUL / space padded).
pub fn parse_exif_time(b: &[u8]) -> Option<f64> {
    let b = b.get(..19)?;
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let s = std::str::from_utf8(&b[r]).ok()?;
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if y < 1970 || !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Days since the epoch (Howard Hinnant's days-from-civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + hh * 3600 + mm * 60 + ss) as f64)
}

impl RawInfo {
    /// Smallest preview that covers `min_w` x `min_h` (in stored orientation),
    /// or the largest one if none does.
    pub fn pick(&self, min_w: u32, min_h: u32) -> Option<Preview> {
        self.previews
            .iter()
            .rev()
            .find(|p| p.width >= min_w && p.height >= min_h)
            .or(self.previews.first())
            .copied()
    }
}

pub const RAW_EXTENSIONS: &[&str] = &[
    "3fr", "ari", "arw", "bay", "cr2", "cr3", "crw", "dcr", "dng", "erf", "fff", "gpr", "iiq",
    "k25", "kdc", "mef", "mos", "mrw", "nef", "nrw", "orf", "pef", "raf", "raw", "rw2", "rwl",
    "sr2", "srf", "srw", "x3f",
];

pub fn is_raw(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| RAW_EXTENSIONS.iter().any(|r| r.eq_ignore_ascii_case(e)))
}

struct Src<'a> {
    file: &'a File,
    len: u64,
}

impl Src<'_> {
    fn read(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        if off.checked_add(len as u64).is_none_or(|end| end > self.len) {
            bail!("read past end of file ({off}+{len} > {})", self.len);
        }
        let mut buf = vec![0u8; len];
        self.file.read_exact_at(&mut buf, off)?;
        Ok(buf)
    }

    /// Read up to `len` bytes, truncated at EOF.
    fn read_upto(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        let len = len.min(self.len.saturating_sub(off) as usize);
        self.read(off, len)
    }
}

/// Open a raw file for random access. Readahead is disabled: we read a few
/// small header ranges and then exactly one JPEG range, and on network shares
/// (SMB/NFS) the kernel would otherwise fetch megabytes around every small
/// read and saturate the link with data that is never used.
pub fn open(path: &Path) -> Result<File> {
    use std::os::fd::AsRawFd;
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    // SAFETY: plain syscall on a valid, open file descriptor.
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM);
    }
    Ok(file)
}

pub fn inspect(path: &Path) -> Result<RawInfo> {
    inspect_file(&open(path)?)
}

pub fn inspect_file(file: &File) -> Result<RawInfo> {
    let len = file.metadata()?.len();
    let src = Src { file, len };
    let head = src.read_upto(0, 96)?;
    if head.len() < 16 {
        bail!("file too small");
    }

    let mut candidates = Vec::new();
    let mut meta = Meta::default();

    if &head[4..8] == b"ftyp" {
        bmff(&src, &mut candidates, &mut meta)?;
    } else if head.starts_with(b"FUJIFILMCCD-RAW") {
        if head.len() >= 92 {
            let off = be32(&head[84..]) as u64;
            let l = be32(&head[88..]) as u64;
            candidates.push((off, l));
        }
    } else if &head[0..2] == b"II" || &head[0..2] == b"MM" {
        tiff(&src, 0, &mut candidates, &mut meta)?;
    } else {
        bail!("unknown raw container");
    }

    let mut previews = Vec::new();
    let mut jpeg_orientation = None;
    for (offset, len) in candidates {
        if len < 128 || offset.saturating_add(len) > src.len {
            continue;
        }
        if previews.iter().any(|p: &Preview| p.offset == offset) {
            continue;
        }
        // SOF usually sits within the first few KB; a large EXIF block can
        // push it out to ~64 KB.
        let header = |n: usize| src.read_upto(offset, (len as usize).min(n)).ok();
        let info = header(16 * 1024)
            .and_then(|h| jpeg_header(&h))
            .or_else(|| header(256 * 1024).and_then(|h| jpeg_header(&h)));
        if let Some(info) = info {
            if jpeg_orientation.is_none() {
                jpeg_orientation = info.orientation;
            }
            previews.push(Preview { offset, len, width: info.width, height: info.height });
        }
    }
    if previews.is_empty() {
        bail!("no embedded JPEG preview found");
    }
    previews.sort_by_key(|p| std::cmp::Reverse(p.width as u64 * p.height as u64));
    let orientation = meta.orientation.or(jpeg_orientation).filter(|o| (1..=8).contains(o));
    Ok(RawInfo {
        previews,
        orientation: orientation.unwrap_or(1),
        captured: meta.original.or(meta.modified),
    })
}

/// Read the JPEG bytes of a preview.
pub fn read_preview(file: &File, p: &Preview) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; p.len as usize];
    file.read_exact_at(&mut buf, p.offset)?;
    Ok(buf)
}

// ---------------------------------------------------------------------------
// ISO-BMFF (CR3)

const UUID_CANON: [u8; 16] = [
    0x85, 0xc0, 0xb6, 0x87, 0x82, 0x0f, 0x11, 0xe0, 0x81, 0x11, 0xf4, 0xce, 0x46, 0x2b, 0x6a, 0x48,
];
const UUID_PRVW: [u8; 16] = [
    0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d, 0x16,
];

/// Iterate boxes in `buf[start..end]`: yields (type, content_start, box_end).
fn boxes(buf: &[u8], start: usize, end: usize) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let mut size = be32(&buf[pos..]) as u64;
        let typ: [u8; 4] = buf[pos + 4..pos + 8].try_into().unwrap();
        let mut hdr = 8;
        if size == 1 {
            if pos + 16 > end {
                break;
            }
            size = be64(&buf[pos + 8..]);
            hdr = 16;
        } else if size == 0 {
            size = (end - pos) as u64;
        }
        if size < hdr as u64 || pos as u64 + size > end as u64 {
            break;
        }
        out.push((typ, pos + hdr, pos + size as usize));
        pos += size as usize;
    }
    out
}

fn find_box(buf: &[u8], start: usize, end: usize, typ: &[u8; 4]) -> Option<(usize, usize)> {
    boxes(buf, start, end).into_iter().find(|b| &b.0 == typ).map(|b| (b.1, b.2))
}

fn bmff(src: &Src, out: &mut Vec<(u64, u64)>, meta: &mut Meta) -> Result<()> {
    // Walk top-level box headers with small reads; only load `moov` fully.
    let mut pos = 0u64;
    for _ in 0..64 {
        if pos + 16 > src.len {
            break;
        }
        let h = src.read(pos, 16)?;
        let mut size = be32(&h) as u64;
        let typ = &h[4..8];
        let mut hdr = 8u64;
        if size == 1 {
            size = be64(&h[8..]);
            hdr = 16;
        } else if size == 0 {
            size = src.len - pos;
        }
        if size < hdr {
            break;
        }
        match typ {
            b"moov" if size < 64 << 20 => {
                let moov = src.read(pos + hdr, (size - hdr) as usize)?;
                parse_moov(&moov, out, meta)?;
            }
            b"uuid" => {
                let b = src.read_upto(pos + hdr, 96)?;
                if b.len() >= 16 && b[..16] == UUID_PRVW {
                    // uuid + 8 bytes, then PRVW box; JPEG follows a 16 byte header
                    // whose last u32 is the JPEG length. Search for SOI to be robust.
                    if let Some(i) = b[16..].windows(3).position(|w| w == [0xff, 0xd8, 0xff]) {
                        let i = 16 + i;
                        let jlen = be32(&b[i - 4..]) as u64;
                        out.push((pos + hdr + i as u64, jlen));
                    }
                }
            }
            b"mdat" => break,
            _ => {}
        }
        pos += size;
    }
    Ok(())
}

fn parse_moov(
    moov: &[u8],
    out: &mut Vec<(u64, u64)>,
    meta: &mut Meta,
) -> Result<()> {
    for (typ, start, end) in boxes(moov, 0, moov.len()) {
        if &typ == b"uuid" && end - start >= 16 && moov[start..start + 16] == UUID_CANON {
            if let Some((s, e)) = find_box(moov, start + 16, end, b"CMT1") {
                let tiff_buf = &moov[s..e];
                if let Some(o) = tiff_orientation(tiff_buf) {
                    meta.orientation = Some(o);
                }
            }
            // CMT2 is the Exif IFD itself; the capture time lives there.
            if let Some((s, e)) = find_box(moov, start + 16, end, b"CMT2")
                && let Some(t) = tiff_ascii(&moov[s..e], 0x9003).and_then(parse_exif_time)
            {
                meta.original = Some(t);
            }
        } else if &typ == b"trak" {
            let stbl = find_box(moov, start, end, b"mdia")
                .and_then(|(s, e)| find_box(moov, s, e, b"minf"))
                .and_then(|(s, e)| find_box(moov, s, e, b"stbl"));
            let Some((s, e)) = stbl else { continue };
            // The sample description says what a track holds: a `JPEG` box for
            // the full-size preview, `CMP1` for CRX raw data. Deciding from
            // metadata avoids touching the (huge) raw tracks at all.
            let is_raw_track = find_box(moov, s, e, b"stsd")
                .is_some_and(|(s, e)| moov[s..e].windows(4).any(|w| w == b"CMP1"));
            if is_raw_track {
                continue;
            }
            let size = find_box(moov, s, e, b"stsz").and_then(|(s, e)| {
                let b = &moov[s..e];
                if b.len() < 12 {
                    return None;
                }
                let fixed = be32(&b[4..]);
                let count = be32(&b[8..]);
                match (fixed, count) {
                    (0, 1) if b.len() >= 16 => Some(be32(&b[12..]) as u64),
                    (f, 1) if f != 0 => Some(f as u64),
                    _ => None,
                }
            });
            let off = if let Some((s, e)) = find_box(moov, s, e, b"co64") {
                (e - s >= 16 && be32(&moov[s + 4..]) == 1).then(|| be64(&moov[s + 8..]))
            } else if let Some((s, e)) = find_box(moov, s, e, b"stco") {
                (e - s >= 12 && be32(&moov[s + 4..]) == 1).then(|| be32(&moov[s + 8..]) as u64)
            } else {
                None
            };
            if let (Some(off), Some(size)) = (off, size) {
                out.push((off, size));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// TIFF family

#[derive(Clone, Copy)]
struct Endian(bool); // true = little

impl Endian {
    fn u16(self, b: &[u8]) -> u16 {
        let a = [b[0], b[1]];
        if self.0 { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) }
    }
    fn u32(self, b: &[u8]) -> u32 {
        let a = [b[0], b[1], b[2], b[3]];
        if self.0 { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
    }
}

struct Entry {
    tag: u16,
    typ: u16,
    count: u32,
    /// Raw 4-byte value/offset field.
    raw: [u8; 4],
}

impl Entry {
    fn scalar(&self, e: Endian) -> u32 {
        match self.typ {
            3 | 8 => e.u16(&self.raw) as u32,
            1 | 6 | 7 => self.raw[0] as u32,
            _ => e.u32(&self.raw),
        }
    }
}

fn tiff(
    src: &Src,
    base: u64,
    out: &mut Vec<(u64, u64)>,
    meta: &mut Meta,
) -> Result<()> {
    let h = src.read(base, 8)?;
    let e = Endian(&h[0..2] == b"II");
    let first = e.u32(&h[4..]) as u64;

    let read_ifd = |off: u64| -> Result<(Vec<Entry>, u64)> {
        let n = e.u16(&src.read(base + off, 2)?) as usize;
        if n == 0 || n > 1000 {
            bail!("bad IFD");
        }
        let b = src.read_upto(base + off + 2, n * 12 + 4)?;
        let mut entries = Vec::with_capacity(n);
        for i in 0..n.min(b.len() / 12) {
            let r = &b[i * 12..];
            entries.push(Entry {
                tag: e.u16(r),
                typ: e.u16(&r[2..]),
                count: e.u32(&r[4..]),
                raw: r[8..12].try_into().unwrap(),
            });
        }
        let next = if b.len() >= n * 12 + 4 { e.u32(&b[n * 12..]) as u64 } else { 0 };
        Ok((entries, next))
    };

    // (offset, is_ifd0)
    let mut queue: Vec<(u64, bool)> = vec![(first, true)];
    let mut seen = Vec::new();
    while let Some((off, is_ifd0)) = queue.pop() {
        if off == 0 || seen.contains(&off) || seen.len() > 32 || base + off >= src.len {
            continue;
        }
        seen.push(off);
        let Ok((entries, next)) = read_ifd(off) else { continue };
        if next != 0 {
            queue.push((next, false));
        }
        let get = |tag: u16| entries.iter().find(|x| x.tag == tag);

        if is_ifd0
            && let Some(o) = get(0x0112)
        {
            meta.orientation = Some(o.scalar(e) as u8);
        }
        // Capture time (Exif IFD) and modification time (IFD0).
        let text = |x: &Entry| {
            if x.typ != 2 || x.count < 19 {
                return None;
            }
            src.read(base + e.u32(&x.raw) as u64, 19).ok().and_then(|b| parse_exif_time(&b))
        };
        if let Some(t) = get(0x9003).and_then(text) {
            meta.original = Some(t);
        }
        if let Some(t) = get(0x0132).and_then(text) {
            meta.modified = Some(t);
        }
        // Pointer to the Exif IFD.
        if let Some(x) = get(0x8769) {
            queue.push((x.scalar(e) as u64, false));
        }
        // JPEGInterchangeFormat / Length
        if let (Some(o), Some(l)) = (get(0x0201), get(0x0202)) {
            out.push((base + o.scalar(e) as u64, l.scalar(e) as u64));
        }
        // Panasonic RW2 JpgFromRaw: an embedded blob holding a JPEG.
        if let Some(j) = get(0x002e)
            && j.typ == 7
            && j.count > 4
        {
            out.push((base + e.u32(&j.raw) as u64, j.count as u64));
        }
        // Single-strip JPEG-compressed IFD (CR2 IFD0, DNG previews).
        if let (Some(c), Some(so), Some(sc)) = (get(0x0103), get(0x0111), get(0x0117))
            && matches!(c.scalar(e), 6 | 7)
            && so.count == 1
            && sc.count == 1
        {
            out.push((base + so.scalar(e) as u64, sc.scalar(e) as u64));
        }
        // SubIFDs
        if let Some(s) = get(0x014a) {
            let n = s.count as usize;
            if n == 1 {
                queue.push((e.u32(&s.raw) as u64, false));
            } else if n <= 16
                && let Ok(b) = src.read(base + e.u32(&s.raw) as u64, n * 4)
            {
                for i in 0..n {
                    queue.push((e.u32(&b[i * 4..]) as u64, false));
                }
            }
        }
    }
    Ok(())
}

/// The 19 ASCII bytes of `tag` in IFD0 of an in-memory TIFF blob.
fn tiff_ascii(b: &[u8], tag: u16) -> Option<&[u8]> {
    if b.len() < 8 {
        return None;
    }
    let e = match &b[0..2] {
        b"II" => Endian(true),
        b"MM" => Endian(false),
        _ => return None,
    };
    let off = e.u32(&b[4..]) as usize;
    let n = e.u16(b.get(off..off + 2)?) as usize;
    for i in 0..n {
        let r = b.get(off + 2 + i * 12..off + 14 + i * 12)?;
        if e.u16(r) == tag && e.u16(&r[2..]) == 2 {
            let o = e.u32(&r[8..]) as usize;
            return b.get(o..o + 19);
        }
    }
    None
}

/// Orientation tag of IFD0 in an in-memory TIFF blob.
fn tiff_orientation(b: &[u8]) -> Option<u8> {
    if b.len() < 8 {
        return None;
    }
    let e = match &b[0..2] {
        b"II" => Endian(true),
        b"MM" => Endian(false),
        _ => return None,
    };
    let off = e.u32(&b[4..]) as usize;
    let n = e.u16(b.get(off..off + 2)?) as usize;
    for i in 0..n {
        let r = b.get(off + 2 + i * 12..off + 14 + i * 12)?;
        if e.u16(r) == 0x0112 {
            return Some(e.u16(&r[8..]) as u8);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// JPEG header

pub struct JpegInfo {
    pub width: u32,
    pub height: u32,
    pub orientation: Option<u8>,
}

/// Parse markers up to SOF. Returns `None` for anything that is not an 8-bit
/// baseline/extended/progressive JPEG (e.g. lossless raw data).
pub fn jpeg_header(b: &[u8]) -> Option<JpegInfo> {
    if b.len() < 4 || b[0] != 0xff || b[1] != 0xd8 {
        return None;
    }
    let mut pos = 2;
    let mut orientation = None;
    while pos + 4 <= b.len() {
        if b[pos] != 0xff {
            return None;
        }
        let m = b[pos + 1];
        if m == 0xff {
            pos += 1;
            continue;
        }
        let len = be16(&b[pos + 2..]) as usize;
        let seg = pos + 4;
        match m {
            0xc0..=0xc2 => {
                let s = b.get(seg..seg + 5)?;
                if s[0] != 8 {
                    return None;
                }
                let height = be16(&s[1..]) as u32;
                let width = be16(&s[3..]) as u32;
                if width == 0 || height == 0 {
                    return None;
                }
                return Some(JpegInfo { width, height, orientation });
            }
            0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => return None,
            0xe1 => {
                if let Some(s) = b.get(seg..pos + 2 + len)
                    && s.starts_with(b"Exif\0\0")
                {
                    orientation = tiff_orientation(&s[6..]);
                }
            }
            0xda | 0xd9 => return None,
            _ => {}
        }
        pos += 2 + len;
    }
    None
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}
fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs against the sample files in `testdata/` when present (they are
    /// not part of the repository).
    #[test]
    fn sample_files() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/shoot");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            eprintln!("skipping: {} not found", dir.display());
            return;
        };
        let mut n = 0;
        for p in rd.map(|e| e.unwrap().path()).filter(|p| is_raw(p)) {
            let info = inspect(&p).unwrap_or_else(|e| panic!("{}: {e:#}", p.display()));
            assert!((1..=8).contains(&info.orientation));
            let largest = info.previews[0];
            assert!(largest.width >= 256, "{}: {largest:?}", p.display());
            if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cr3")) {
                // Canon CR3: full-size JPEG plus the 1620x1080 PRVW.
                assert!(largest.width >= 4000, "{}: {largest:?}", p.display());
                assert!(info.previews.iter().any(|p| p.width == 1620 && p.height == 1080));
            }
            n += 1;
        }
        assert!(n > 0);
    }

    #[test]
    fn exif_time() {
        assert_eq!(parse_exif_time(b"1970:01:01 00:00:00"), Some(0.0));
        assert_eq!(parse_exif_time(b"2000:03:01 00:00:01\0"), Some(951_868_801.0));
        assert_eq!(parse_exif_time(b"2024:02:29 12:30:15"), Some(1_709_209_815.0));
        assert_eq!(parse_exif_time(b"    :  :     :  :  "), None);
    }

    #[test]
    fn rejects_lossless_jpeg() {
        // SOI, SOF3 (lossless) with 8-bit precision
        let b = [0xff, 0xd8, 0xff, 0xc3, 0, 11, 8, 0, 16, 0, 16, 1, 1, 0x11, 0];
        assert!(jpeg_header(&b).is_none());
        let b = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 16, 0, 32, 1, 1, 0x11, 0];
        let i = jpeg_header(&b).unwrap();
        assert_eq!((i.width, i.height), (32, 16));
    }
}
