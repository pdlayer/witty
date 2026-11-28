//! The cursor trail is a quad drawn over the cells in the cursor color.

use witty_core::term::Terminal;
use witty_font::{FontConfig, FontSet};
use witty_render::frame::rgba;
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
fn a_trail_keeps_its_quad_shape_in_pixels() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let term = Terminal::new(10, 3, 100);
    let mut builder = FrameBuilder::new();
    // A diagonal jump: the quad must stay a quad, not become its bounding box.
    let corners = [[6.0, 1.0], [7.0, 2.0], [4.0, 2.0], [3.0, 1.0]];
    let frame = build(
        &mut fonts,
        &term,
        &mut builder,
        Some(CursorTrail { corners }),
    );
    let trail = frame.trail.expect("the trail was built");
    let metrics = fonts.metrics();
    let expected = corners.map(|[x, y]| [x * metrics.width, y * metrics.height]);
    assert_eq!(trail.corners, expected);
    // It is painted in the cursor color, opaque, like kitty.
    assert_eq!(trail.color, rgba(term.state().palette.cursor));
    assert_eq!(trail.color[3], 1.0);
}

#[test]
fn no_trail_leaves_nothing_to_draw() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let term = Terminal::new(10, 3, 100);
    let mut builder = FrameBuilder::new();
    let frame = build(&mut fonts, &term, &mut builder, None);
    assert!(frame.trail.is_none());
}

#[test]
fn a_trail_is_offset_by_the_window_padding() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let term = Terminal::new(10, 3, 100);
    let mut builder = FrameBuilder::new();
    let corners = [[1.0, 0.0], [2.0, 1.0], [1.0, 1.0], [0.0, 0.0]];
    let opts = FrameOptions {
        padding: [4.0, 6.0],
        cursor_trail: Some(CursorTrail { corners }),
        ..Default::default()
    };
    let frame = builder.build(&mut fonts, term.state(), 200, 100, &opts);
    let trail = frame.trail.expect("the trail was built");
    let metrics = fonts.metrics();
    assert_eq!(
        trail.corners[1],
        [4.0 + 2.0 * metrics.width, 6.0 + metrics.height]
    );
}
