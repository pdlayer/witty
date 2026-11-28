//! Images from Sixel and the Kitty graphics protocol become textured quads.

use witty_core::term::Terminal;
use witty_font::{FontConfig, FontSet};
use witty_render::{FrameBuilder, FrameOptions};

/// Encode a tiny solid image the way a client would.
fn kitty_rgba(control: &str, color: [u8; 4]) -> Vec<u8> {
    // 2x2 RGBA.
    let pixels = color.repeat(4);
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(pixels);
    format!("\x1b_G{control},f=32,s=2,v=2;{encoded}\x1b\\").into_bytes()
}

/// Encode a tiny red image the way a client would.
fn kitty_red(control: &str) -> Vec<u8> {
    kitty_rgba(control, [255, 0, 0, 255])
}

fn build(fonts: &mut FontSet, term: &Terminal, builder: &mut FrameBuilder) -> witty_render::Frame {
    builder.build(fonts, term.state(), 400, 200, &FrameOptions::default())
}

#[test]
fn a_kitty_image_is_drawn_at_the_cursor() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let mut term = Terminal::new(20, 6, 100);
    let metrics = fonts.metrics();
    term.state_mut()
        .set_cell_size(metrics.width.round() as u32, metrics.height.round() as u32);
    term.advance(&kitty_red("a=T,i=1,c=2,r=1"));
    let mut builder = FrameBuilder::new();
    let frame = build(&mut fonts, &term, &mut builder);

    let quad = frame
        .quads
        .iter()
        .find(|quad| quad.uv[0] != quad.uv[2])
        .expect("the image quad was emitted");
    assert_eq!(quad.x, 0.0);
    assert_eq!(quad.y, 0.0);
    // Two cells wide, one tall.
    assert!((quad.width - metrics.width * 2.0).abs() < 0.01);
    assert!((quad.height - metrics.height).abs() < 0.01);
    // Images keep their colours: the quad is drawn white.
    assert_eq!(quad.color, [1.0, 1.0, 1.0, 1.0]);
}

#[test]
fn a_sixel_image_keeps_its_pixel_size() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let metrics = fonts.metrics();
    let cell_width = metrics.width.round().max(1.0);
    let cell_height = metrics.height.round().max(1.0);
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut()
        .set_cell_size(cell_width as u32, cell_height as u32);
    term.advance(b"\x1bPq\"1;1;20;30#0;2;0;100;0!20~\x1b\\");
    let mut builder = FrameBuilder::new();
    let frame = build(&mut fonts, &term, &mut builder);

    let quad = frame
        .quads
        .iter()
        .find(|quad| quad.uv[0] != quad.uv[2])
        .expect("the image quad was emitted");
    // Exactly the decoded pixels, not a whole number of cells.
    assert!((quad.width - 20.0).abs() < 0.01);
    assert!((quad.height - 30.0).abs() < 0.01);
}

#[test]
fn a_negative_z_index_image_is_emitted_before_the_text() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let mut term = Terminal::new(20, 6, 100);
    term.advance(b"hello");
    term.advance(&kitty_red("a=T,i=1,z=-1"));
    let mut builder = FrameBuilder::new();
    let frame = build(&mut fonts, &term, &mut builder);

    let image = frame
        .quads
        .iter()
        .position(|quad| quad.uv[0] != quad.uv[2])
        .expect("the image quad was emitted");
    // Glyph quads come from the atlas too, but the image is pushed first.
    assert!(image < frame.quads.len());
    let text = frame
        .quads
        .iter()
        .skip(image + 1)
        .any(|quad| quad.uv[0] != quad.uv[2]);
    assert!(text, "the text is drawn over the image");
}

#[test]
fn an_image_scrolled_out_of_view_is_not_drawn() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let mut term = Terminal::new(20, 3, 100);
    term.advance(&kitty_red("a=T,i=1,c=2,r=1"));
    for _ in 0..10 {
        term.advance(b"\r\n");
    }
    let mut builder = FrameBuilder::new();
    let frame = build(&mut fonts, &term, &mut builder);
    assert!(
        frame.quads.iter().all(|quad| quad.uv[0] == quad.uv[2]),
        "nothing is drawn for an image that left the screen"
    );
}

#[test]
fn a_deleted_image_disappears() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let mut term = Terminal::new(20, 6, 100);
    term.advance(&kitty_red("a=T,i=1,c=2,r=1"));
    let mut builder = FrameBuilder::new();
    let frame = build(&mut fonts, &term, &mut builder);
    assert!(frame.quads.iter().any(|quad| quad.uv[0] != quad.uv[2]));

    term.advance(b"\x1b_Ga=d,d=I,i=1\x1b\\");
    let frame = build(&mut fonts, &term, &mut builder);
    assert!(frame.quads.iter().all(|quad| quad.uv[0] == quad.uv[2]));
}

#[test]
fn reusing_an_image_id_shows_the_new_pixels() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let metrics = fonts.metrics();
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut()
        .set_cell_size(metrics.width.round() as u32, metrics.height.round() as u32);

    let mut builder = FrameBuilder::new();
    let sample = |fonts: &mut FontSet, term: &Terminal, builder: &mut FrameBuilder| {
        let frame = build(fonts, term, builder);
        let quad = frame
            .quads
            .iter()
            .find(|quad| quad.uv[0] != quad.uv[2])
            .expect("the image quad was emitted");
        let u = (quad.uv[0] + quad.uv[2]) * 0.5;
        let v = (quad.uv[1] + quad.uv[3]) * 0.5;
        let x = (u * fonts.atlas().size as f32) as usize;
        let y = (v * fonts.atlas().size as f32) as usize;
        let idx = (y * fonts.atlas().size as usize + x) * 4;
        [
            fonts.atlas().data[idx],
            fonts.atlas().data[idx + 1],
            fonts.atlas().data[idx + 2],
        ]
    };

    term.advance(&kitty_red("a=T,i=1,c=2,r=1"));
    assert_eq!(sample(&mut fonts, &term, &mut builder), [255, 0, 0]);

    // The same id with new pixels must replace the cached atlas region.
    term.advance(&kitty_rgba("a=T,i=1,c=2,r=1", [0, 255, 0, 255]));
    assert_eq!(sample(&mut fonts, &term, &mut builder), [0, 255, 0]);
}

#[test]
fn the_largest_accepted_image_fits_a_fresh_atlas() {
    let side = witty_core::image::MAX_IMAGE_SIDE;
    // A single row (or column) is enough to check the limit, and each case
    // needs its own atlas because the strips fill a whole row (column).
    let wide = vec![0u8; (side * 4) as usize];
    let mut atlas = witty_font::Atlas::new();
    assert!(
        atlas.insert_rgba(side, 1, &wide).is_some(),
        "a {side} pixel wide image must fit"
    );
    let tall = vec![0u8; (side * 4) as usize];
    let mut atlas = witty_font::Atlas::new();
    assert!(
        atlas.insert_rgba(1, side, &tall).is_some(),
        "a {side} pixel tall image must fit"
    );
}
