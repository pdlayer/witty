//! The cursor trail is a lagging rectangle that eases into the cursor.

use witty_core::term::Terminal;
use witty_font::{FontConfig, FontSet};
use witty_render::{CursorTrail, Frame, FrameBuilder, FrameOptions};

fn build(
    fonts: &mut FontSet,
    term: &Terminal,
    builder: &mut FrameBuilder,
    cursor_trail: Option<CursorTrail>,
) -> Frame {
    let opts = FrameOptions {
        cursor_trail,
        ..Default::default()
    };
    builder.build(fonts, term.state(), 200, 100, &opts)
}

#[test]
fn a_trail_is_drawn_at_its_fractional_cell_position() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let term = Terminal::new(10, 3, 100);
    let mut builder = FrameBuilder::new();

    let plain = build(&mut fonts, &term, &mut builder, None);
    let trail = CursorTrail { x: 4.5, y: 1.0 };
    let frame = build(&mut fonts, &term, &mut builder, Some(trail));
    assert_eq!(frame.quads.len(), plain.quads.len() + 1);
    let quad = *frame.quads.last().unwrap();
    let metrics = fonts.metrics();
    assert!((quad.x - 4.5 * metrics.width).abs() < 0.01);
    assert!((quad.y - 1.0 * metrics.height).abs() < 0.01);
    // The trail uses the cursor color at full opacity, like kitty.
    assert_eq!(quad.color[3], 1.0);
}

#[test]
fn a_trail_outside_the_grid_is_not_drawn() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let term = Terminal::new(10, 3, 100);
    let mut builder = FrameBuilder::new();
    let plain = build(&mut fonts, &term, &mut builder, None);

    for trail in [
        CursorTrail { x: 10.0, y: 0.0 },
        CursorTrail { x: 0.0, y: 3.0 },
        CursorTrail { x: -2.0, y: 0.0 },
    ] {
        let frame = build(&mut fonts, &term, &mut builder, Some(trail));
        assert_eq!(frame.quads.len(), plain.quads.len());
    }
}
