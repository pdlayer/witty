//! Color handling and the default palette.

/// A terminal color, before resolution against the palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Color {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// The 16 ANSI colors plus the default foreground/background/cursor/selection.
#[derive(Clone, Debug)]
pub struct Palette {
    pub ansi: [[u8; 3]; 16],
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
    pub selection: [u8; 3],
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            ansi: [
                [0x00, 0x00, 0x00],
                [0xcd, 0x31, 0x31],
                [0x0d, 0xbc, 0x79],
                [0xe5, 0xe5, 0x10],
                [0x24, 0x72, 0xc8],
                [0xbc, 0x3f, 0xbc],
                [0x11, 0xa8, 0xcd],
                [0xe5, 0xe5, 0xe5],
                [0x66, 0x66, 0x66],
                [0xf1, 0x4c, 0x4c],
                [0x23, 0xd1, 0x8b],
                [0xf5, 0xf5, 0x43],
                [0x3b, 0x8e, 0xea],
                [0xd6, 0x70, 0xd6],
                [0x29, 0xb8, 0xdb],
                [0xff, 0xff, 0xff],
            ],
            foreground: [0xd4, 0xd4, 0xd4],
            background: [0x1e, 0x1e, 0x1e],
            cursor: [0xae, 0xaf, 0xad],
            selection: [0x26, 0x4f, 0x78],
        }
    }
}

impl Palette {
    /// Resolve an indexed color (0-255) to RGB.
    pub fn indexed(&self, index: u8) -> [u8; 3] {
        match index {
            0..=15 => self.ansi[index as usize],
            16..=231 => {
                let i = index - 16;
                let r = i / 36;
                let g = (i % 36) / 6;
                let b = i % 6;
                [cube(r), cube(g), cube(b)]
            }
            232..=255 => {
                let v = 8 + (index - 232) * 10;
                [v, v, v]
            }
        }
    }

    pub fn resolve_fg(&self, color: Color) -> [u8; 3] {
        match color {
            Color::Default => self.foreground,
            Color::Indexed(i) => self.indexed(i),
            Color::Rgb(r, g, b) => [r, g, b],
        }
    }

    pub fn resolve_bg(&self, color: Color) -> [u8; 3] {
        match color {
            Color::Default => self.background,
            Color::Indexed(i) => self.indexed(i),
            Color::Rgb(r, g, b) => [r, g, b],
        }
    }
}

fn cube(component: u8) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    LEVELS[component as usize]
}

/// Parse an X11-style color spec: `#rrggbb`, `#rgb`, `rgb:rr/gg/bb`, or `rgb:r/g/b`.
pub fn parse_color(spec: &[u8]) -> Option<[u8; 3]> {
    let text = std::str::from_utf8(spec).ok()?.trim();
    // Component slicing below uses byte offsets; reject multibyte input so a
    // malformed OSC color can never panic on a non-char boundary.
    if !text.is_ascii() {
        return None;
    }
    if let Some(hex) = text.strip_prefix('#') {
        let digits = hex.len();
        if digits == 0 || digits % 3 != 0 || digits > 12 {
            return None;
        }
        let width = digits / 3;
        let parts = [
            &hex[0..width],
            &hex[width..width * 2],
            &hex[width * 2..digits],
        ];
        return parse_hex_components(&parts);
    }
    if let Some(rest) = text.strip_prefix("rgb:") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 3 {
            return None;
        }
        return parse_hex_components(&parts);
    }
    None
}

fn parse_hex_components(parts: &[&str]) -> Option<[u8; 3]> {
    if parts.len() != 3 {
        return None;
    }
    let mut out = [0u8; 3];
    for (i, part) in parts.iter().enumerate() {
        let value = u32::from_str_radix(part, 16).ok()?;
        let digits = part.len() as u32;
        if digits == 0 || digits > 4 {
            return None;
        }
        let max = (1u32 << (4 * digits)) - 1;
        out[i] = ((value * 255 + max / 2) / max) as u8;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_supported_forms() {
        assert_eq!(parse_color(b"#abc"), Some([0xaa, 0xbb, 0xcc]));
        assert_eq!(parse_color(b"#aabbcc"), Some([0xaa, 0xbb, 0xcc]));
        assert_eq!(parse_color(b"rgb:ff/80/00"), Some([0xff, 0x80, 0x00]));
        assert_eq!(parse_color(b"#\xe2\x82\xac\xe2\x82\xac"), None);
        assert_eq!(parse_color(b"rgb:\xe2\x82\xac/00/00"), None);
        assert_eq!(parse_color(b"#12345"), None);
    }
}
