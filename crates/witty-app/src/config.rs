//! JSONC configuration.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use witty_core::color::{Palette, parse_color};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub font: FontSettings,
    pub window: WindowSettings,
    pub colors: ColorSettings,
    pub scrollback: usize,
    pub shell: Option<String>,
    pub cursor_blink: bool,
    /// Cursor trail animation in milliseconds: the cursor must rest this long
    /// before a long jump leaves a trail. Zero disables it.
    pub cursor_trail: u64,
    /// Fastest and slowest catch-up times of the trail, in seconds.
    pub cursor_trail_decay: [f32; 2],
    /// Smallest cursor jump, in cells, that leaves a trail.
    pub cursor_trail_start_threshold: usize,
    pub copy_on_select: bool,
    /// Dissolve erased text into dust particles when erasing multiple characters.
    pub erase_dust: bool,
    /// Soft per-glyph bloom when copying a selection.
    pub copy_bloom: bool,
    /// Smooth subpixel vertical decay when scrolling scrollback.
    pub smooth_scroll: bool,
    /// Text renderer: `auto` tries Vulkan first, `gpu` forces Vulkan and `cpu`
    /// forces the software fallback.
    pub renderer: RendererChoice,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RendererChoice {
    #[default]
    Auto,
    Gpu,
    Cpu,
}

impl RendererChoice {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "gpu" | "vulkan" => Some(Self::Gpu),
            "cpu" | "software" => Some(Self::Cpu),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FontSettings {
    /// Family name, or `null` for the system monospace font.
    pub family: Option<String>,
    /// Size in points at scale factor 1.
    pub size: f32,
    pub line_height: f32,
    pub ligatures: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowSettings {
    pub width: u32,
    pub height: u32,
    /// Padding in logical pixels.
    pub padding: u32,
    pub decorations: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorSettings {
    pub foreground: String,
    pub background: String,
    pub cursor: String,
    pub selection: String,
    pub palette: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            font: FontSettings::default(),
            window: WindowSettings::default(),
            colors: ColorSettings::default(),
            scrollback: 10_000,
            shell: None,
            cursor_blink: true,
            cursor_trail: 150,
            cursor_trail_decay: [0.1, 0.4],
            cursor_trail_start_threshold: 2,
            copy_on_select: false,
            erase_dust: false,
            copy_bloom: false,
            smooth_scroll: false,
            renderer: RendererChoice::Auto,
        }
    }
}

impl Default for FontSettings {
    fn default() -> Self {
        Self {
            family: None,
            size: 14.0,
            line_height: 1.0,
            ligatures: true,
        }
    }
}

impl Default for WindowSettings {
    fn default() -> Self {
        Self {
            width: 1000,
            height: 640,
            padding: 4,
            decorations: true,
        }
    }
}

impl Default for ColorSettings {
    fn default() -> Self {
        let palette = Palette::default();
        Self {
            foreground: hex(palette.foreground),
            background: hex(palette.background),
            cursor: hex(palette.cursor),
            selection: hex(palette.selection),
            palette: palette.ansi.iter().map(|color| hex(*color)).collect(),
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        if let Ok(dir) = std::env::var("XDG_CONFIG_HOME")
            && !dir.is_empty()
        {
            return PathBuf::from(dir).join("witty").join("config.jsonc");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("witty")
                .join("config.jsonc");
        }
        PathBuf::from("witty.jsonc")
    }

    pub fn load(path: &Path) -> Self {
        match Self::try_load(path) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "failed to load config, using defaults");
                Self::default()
            }
        }
    }

    /// Load and sanitize the config, returning an error instead of falling back
    /// to defaults when the file exists but cannot be read or parsed.
    pub fn try_load(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let config: Self = json5::from_str(&text)?;
                Ok(config.sanitized())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config.jsonc");
        let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
        if let Err(error) = std::fs::write(&tmp_path, text + "\n") {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(error);
        }
        if let Err(error) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(error);
        }
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        if !self.font.size.is_finite() {
            self.font.size = FontSettings::default().size;
        }
        if !self.font.line_height.is_finite() {
            self.font.line_height = FontSettings::default().line_height;
        }
        self.font.size = self.font.size.clamp(6.0, 72.0);
        self.font.line_height = self.font.line_height.clamp(0.8, 3.0);
        self.window.width = self.window.width.clamp(200, 16_384);
        self.window.height = self.window.height.clamp(120, 16_384);
        self.window.padding = self.window.padding.min(64);
        self.scrollback = self.scrollback.min(1_000_000);
        self.cursor_trail = self.cursor_trail.min(5_000);
        let [fast, slow] = self.cursor_trail_decay;
        let fast = if fast.is_finite() {
            fast.clamp(0.02, 2.0)
        } else {
            0.1
        };
        let slow = if slow.is_finite() {
            slow.clamp(fast, 2.0)
        } else {
            0.4
        };
        self.cursor_trail_decay = [fast, slow];
        self.cursor_trail_start_threshold = self.cursor_trail_start_threshold.min(50);
        if self.colors.palette.len() < 16 {
            let defaults = ColorSettings::default().palette;
            while self.colors.palette.len() < 16 {
                self.colors
                    .palette
                    .push(defaults[self.colors.palette.len()].clone());
            }
        }
        self.colors.palette.truncate(16);
        self
    }

    pub fn palette(&self) -> Palette {
        let mut palette = Palette::default();
        for (index, spec) in self.colors.palette.iter().take(16).enumerate() {
            if let Some(color) = parse_color(spec.as_bytes()) {
                palette.ansi[index] = color;
            }
        }
        if let Some(color) = parse_color(self.colors.foreground.as_bytes()) {
            palette.foreground = color;
        }
        if let Some(color) = parse_color(self.colors.background.as_bytes()) {
            palette.background = color;
        }
        if let Some(color) = parse_color(self.colors.cursor.as_bytes()) {
            palette.cursor = color;
        }
        if let Some(color) = parse_color(self.colors.selection.as_bytes()) {
            palette.selection = color;
        }
        palette
    }

    pub fn shell_program(&self) -> String {
        self.shell
            .clone()
            .filter(|shell| !shell.trim().is_empty())
            .or_else(|| {
                std::env::var("SHELL")
                    .ok()
                    .filter(|shell| !shell.is_empty())
            })
            .unwrap_or_else(|| "/bin/sh".to_string())
    }
}

fn hex(color: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jsonc_with_defaults() {
        let config: Config = json5::from_str(
            r#"{
                // a comment is fine
                font: { family: "Hack", size: 16 },
                renderer: "cpu",
            }"#,
        )
        .unwrap();
        assert_eq!(config.font.family.as_deref(), Some("Hack"));
        assert_eq!(config.font.size, 16.0);
        assert_eq!(config.renderer, RendererChoice::Cpu);
        assert_eq!(config.window.width, 1000);
    }

    #[test]
    fn rejects_non_finite_font_metrics() {
        let mut config = Config::default();
        config.font.size = f32::NAN;
        config.font.line_height = f32::INFINITY;

        let config = config.sanitized();
        assert_eq!(config.font.size, FontSettings::default().size);
        assert_eq!(config.font.line_height, FontSettings::default().line_height);
    }

    #[test]
    fn sanitizes_out_of_range_values() {
        let mut config = Config::default();
        config.font.size = 100.0;
        config.font.line_height = 0.1;
        config.window.width = 10;
        config.window.height = 100_000;
        config.window.padding = 500;
        config.scrollback = 10_000_000;
        config.colors.palette.truncate(2);

        let config = config.sanitized();
        assert_eq!(config.font.size, 72.0);
        assert_eq!(config.font.line_height, 0.8);
        assert_eq!(config.window.width, 200);
        assert_eq!(config.window.height, 16_384);
        assert_eq!(config.window.padding, 64);
        assert_eq!(config.scrollback, 1_000_000);
        assert_eq!(config.colors.palette.len(), 16);
    }

    #[test]
    fn serializes_the_renderer_choice() {
        let text = serde_json::to_string(&Config::default()).unwrap();
        assert!(text.contains(r#""renderer":"auto""#));
        assert_eq!(RendererChoice::parse("Vulkan"), Some(RendererChoice::Gpu));
        assert_eq!(RendererChoice::parse("software"), Some(RendererChoice::Cpu));
        assert_eq!(RendererChoice::parse("nope"), None);
    }

    #[test]
    fn builds_a_palette_from_config_colors() {
        let mut config = Config::default();
        config.colors.foreground = "#010203".to_string();
        config.colors.background = "rgb:04/05/06".to_string();
        config.colors.cursor = "#abcdef".to_string();
        config.colors.selection = "#102030".to_string();
        config.colors.palette[3] = "#ff0000".to_string();

        let palette = config.palette();
        assert_eq!(palette.foreground, [1, 2, 3]);
        assert_eq!(palette.background, [4, 5, 6]);
        assert_eq!(palette.cursor, [0xab, 0xcd, 0xef]);
        assert_eq!(palette.selection, [0x10, 0x20, 0x30]);
        assert_eq!(palette.ansi[3], [255, 0, 0]);
    }

    #[test]
    fn try_load_errors_on_invalid_jsonc_and_defaults_when_missing() {
        let dir = std::env::temp_dir().join(format!("witty-config-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.jsonc");

        // Missing file yields defaults.
        let missing = Config::try_load(&path).unwrap();
        assert_eq!(missing, Config::default());

        // Atomic save + reload round-trip.
        let mut saved = Config::default();
        saved.font.size = 18.0;
        saved.save(&path).unwrap();
        assert_eq!(Config::try_load(&path).unwrap().font.size, 18.0);

        // Broken syntax returns Err so hot-reload keeps the previous config.
        std::fs::write(&path, "{ font: { size: ").unwrap();
        assert!(Config::try_load(&path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
