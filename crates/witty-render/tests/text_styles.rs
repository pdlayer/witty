//! Styled underlines and blinking text.

use witty_core::term::Terminal;
use witty_font::{FontConfig, FontSet};
use witty_render::{FrameBuilder, FrameOptions};

fn quads(sgr: &str, blink_on: bool) -> Option<usize> {
    let mut fonts = FontSet::new(&FontConfig::default()).ok()?;
    let mut term = Terminal::new(10, 2, 100);
    term.advance(format!("\x1b[{sgr}ma").as_bytes());
    let frame = FrameBuilder::new().build(
        &mut fonts,
        term.state(),
        200,
        100,
        &FrameOptions {
            blink_on,
            ..Default::default()
        },
    );
    Some(frame.quads.len())
}

#[test]
fn underline_styles_draw_more_than_a_single_line() {
    let Some(plain) = quads("", true) else {
        return;
    };
    let single = quads("4", true).unwrap();
    assert!(single > plain);
    assert!(quads("4:3", true).unwrap() > single, "curly is segmented");
    assert!(quads("4:4", true).unwrap() > single, "dots leave gaps");
    assert!(quads("4:5", true).unwrap() > single, "dashes leave gaps");
    assert_eq!(quads("4:2", true).unwrap(), plain + 2);
}

#[test]
fn blinking_text_is_hidden_in_the_off_phase() {
    let Some(visible) = quads("5", true) else {
        return;
    };
    let hidden = quads("5", false).unwrap();
    assert_eq!(hidden + 1, visible);
}
