//! OSC 8 links underline the cells they cover while the pointer is on them.

use witty_core::term::Terminal;
use witty_font::{FontConfig, FontSet};
use witty_render::{Frame, FrameBuilder, FrameOptions};

fn build(
    fonts: &mut FontSet,
    term: &Terminal,
    builder: &mut FrameBuilder,
    hover_link: u32,
) -> Frame {
    builder.build(
        fonts,
        term.state(),
        200,
        100,
        &FrameOptions {
            hover_link,
            ..Default::default()
        },
    )
}

#[test]
fn hovering_a_link_underlines_only_its_cells() {
    let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
        return;
    };
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"\x1b]8;;https://example.com/\x1b\\ab\x1b]8;;\x1b\\ c");
    let id = term.state().active_grid().row(0)[0].link;
    assert_ne!(id, 0);

    let mut builder = FrameBuilder::new();
    let idle = build(&mut fonts, &term, &mut builder, 0);
    let hovered = build(&mut fonts, &term, &mut builder, id);
    assert_eq!(hovered.quads.len(), idle.quads.len() + 2);

    let elsewhere = build(&mut fonts, &term, &mut builder, id + 1);
    assert_eq!(elsewhere.quads.len(), idle.quads.len());
}
