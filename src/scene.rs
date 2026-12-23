//! Group a folder's photos into scenes by capture time.
//!
//! A scene is a run of consecutive photos with no long pause in between: a
//! burst, or a few minutes spent at one spot. A pause longer than the *gap*
//! starts a new scene. The gap adapts to the shoot (see [`auto_gap`]), so a
//! slow street walk and a fast sports burst both come out sensibly, and the
//! user can still halve or double it.

use std::ops::Range;

/// Never split on pauses shorter than this (seconds): bursts and quick
/// reframing belong to one scene.
pub const MIN_GAP: f64 = 15.0;
/// Never need a gap longer than this (seconds).
pub const MAX_GAP: f64 = 6.0 * 3600.0;

/// Absolute time difference between neighbouring photos; photos without a
/// time inherit the previous one's.
fn gaps(times: &[Option<f64>]) -> Vec<f64> {
    let mut last: Option<f64> = None;
    let mut out = Vec::with_capacity(times.len());
    for t in times {
        out.push(match (last, t) {
            (Some(l), Some(t)) => (t - l).abs(),
            _ => 0.0,
        });
        if t.is_some() {
            last = *t;
        }
    }
    out
}

/// Aim for scenes of about this many photos when picking the gap.
const TARGET_SCENE: usize = 10;

/// A gap that suits this shoot. Shooting rhythm varies too much for one
/// fixed pause, so break at the biggest pauses instead: enough of them for
/// scenes of roughly [`TARGET_SCENE`] photos, but never at a pause shorter
/// than [`MIN_GAP`] (bursts and quick reframing stay together) or longer
/// than needed to isolate the biggest one.
pub fn auto_gap(times: &[Option<f64>]) -> f64 {
    let mut g: Vec<f64> = gaps(times).into_iter().skip(1).collect();
    if g.is_empty() {
        return MIN_GAP;
    }
    g.sort_by(|a, b| b.total_cmp(a));
    let breaks = (times.len() / TARGET_SCENE).clamp(1, g.len());
    // Break at the `breaks` largest pauses (`split` breaks on `gap < pause`).
    (g[breaks - 1] - 0.5).clamp(MIN_GAP, MAX_GAP)
}

/// Split into scenes: ranges of indices that tile `0..times.len()`.
pub fn split(times: &[Option<f64>], gap: f64) -> Vec<Range<usize>> {
    let mut scenes = Vec::new();
    let mut start = 0;
    for (i, g) in gaps(times).into_iter().enumerate() {
        if i > 0 && g > gap {
            scenes.push(start..i);
            start = i;
        }
    }
    if !times.is_empty() {
        scenes.push(start..times.len());
    }
    scenes
}

/// What is known about when a photo was taken.
#[derive(Debug, Clone, Copy, Default)]
pub struct Stamp {
    /// EXIF capture time (camera clock).
    pub exif: Option<f64>,
    /// File modification time (a fallback; different clock and time zone).
    pub mtime: Option<f64>,
}

/// Read the capture time from the raw's header and its modification time.
pub fn stamp(path: &std::path::Path) -> Stamp {
    let exif = crate::preview::inspect(path).ok().and_then(|i| i.captured);
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64());
    Stamp { exif, mtime }
}

/// The times to group by. EXIF times if every photo has one; otherwise file
/// times for all of them, because the two clocks cannot be compared.
pub fn times(stamps: &[Stamp]) -> Vec<Option<f64>> {
    let exif = stamps.iter().all(|s| s.exif.is_some());
    stamps.iter().map(|s| if exif { s.exif } else { s.mtime }).collect()
}

/// Index of the scene containing photo `i`.
pub fn scene_of(scenes: &[Range<usize>], i: usize) -> usize {
    scenes.partition_point(|s| s.end <= i).min(scenes.len().saturating_sub(1))
}

/// `HH:MM` of a capture time (the camera's clock).
pub fn clock(t: f64) -> String {
    let s = t.rem_euclid(86400.0) as u32;
    format!("{:02}:{:02}", s / 3600, s / 60 % 60)
}

/// Human duration: `45 s`, `12 min`, `2 h 05`.
pub fn duration(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        _ => format!("{} h {:02}", s / 3600, s / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(v: &[f64]) -> Vec<Option<f64>> {
        v.iter().map(|&x| Some(x)).collect()
    }

    #[test]
    fn splits_on_long_pauses() {
        let times = t(&[0.0, 2.0, 4.0, 300.0, 303.0, 900.0]);
        assert_eq!(split(&times, 60.0), vec![0..3, 3..5, 5..6]);
        assert_eq!(split(&times, 1000.0), vec![0..6]);
        assert!(split(&[], 60.0).is_empty());
    }

    #[test]
    fn missing_times_stay_in_the_scene() {
        let times = vec![Some(0.0), None, Some(5.0), None, Some(1000.0)];
        assert_eq!(split(&times, 60.0), vec![0..4, 4..5]);
    }

    #[test]
    fn auto_gap_adapts() {
        // One continuous burst: nothing worth splitting.
        let burst: Vec<f64> = (0..50).map(|i| i as f64).collect();
        assert_eq!(auto_gap(&t(&burst)), MIN_GAP);
        assert_eq!(split(&t(&burst), auto_gap(&t(&burst))), vec![0..50]);
        // Three bursts with pauses of 5 and 2 minutes between them.
        let times: Vec<f64> = (0..60)
            .map(|i| i as f64 + [0.0, 300.0, 420.0][i / 20])
            .collect();
        let times = t(&times);
        assert_eq!(split(&times, auto_gap(&times)), vec![0..20, 20..40, 40..60]);
        // A slow walk, one shot every 2 hours: every shot is a scene.
        let slow = t(&(0..5).map(|i| i as f64 * 7200.0).collect::<Vec<_>>());
        assert_eq!(split(&slow, auto_gap(&slow)).len(), 5);
    }

    #[test]
    fn finds_scene_of_photo() {
        let scenes = vec![0..3, 3..5, 5..6];
        assert_eq!([0, 2, 3, 4, 5].map(|i| scene_of(&scenes, i)), [0, 0, 1, 1, 2]);
    }

    #[test]
    fn formats() {
        assert_eq!(clock(14.0 * 3600.0 + 125.0), "14:02");
        assert_eq!(duration(45.0), "45 s");
        assert_eq!(duration(720.0), "12 min");
        assert_eq!(duration(7500.0), "2 h 05");
    }
}
