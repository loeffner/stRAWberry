//! Colours of the UI.
//!
//! The defaults are the Gruvbox palette of the desktop (mushell's
//! `config/palette.json`). Override them in `$XDG_CONFIG_HOME/strawberry/theme`
//! (default `~/.config/strawberry/theme`), one `name = #rrggbb` per line; the
//! Home Manager module writes that file from `programs.strawberry.theme`.
//! Unknown names and bad values are reported on stderr and ignored.

use std::path::PathBuf;
use std::sync::OnceLock;

use eframe::egui::Color32;

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// Photo area and browser body.
    pub background: Color32,
    /// Status bar, footers, the scene overview header.
    pub panel: Color32,
    /// Placeholders and thumbnail frames.
    pub card: Color32,
    /// Separators and the stack edges behind multi-photo scenes.
    pub divider: Color32,
    /// Primary text.
    pub text: Color32,
    /// Secondary labels.
    pub text_mid: Color32,
    /// Dimmed text: counts, hints, empty states.
    pub text_dim: Color32,
    /// Selection and folders.
    pub accent: Color32,
    /// Raw files, the current scene, messages.
    pub highlight: Color32,
    /// Errors.
    pub danger: Color32,
}

fn hex(s: &str) -> Option<Color32> {
    let s = s.strip_prefix('#')?;
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some(Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

impl Default for Theme {
    fn default() -> Self {
        let c = |s| hex(s).unwrap();
        Theme {
            background: c("#1d2021"),
            panel: c("#282828"),
            card: c("#3c3836"),
            divider: c("#504945"),
            text: c("#ebdbb2"),
            text_mid: c("#a89984"),
            text_dim: c("#928374"),
            accent: c("#458588"),
            highlight: c("#d79921"),
            danger: c("#fb4934"),
        }
    }
}

impl Theme {
    fn slot(&mut self, name: &str) -> Option<&mut Color32> {
        Some(match name {
            "background" => &mut self.background,
            "panel" => &mut self.panel,
            "card" => &mut self.card,
            "divider" => &mut self.divider,
            "text" => &mut self.text,
            "text_mid" => &mut self.text_mid,
            "text_dim" => &mut self.text_dim,
            "accent" => &mut self.accent,
            "highlight" => &mut self.highlight,
            "danger" => &mut self.danger,
            _ => return None,
        })
    }

    /// Apply the contents of a theme file. Returns one message per problem.
    pub fn apply(&mut self, text: &str) -> Vec<String> {
        let mut problems = Vec::new();
        for (n, line) in text.lines().enumerate() {
            // `#` starts a colour value, so only whole-line comments are skipped.
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((name, rest)) = line.split_once('=') else {
                problems.push(format!("theme line {}: expected `name = #rrggbb`", n + 1));
                continue;
            };
            // Anything after the value (a trailing comment) is ignored.
            let name = name.trim();
            let value = rest.split_whitespace().next().unwrap_or("");
            let Some(slot) = self.slot(name) else {
                problems.push(format!("theme line {}: unknown colour `{name}`", n + 1));
                continue;
            };
            match hex(value) {
                Some(c) => *slot = c,
                None => problems.push(format!("theme line {}: `{value}` is not #rrggbb", n + 1)),
            }
        }
        problems
    }

    /// The default theme with the user's file applied, plus any problems.
    pub fn load() -> (Theme, Vec<String>) {
        let mut theme = Theme::default();
        let Some(path) = path() else { return (theme, Vec::new()) };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let problems = theme.apply(&text);
                (theme, problems)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (theme, Vec::new()),
            Err(e) => (theme, vec![format!("cannot read {}: {e}", path.display())]),
        }
    }
}

/// `$XDG_CONFIG_HOME/strawberry/theme`, or `~/.config/strawberry/theme`.
pub fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("strawberry").join("theme"))
}

static CURRENT: OnceLock<Theme> = OnceLock::new();

/// The theme in use. Loaded on first call; problems are printed once.
pub fn get() -> &'static Theme {
    CURRENT.get_or_init(|| {
        let (theme, problems) = Theme::load();
        for p in problems {
            eprintln!("stRAWberry: {p}");
        }
        theme
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_gruvbox() {
        let t = Theme::default();
        assert_eq!(t.panel, Color32::from_rgb(0x28, 0x28, 0x28));
        assert_eq!(t.danger, Color32::from_rgb(0xfb, 0x49, 0x34));
    }

    #[test]
    fn applies_overrides_and_reports_problems() {
        let mut t = Theme::default();
        let problems = t.apply(
            "# my colours\n\
             accent = #ff8000   # orange\n\
             bogus = #000000\n\
             text = ebdbb2\n\
             highlight = #12345\n",
        );
        assert_eq!(t.accent, Color32::from_rgb(0xff, 0x80, 0x00));
        assert_eq!(t.text, Theme::default().text, "missing # keeps the default");
        assert_eq!(t.highlight, Theme::default().highlight);
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn every_name_is_settable() {
        const NAMES: [&str; 10] = [
            "background", "panel", "card", "divider", "text", "text_mid", "text_dim", "accent", "highlight", "danger",
        ];
        let mut t = Theme::default();
        for n in NAMES {
            assert!(t.slot(n).is_some(), "{n}");
        }
    }
}
