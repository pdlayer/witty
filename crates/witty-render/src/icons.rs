//! Window control SVG icons loaded from bundled resources and rasterized via `resvg`.

use resvg::tiny_skia::Pixmap;
use resvg::usvg::{Options, Transform, Tree};

const MINIMIZE_SVG: &[u8] = include_bytes!("../assets/icons/minimize.svg");
const MAXIMIZE_SVG: &[u8] = include_bytes!("../assets/icons/maximize.svg");
const CLOSE_SVG: &[u8] = include_bytes!("../assets/icons/close.svg");

pub struct TitlebarMasks {
    pub size: u32,
    pub minimize: Vec<u8>,
    pub maximize: Vec<u8>,
    pub close: Vec<u8>,
}

pub fn rasterize_titlebar_icons(size: u32) -> TitlebarMasks {
    let size = size.max(1);
    TitlebarMasks {
        size,
        minimize: rasterize_svg_alpha(MINIMIZE_SVG, size),
        maximize: rasterize_svg_alpha(MAXIMIZE_SVG, size),
        close: rasterize_svg_alpha(CLOSE_SVG, size),
    }
}

fn rasterize_svg_alpha(svg: &[u8], size: u32) -> Vec<u8> {
    let Some(tree) = Tree::from_data(svg, &Options::default()).ok() else {
        return vec![0; (size * size) as usize];
    };
    let Some(mut pixmap) = Pixmap::new(size, size) else {
        return vec![0; (size * size) as usize];
    };
    let svg_size = tree.size();
    let scale = (size as f32 / svg_size.width().max(1.0))
        .min(size as f32 / svg_size.height().max(1.0));
    let dx = (size as f32 - svg_size.width() * scale) * 0.5;
    let dy = (size as f32 - svg_size.height() * scale) * 0.5;
    let transform = Transform::from_scale(scale, scale).post_translate(dx, dy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap.data().chunks_exact(4).map(|px| px[3]).collect()
}
