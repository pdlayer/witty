//! The cursor leaves a fading trail behind a long jump.

use std::time::Instant;

use witty_core::term::Terminal;
use witty_font::{FontConfig, FontSet};
use witty_render::{CursorTrail, Frame, FrameBuilder, FrameOptions, TRAIL_DURATION};

fn build(
    fonts: &mut FontSet,
    term: &Terminal,
    builder: &mut FrameBuilder,
    cursor_trail: &[CursorTrail],
) -> Frame {
    let opts = FrameOptions {
        cursor_trail,
        ..Default::default()
    };
    builder.build(fonts, term.state(), 200, 100, &opts)
}

#[test]
fn a_cursor_jump_leaves_a_fading_trail() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let term = Terminal::new(10, 3, 100);
    let mut builder = FrameBuilder::new();

    let plain = build(&mut fonts, &term, &mut builder, &[]);
    assert_eq!(plain.quads.len(), 1, "only the block cursor is drawn");

    let trail = [CursorTrail {
        row: 0,
        col: 5,
        start: Instant::now(),
    }];
    let fresh = build(&mut fonts, &term, &mut builder, &trail);
    assert_eq!(fresh.quads.len(), plain.quads.len() + 1);
    let quad = *fresh.quads.last().unwrap();
    assert!(quad.x > plain.quads[0].x);
    assert!(quad.color[3] > 0.3 && quad.color[3] < 0.6);

    let half = [CursorTrail {
        start: Instant::now() - TRAIL_DURATION / 2,
        ..trail[0]
    }];
    let faded = build(&mut fonts, &term, &mut builder, &half);
    let faded_quad = *faded.quads.last().unwrap();
    assert!(faded_quad.color[3] < quad.color[3]);
}

#[test]
fn an_expired_trail_is_not_drawn() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let term = Terminal::new(10, 3, 100);
    let mut builder = FrameBuilder::new();

    let plain = build(&mut fonts, &term, &mut builder, &[]);
    let trail = [CursorTrail {
        row: 0,
        col: 5,
        start: Instant::now() - TRAIL_DURATION,
    }];
    let expired = build(&mut fonts, &term, &mut builder, &trail);
    assert_eq!(expired.quads.len(), plain.quads.len());
}
