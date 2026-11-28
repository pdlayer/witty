//! A glyph the user typed settles into its cell instead of appearing at once.

use std::time::Instant;

use witty_core::term::Terminal;
use witty_font::{FontConfig, FontSet};
use witty_render::{Frame, FrameBuilder, FrameOptions, SETTLE_DURATION, Settling};

fn build(
    fonts: &mut FontSet,
    term: &Terminal,
    builder: &mut FrameBuilder,
    settling: &[Settling],
) -> Frame {
    let opts = FrameOptions {
        cursor_visible: false,
        settling,
        ..Default::default()
    };
    builder.build(fonts, term.state(), 200, 100, &opts)
}

#[test]
fn a_typed_glyph_settles_into_its_cell() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"a");
    let mut builder = FrameBuilder::new();

    let settled = build(&mut fonts, &term, &mut builder, &[]);
    assert_eq!(settled.quads.len(), 1);
    let final_quad = settled.quads[0];

    let settling = [Settling {
        row: 0,
        col: 0,
        ch: 'a',
        start: Instant::now(),
    }];
    let starting = build(&mut fonts, &term, &mut builder, &settling);
    let quad = starting.quads[0];
    assert!(
        quad.y > final_quad.y,
        "the glyph starts below its cell: {} vs {}",
        quad.y,
        final_quad.y
    );
    assert!(
        quad.color[3] < final_quad.color[3],
        "the glyph starts faint: {} vs {}",
        quad.color[3],
        final_quad.color[3]
    );

    let done = [Settling {
        start: Instant::now() - SETTLE_DURATION,
        ..settling[0]
    }];
    let finished = build(&mut fonts, &term, &mut builder, &done);
    assert_eq!(finished.quads[0].y, final_quad.y);
    assert_eq!(finished.quads[0].color[3], final_quad.color[3]);
}

#[test]
fn output_that_is_not_the_typed_character_does_not_settle() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"a");
    let mut builder = FrameBuilder::new();

    let plain = build(&mut fonts, &term, &mut builder, &[]);
    // The cell holds `a`, so an animation for `b` must not touch it.
    let settling = [Settling {
        row: 0,
        col: 0,
        ch: 'b',
        start: Instant::now(),
    }];
    let frame = build(&mut fonts, &term, &mut builder, &settling);
    assert_eq!(frame.quads[0].y, plain.quads[0].y);
    assert_eq!(frame.quads[0].color[3], plain.quads[0].color[3]);
}
