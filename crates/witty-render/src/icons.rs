//! Window control icons decoded from bundled PNG assets using the existing `png` crate.

use std::sync::OnceLock;

const MINIMIZE_PNG: &[u8] = include_bytes!("../assets/icons/minimize.png");
const MAXIMIZE_PNG: &[u8] = include_bytes!("../assets/icons/maximize.png");
const CLOSE_PNG: &[u8] = include_bytes!("../assets/icons/close.png");

pub struct IconMask {
    pub width: u32,
    pub height: u32,
    pub alpha: Vec<u8>,
}

pub fn load_titlebar_icons() -> Option<&'static [IconMask; 3]> {
    static CACHE: OnceLock<Option<[IconMask; 3]>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            Some([
                decode_alpha(MINIMIZE_PNG)?,
                decode_alpha(MAXIMIZE_PNG)?,
                decode_alpha(CLOSE_PNG)?,
            ])
        })
        .as_ref()
}

fn decode_alpha(bytes: &[u8]) -> Option<IconMask> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    let alpha = match info.color_type {
        png::ColorType::Rgba => data.chunks_exact(4).map(|px| px[3]).collect(),
        png::ColorType::GrayscaleAlpha => data.chunks_exact(2).map(|px| px[1]).collect(),
        _ => return None,
    };
    Some(IconMask {
        width: info.width,
        height: info.height,
        alpha,
    })
}
