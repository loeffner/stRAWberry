//! Folder listing and the reject / undo / delete-rejected file operations.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::preview::is_raw;

pub const REJECTED_DIR: &str = "rejected";

/// Raw files directly inside `dir`, sorted by file name.
pub fn scan(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file() || t.is_symlink()))
        .map(|e| e.path())
        .filter(|p| is_raw(p) && !p.file_name().unwrap().to_string_lossy().starts_with("._"))
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(files)
}

/// A rejection that can be undone.
#[derive(Debug, Clone)]
pub struct Rejection {
    /// (original path, path inside rejected/)
    pub moves: Vec<(PathBuf, PathBuf)>,
}

/// Files that belong to `raw`: the raw itself plus sidecars sharing its stem
/// (`IMG.xmp`, `IMG.CR3.xmp`, `IMG.acr`, `IMG.JPG`, …). Other raw files with
/// the same stem are left alone.
pub fn companions(raw: &Path) -> Result<Vec<PathBuf>> {
    let dir = raw.parent().context("no parent dir")?;
    let stem = raw.file_stem().context("no file stem")?.to_string_lossy().into_owned();
    let prefix = format!("{stem}.");
    let mut out = vec![raw.to_path_buf()];
    for e in fs::read_dir(dir)?.filter_map(|e| e.ok()) {
        let p = e.path();
        if p == raw || !e.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) && !is_raw(&p) {
            out.push(p);
        }
    }
    Ok(out)
}

pub fn reject(raw: &Path) -> Result<Rejection> {
    let dir = raw.parent().context("no parent dir")?;
    let rej = dir.join(REJECTED_DIR);
    fs::create_dir_all(&rej).with_context(|| format!("create {}", rej.display()))?;
    let mut moves = Vec::new();
    for src in companions(raw)? {
        let dst = rej.join(src.file_name().unwrap());
        if dst.exists() {
            bail!("{} already exists", dst.display());
        }
        fs::rename(&src, &dst)
            .with_context(|| format!("move {} -> {}", src.display(), dst.display()))?;
        moves.push((src, dst));
    }
    Ok(Rejection { moves })
}

pub fn unreject(r: &Rejection) -> Result<()> {
    for (orig, moved) in &r.moves {
        if orig.exists() {
            bail!("{} already exists", orig.display());
        }
        fs::rename(moved, orig)
            .with_context(|| format!("move {} -> {}", moved.display(), orig.display()))?;
    }
    Ok(())
}

/// Number of files in `dir/rejected`, if it exists.
pub fn rejected_count(dir: &Path) -> Option<usize> {
    fs::read_dir(dir.join(REJECTED_DIR)).ok().map(|r| r.count())
}

/// Permanently delete `dir/rejected`.
pub fn delete_rejected(dir: &Path) -> Result<usize> {
    let rej = dir.join(REJECTED_DIR);
    let n = rejected_count(dir).unwrap_or(0);
    fs::remove_dir_all(&rej).with_context(|| format!("delete {}", rej.display()))?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("strawberry-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reject_moves_sidecars_and_undo_restores() {
        let d = tmpdir("reject");
        for f in ["A.CR3", "A.xmp", "A.CR3.xmp", "A.acr", "A.dng", "AB.CR3", "B.CR3"] {
            fs::write(d.join(f), f).unwrap();
        }
        assert_eq!(scan(&d).unwrap().len(), 4);

        let r = reject(&d.join("A.CR3")).unwrap();
        assert_eq!(r.moves.len(), 4);
        let mut left: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["A.dng", "AB.CR3", "B.CR3", "rejected"]);
        assert_eq!(rejected_count(&d), Some(4));

        unreject(&r).unwrap();
        assert_eq!(rejected_count(&d), Some(0));
        assert!(d.join("A.acr").exists());

        reject(&d.join("B.CR3")).unwrap();
        assert_eq!(delete_rejected(&d).unwrap(), 1);
        assert!(!d.join(REJECTED_DIR).exists());
        assert_eq!(scan(&d).unwrap().len(), 3);
        fs::remove_dir_all(&d).unwrap();
    }
}
