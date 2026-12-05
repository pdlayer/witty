use witty_core::color::{Color, Palette, parse_color};
use witty_core::grid::{RowRef, UnderlineStyle};
use witty_core::term::{MouseEncoding, MouseMode, Terminal};

fn text(term: &Terminal, y: usize) -> String {
    term.state()
        .active_grid()
        .row(y)
        .iter()
        .filter(|cell| !cell.continuation)
        .map(|cell| cell.ch)
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[test]
fn prints_text_and_advances_cursor() {
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"hello");

    assert_eq!(text(&term, 0), "hello");
    let cursor = term.state().active_grid().cursor;
    assert_eq!((cursor.x, cursor.y), (5, 0));
}

#[test]
fn handles_carriage_return_and_linefeed() {
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"one\r\ntwo");

    assert_eq!(text(&term, 0), "one");
    assert_eq!(text(&term, 1), "two");
    assert_eq!(term.state().active_grid().cursor.y, 1);
}

#[test]
fn only_explicit_placements_count_as_positioning() {
    let mut term = Terminal::new(20, 5, 100);
    // Printing and newlines move the cursor on their own.
    term.advance(b"hello\r\nworld");
    assert_eq!(term.state().cursor_positioned, 0);
    // CUP and VPA are the client placing it.
    term.advance(b"\x1b[3;4H");
    assert_eq!(term.state().cursor_positioned, 1);
    term.advance(b"\x1b[2d");
    assert_eq!(term.state().cursor_positioned, 2);
}

#[test]
fn a_kitty_keyboard_query_does_not_restore_the_cursor() {
    let mut term = Terminal::new(40, 10, 100);
    term.advance(b"echo one\r\necho two\r\n");
    assert_eq!(term.state().cursor_position(), Some((0, 2)));

    // opencode asks for the kitty keyboard flags before it takes the screen.
    // `CSI ? u` is a query, not ANSI.SYS restore, so it must not move the
    // cursor to (0, 0) and leave the shell prompt at the top afterwards.
    term.advance(b"\x1b[?u");
    assert_eq!(term.state().cursor_position(), Some((0, 2)));

    term.advance(b"\x1b[?1049h\x1b[2J\x1b[?1049l");
    assert_eq!(term.state().cursor_position(), Some((0, 2)));
}

#[test]
fn plain_save_and_restore_still_move_the_cursor() {
    let mut term = Terminal::new(20, 5, 100);
    term.advance(b"\x1b[s\x1b[3;4H\x1b[u");
    assert_eq!(term.state().cursor_position(), Some((0, 0)));
    term.advance(b"\x1b[2;2H\x1b[s\x1b[5;5H\x1b[u");
    assert_eq!(term.state().cursor_position(), Some((1, 1)));
}

#[test]
fn answers_decrqm_mode_queries() {
    let mut term = Terminal::new(20, 5, 100);
    term.advance(b"\x1b[?2026$p");
    assert_eq!(term.take_responses(), vec![b"\x1b[?2026;2$y".to_vec()]);

    term.advance(b"\x1b[?2026h\x1b[?1007l\x1b[?2026$p\x1b[?1007$p");
    assert_eq!(
        term.take_responses(),
        vec![b"\x1b[?2026;1$y".to_vec(), b"\x1b[?1007;2$y".to_vec()]
    );

    term.advance(b"\x1b[?1049h\x1b[?1049$p\x1b[?1049l\x1b[?1049$p");
    assert_eq!(
        term.take_responses(),
        vec![b"\x1b[?1049;1$y".to_vec(), b"\x1b[?1049;2$y".to_vec()]
    );

    // Modes witty does not implement are reported as unknown, not left
    // unanswered, so a program can stop waiting.
    term.advance(b"\x1b[?9999$p\x1b[?2027$p");
    assert_eq!(
        term.take_responses(),
        vec![b"\x1b[?9999;0$y".to_vec(), b"\x1b[?2027;0$y".to_vec()]
    );

    term.advance(b"\x1b[4h\x1b[4$p");
    assert_eq!(term.take_responses(), vec![b"\x1b[4;1$y".to_vec()]);
}

#[test]
fn tracks_sync_output_and_alternate_scroll_modes() {
    let mut term = Terminal::new(20, 5, 100);
    // Alternate scrolling is on by default, as in foot and xterm.
    assert!(term.state().modes.alternate_scroll);
    assert!(!term.state().modes.sync_output);

    term.advance(b"\x1b[?1007l\x1b[?2026h");
    assert!(!term.state().modes.alternate_scroll);
    assert!(term.state().modes.sync_output);

    term.advance(b"\x1b[?1007h\x1b[?2026l");
    assert!(term.state().modes.alternate_scroll);
    assert!(!term.state().modes.sync_output);
}

#[test]
fn applies_sgr_attributes_and_colors() {
    let mut term = Terminal::new(20, 2, 100);
    term.advance(b"\x1b[1;31mred\x1b[0m plain");

    let grid = term.state().active_grid();
    assert_eq!(grid.cell(0, 0).ch, 'r');
    assert_eq!(grid.cell(0, 0).fg, Color::Indexed(1));
    assert!(grid.cell(0, 0).attrs.bold);
    assert_eq!(grid.cell(4, 0).ch, 'p');
    assert_eq!(grid.cell(4, 0).fg, Color::Default);
    assert!(!grid.cell(4, 0).attrs.bold);
}

#[test]
fn applies_extended_colors() {
    let mut term = Terminal::new(20, 2, 100);
    term.advance(b"\x1b[38;2;10;20;30mT\x1b[38;5;196mI\x1b[48;2;1;2;3mB");

    let grid = term.state().active_grid();
    assert_eq!(grid.cell(0, 0).fg, Color::Rgb(10, 20, 30));
    assert_eq!(grid.cell(1, 0).fg, Color::Indexed(196));
    assert_eq!(grid.cell(2, 0).bg, Color::Rgb(1, 2, 3));
}

#[test]
fn handles_wide_characters() {
    let mut term = Terminal::new(5, 2, 100);
    term.advance("a你b".as_bytes());

    let grid = term.state().active_grid();
    assert_eq!(grid.cell(0, 0).ch, 'a');
    assert_eq!(grid.cell(1, 0).ch, '你');
    assert!(grid.cell(1, 0).wide);
    assert!(grid.cell(2, 0).continuation);
    assert_eq!(grid.cell(3, 0).ch, 'b');
    assert_eq!(grid.cursor.x, 4);
}

#[test]
fn overwriting_half_of_a_wide_char_clears_the_pair() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance("你a".as_bytes());
    term.advance(b"\r");
    term.advance(b"x");

    let grid = term.state().active_grid();
    assert_eq!(grid.cell(0, 0).ch, 'x');
    assert!(!grid.cell(0, 0).wide);
    assert!(!grid.cell(1, 0).continuation);
    assert_eq!(grid.cell(2, 0).ch, 'a');
}

#[test]
fn overwriting_the_continuation_clears_the_lead() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance("你a".as_bytes());
    term.advance(b"\x1b[1;2H");
    term.advance(b"x");

    let grid = term.state().active_grid();
    assert!(!grid.cell(0, 0).wide);
    assert_eq!(grid.cell(1, 0).ch, 'x');
    assert_eq!(grid.cell(2, 0).ch, 'a');
}

#[test]
fn erasing_from_a_continuation_clears_the_lead() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance("a你b".as_bytes());
    term.advance(b"\x1b[1;3H");
    term.advance(b"\x1b[K");

    let grid = term.state().active_grid();
    assert!(!grid.cell(1, 0).wide);
    assert!(!grid.cell(2, 0).continuation);
    assert_eq!(text(&term, 0), "a");
}

#[test]
fn inserting_at_a_continuation_removes_the_orphan() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance("a你b".as_bytes());
    term.advance(b"\x1b[1;3H");
    term.advance(b"\x1b[1@");

    let grid = term.state().active_grid();
    assert!(!grid.cell(1, 0).wide);
    assert!(!grid.cell(3, 0).continuation);
    assert_eq!(grid.cell(4, 0).ch, 'b');
}

#[test]
fn deleting_a_wide_lead_removes_the_orphan_continuation() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance("a你b".as_bytes());
    term.advance(b"\x1b[1;2H");
    term.advance(b"\x1b[1P");

    let grid = term.state().active_grid();
    assert!(!grid.cell(1, 0).continuation);
    assert_eq!(grid.cell(2, 0).ch, 'b');
}

#[test]
fn clips_a_wide_char_at_the_right_margin_without_autowrap() {
    let mut term = Terminal::new(3, 2, 100);
    term.advance(b"\x1b[?7l");
    term.advance("ab你".as_bytes());

    let grid = term.state().active_grid();
    assert_eq!(grid.cell(2, 0).ch, '你');
    assert!(!grid.cell(2, 0).wide);
    assert_eq!(grid.cursor.x, 2);
}

#[test]
fn wraps_at_the_right_margin() {
    let mut term = Terminal::new(3, 2, 100);
    term.advance(b"abcd");

    assert_eq!(text(&term, 0), "abc");
    assert_eq!(text(&term, 1), "d");
    assert_eq!(term.state().active_grid().cursor.y, 1);
}

#[test]
fn scrolls_and_preserves_history() {
    let mut term = Terminal::new(5, 2, 100);
    term.advance(b"a\r\nb\r\nc");

    assert_eq!(text(&term, 0), "b");
    assert_eq!(text(&term, 1), "c");
    assert_eq!(term.state().history_len(), 1);
    assert_eq!(term.state().history_row(0).unwrap().get(0).ch, 'a');
}

#[test]
fn enforces_the_scrollback_limit() {
    let mut term = Terminal::new(8, 2, 2);
    term.advance(b"1\r\n2\r\n3\r\n4\r\n5");

    assert_eq!(term.state().history_len(), 2);
}

#[test]
fn switches_to_the_alternate_screen() {
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"main");
    term.advance(b"\x1b[?1049h");
    assert!(term.state().alt_active);
    term.advance(b"alt");
    assert_eq!(text(&term, 0), "alt");

    term.advance(b"\x1b[?1049l");
    assert!(!term.state().alt_active);
    assert_eq!(text(&term, 0), "main");
    assert_eq!(term.state().active_grid().cursor.x, 4);
}

#[test]
fn moves_the_cursor_with_csi() {
    let mut term = Terminal::new(10, 5, 100);
    term.advance(b"\x1b[2;3H");
    assert_eq!(
        (
            term.state().active_grid().cursor.x,
            term.state().active_grid().cursor.y
        ),
        (2, 1)
    );

    term.advance(b"\x1b[4A");
    assert_eq!(term.state().active_grid().cursor.y, 0);
}

#[test]
fn erases_within_the_line_and_display() {
    let mut term = Terminal::new(8, 3, 100);
    term.advance(b"abcdef\x1b[3D\x1b[K");
    assert_eq!(text(&term, 0), "abc");
    assert_eq!(term.state().active_grid().cell(3, 0).ch, ' ');

    term.advance(b"\x1b[2J");
    assert_eq!(text(&term, 0), "");
    assert_eq!(text(&term, 1), "");
}

#[test]
fn respects_a_scroll_region() {
    let mut term = Terminal::new(5, 4, 100);
    term.advance(b"header");
    term.advance(b"\x1b[2;3r");
    term.advance(b"\x1b[2;1H");
    term.advance(b"a\r\nb\r\nc");

    assert_eq!(text(&term, 0), "heade");
    assert_eq!(text(&term, 1), "b");
    assert_eq!(text(&term, 2), "c");
}

#[test]
fn resizes_and_keeps_the_visible_cells() {
    let mut term = Terminal::new(6, 3, 100);
    term.advance(b"abc\r\ndef");
    term.resize(10, 4);

    assert_eq!(text(&term, 0), "abc");
    assert_eq!(text(&term, 1), "def");
    assert_eq!(term.state().active_grid().cols, 10);
    assert_eq!(term.state().active_grid().rows, 4);
}

#[test]
fn updates_the_title_from_osc() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b]0;witty demo\x07");
    assert_eq!(term.state().title, "witty demo");

    term.advance(b"\x1b]2;another\x07");
    assert_eq!(term.state().title, "another");
}

#[test]
fn reads_the_clipboard_from_osc_52() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b]52;c;aGVsbG8=\x07");
    assert_eq!(term.state_mut().take_clipboard().as_deref(), Some("hello"));
    assert!(term.state_mut().take_clipboard().is_none());
}

#[test]
fn tracks_mouse_and_paste_modes() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b[?1000h");
    assert_eq!(term.state().modes.mouse_mode, MouseMode::Click);
    term.advance(b"\x1b[?1002h");
    assert_eq!(term.state().modes.mouse_mode, MouseMode::Drag);
    term.advance(b"\x1b[?1003h");
    assert_eq!(term.state().modes.mouse_mode, MouseMode::Motion);
    term.advance(b"\x1b[?1006h");
    assert_eq!(term.state().modes.mouse_encoding, MouseEncoding::Sgr);
    term.advance(b"\x1b[?2004h");
    assert!(term.state().modes.bracketed_paste);

    term.advance(b"\x1b[?1003l\x1b[?2004l");
    assert_eq!(term.state().modes.mouse_mode, MouseMode::Off);
    assert!(!term.state().modes.bracketed_paste);
}

#[test]
fn reports_the_cursor_position() {
    let mut term = Terminal::new(10, 5, 100);
    term.advance(b"\x1b[2;3H\x1b[6n");
    let responses = term.take_responses();
    assert_eq!(responses, vec![b"\x1b[2;3R".to_vec()]);
}

#[test]
fn plain_text_never_yields_control_codes() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"plain text");
    assert_eq!(text(&term, 0), "plain text");
}

#[test]
fn parses_x11_colors() {
    assert_eq!(parse_color(b"#fff"), Some([255, 255, 255]));
    assert_eq!(parse_color(b"#102030"), Some([16, 32, 48]));
    assert_eq!(parse_color(b"rgb:ff/00/80"), Some([255, 0, 128]));
    assert_eq!(parse_color(b"rgb:f/0/8"), Some([255, 0, 136]));
    assert_eq!(parse_color(b"not-a-color"), None);
    assert_eq!(parse_color(b"#12345"), None);
}

#[test]
fn resolves_the_indexed_palette() {
    let palette = Palette::default();
    assert_eq!(palette.indexed(1), [0xcd, 0x31, 0x31]);
    assert_eq!(palette.indexed(16), [0, 0, 0]);
    assert_eq!(palette.indexed(196), [255, 0, 0]);
    assert_eq!(palette.indexed(232), [8, 8, 8]);
    assert_eq!(palette.indexed(244), [128, 128, 128]);
    assert_eq!(palette.indexed(255), [238, 238, 238]);
}

#[test]
fn sgr_21_is_double_underline_not_bold_reset() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b[1;21mX");
    let cell = *term.state().active_grid().cell(0, 0);
    assert!(cell.attrs.bold);
    assert_eq!(cell.attrs.underline, UnderlineStyle::Double);
    assert!(!cell.attrs.italic);
}

#[test]
fn xterm_private_sequences_are_not_sgr() {
    // xterm's modifyOtherKeys (`CSI > 4 ; 1 m`) and similar private sequences
    // start with `>`; they must not turn on underline and bold.
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b[>4;1mX");
    let cell = *term.state().active_grid().cell(0, 0);
    assert_eq!(cell.attrs.underline, UnderlineStyle::None);
    assert!(!cell.attrs.bold);

    term.advance(b"\x1b[0m\x1b[4mY");
    let cell = *term.state().active_grid().cell(1, 0);
    assert_eq!(cell.attrs.underline, UnderlineStyle::Single);
}

#[test]
fn sgr_colon_subparameters_do_not_leak_into_other_attributes() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b[4:3mX");
    let cell = *term.state().active_grid().cell(0, 0);
    assert_eq!(cell.attrs.underline, UnderlineStyle::Curly);
    assert!(!cell.attrs.italic);

    term.advance(b"\x1b[0m\x1b[38:2::1:2:3mY");
    let cell = *term.state().active_grid().cell(1, 0);
    assert_eq!(cell.fg, Color::Rgb(1, 2, 3));

    term.advance(b"\x1b[0m\x1b[38;5;9mZ");
    let cell = *term.state().active_grid().cell(2, 0);
    assert_eq!(cell.fg, Color::Indexed(9));
}

#[test]
fn osc_colour_queries_are_answered() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b]10;?\x07");
    let responses = term.take_responses();
    assert_eq!(responses.len(), 1);
    assert!(responses[0].starts_with(b"\x1b]10;rgb:"));

    term.advance(b"\x1b]4;1;?\x07");
    let responses = term.take_responses();
    assert_eq!(responses.len(), 1);
    assert!(responses[0].starts_with(b"\x1b]4;1;rgb:"));
}

#[test]
fn osc_clipboard_queries_round_trip() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b]52;c;aGk=\x07");
    assert_eq!(term.state().clipboard.as_deref(), Some("hi"));

    term.advance(b"\x1b]52;c;?\x07");
    let responses = term.take_responses();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0], b"\x1b]52;c;aGk=\x1b\\");
}

#[test]
fn full_reset_restores_the_default_palette_and_clipboard() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b]4;1;rgb:ff/00/00\x07");
    term.advance(b"\x1b]52;c;aGk=\x07");
    term.advance(b"\x1bc");

    let state = term.state();
    assert_eq!(state.palette.ansi[1], Palette::default().ansi[1]);
    assert!(state.clipboard.is_none());
}

#[test]
fn decstr_keeps_the_alternate_screen_active() {
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"\x1b[?1049h");
    assert!(term.state().alt_active);
    term.advance(b"\x1b[!p");
    assert!(term.state().alt_active);
    term.advance(b"\x1b[?1049l");
    assert!(!term.state().alt_active);
}

#[test]
fn only_1049_restores_the_main_cursor() {
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"abc");
    let saved = term.state().active_grid().cursor;

    term.advance(b"\x1b[?47h");
    term.advance(b"\x1b[2;1H");
    term.advance(b"\x1b[?47l");
    assert_eq!(term.state().active_grid().cursor, saved);
}

#[test]
fn combining_marks_attach_to_the_previous_cell() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance("e\u{0301}x".as_bytes());
    let grid = term.state().active_grid();
    assert_eq!(grid.cell(0, 0).ch, 'é');
    assert_eq!(grid.cell(1, 0).ch, 'x');
    assert_eq!(grid.cursor.x, 2);
}

#[test]
fn writes_past_the_materialized_prefix() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"ab");
    term.advance(b"\x1b[1;6H");
    term.advance(b"c");

    assert_eq!(text(&term, 0), "ab   c");
    let grid = term.state().active_grid();
    assert_eq!(grid.cell(2, 0).ch, ' ');
    assert_eq!(grid.cell(5, 0).ch, 'c');
}

#[test]
fn default_pen_erase_truncates_the_row() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"abcdef");
    term.advance(b"\x1b[1;4H\x1b[K");

    let grid = term.state().active_grid();
    assert_eq!(grid.row(0).len(), 3);
    assert_eq!(text(&term, 0), "abc");

    term.advance(b"\x1b[1;1Hxy");
    assert_eq!(text(&term, 0), "xyc");
}

#[test]
fn colored_erase_materializes_the_tail() {
    let mut term = Terminal::new(6, 2, 100);
    term.advance(b"\x1b[41m\x1b[K");

    let grid = term.state().active_grid();
    assert_eq!(grid.row(0).len(), 6);
    for x in 0..6 {
        assert_eq!(grid.cell(x, 0).bg, Color::Indexed(1));
    }
}

#[test]
fn colored_blank_rows_keep_their_background_in_history() {
    let mut term = Terminal::new(5, 2, 10);
    term.advance(b"\x1b[41m\x1b[2J\x1b[H\r\n\r\n");

    let state = term.state();
    assert_eq!(state.history_len(), 1);
    let row = state.history_row(0).unwrap();
    assert_eq!(row.get(0).bg, Color::Indexed(1));
    assert_eq!(row.get(4).bg, Color::Indexed(1));
}

#[test]
fn wide_characters_survive_the_scrollback_boundary() {
    let mut term = Terminal::new(4, 2, 10);
    term.advance("ab你\r\n\r\nx".as_bytes());

    let row = term.state().history_row(0).unwrap();
    assert_eq!(row.get(2).ch, '你');
    assert!(row.get(2).wide);
    assert!(row.get(3).continuation);
}

#[test]
fn plain_rows_are_compacted_in_history() {
    let mut term = Terminal::new(20, 2, 10);
    term.advance(b"hello\r\nworld\r\n");

    let row = term.state().history_row(0).unwrap();
    assert!(matches!(row, RowRef::Plain(_)));
    assert_eq!(row.len(), 5);
    assert_eq!(row.get(0).ch, 'h');
    assert_eq!(row.get(10).ch, ' ');
}

#[test]
fn plain_history_survives_resize() {
    let mut term = Terminal::new(10, 2, 10);
    term.advance(b"abc\r\ndef\r\n");
    term.resize(20, 3);

    let row = term.state().history_row(0).unwrap();
    assert_eq!(row.len(), 3);
    assert_eq!(row.get(15).ch, ' ');
}

#[test]
fn colored_insert_on_an_empty_row_paints_only_the_inserted_cells() {
    let mut term = Terminal::new(6, 2, 10);
    term.advance(b"\x1b[41m\x1b[1;3H\x1b[2@");

    let grid = term.state().active_grid();
    assert_eq!(grid.cell(2, 0).bg, Color::Indexed(1));
    assert_eq!(grid.cell(3, 0).bg, Color::Indexed(1));
    assert_eq!(grid.cell(0, 0).bg, Color::Default);
    assert_eq!(grid.cell(4, 0).bg, Color::Default);
}

#[test]
fn colored_delete_on_an_empty_row_paints_the_vacated_tail() {
    let mut term = Terminal::new(6, 2, 10);
    term.advance(b"\x1b[41m\x1b[1P");

    let grid = term.state().active_grid();
    assert_eq!(grid.cell(5, 0).bg, Color::Indexed(1));
    for x in 0..5 {
        assert_eq!(grid.cell(x, 0).bg, Color::Default);
    }
}

#[test]
fn default_insert_on_an_empty_row_keeps_it_lazy() {
    let mut term = Terminal::new(6, 2, 10);
    term.advance(b"\x1b[1;3H\x1b[2@");

    assert_eq!(term.state().active_grid().row(0).len(), 0);
}

#[test]
fn decodes_a_sixel_image_at_the_cursor() {
    let mut term = Terminal::new(20, 10, 100);
    term.state_mut().set_cell_size(10, 20);
    // Red 30x40 image, two lines below the prompt.
    term.advance(b"hi\r\n\x1bPq\"1;1;30;40#0;2;100;0;0!30~\x1b\\");

    let graphics = &term.state().graphics;
    assert_eq!(graphics.image_count(), 1);
    assert_eq!(graphics.placement_count(), 1);
    let placement = &graphics.placements[0];
    assert_eq!((placement.col, placement.row), (0, 1));
    assert_eq!((placement.cols, placement.rows), (3, 2));
    assert!(placement.exact);
    let image = graphics.image(placement.image).unwrap();
    assert_eq!((image.width, image.height), (30, 40));
    // The cursor ends up at the start of the line below the image.
    let cursor = term.state().active_grid().cursor;
    assert_eq!((cursor.x, cursor.y), (0, 3));
}

#[test]
fn a_sixel_image_that_does_not_fit_scrolls_the_screen() {
    let mut term = Terminal::new(10, 4, 100);
    term.state_mut().set_cell_size(10, 10);
    term.advance(b"\x1b[4;1H"); // last row
    term.advance(b"\x1bPq\"1;1;10;30#0;2;0;100;0~\x1b\\");

    let placement = &term.state().graphics.placements[0];
    // The content scrolled up so the whole image is on screen, with the
    // cursor on the line below it.
    let history = term.state().history_len();
    assert_eq!(placement.row, history as i64);
    assert_eq!(term.state().active_grid().cursor.y, 3);
}

#[test]
fn transmits_a_kitty_image_over_apc() {
    let mut term = Terminal::new(20, 10, 100);
    term.state_mut().set_cell_size(10, 20);
    let mut payload = String::from("\x1b_Ga=T,f=32,s=1,v=1,i=9,c=2,r=1;");
    payload.push_str("AAAAAA==");
    payload.push_str("\x1b\\");
    term.advance(payload.as_bytes());

    let graphics = &term.state().graphics;
    assert_eq!(graphics.image_count(), 1);
    assert_eq!(graphics.placement_count(), 1);
    assert_eq!(graphics.placements[0].image, 9);
    let response = String::from_utf8(term.take_responses().concat()).unwrap();
    assert!(response.contains("i=9"), "{response:?}");
    assert!(response.contains("OK"), "{response:?}");
}

#[test]
fn an_apc_split_across_reads_is_reassembled() {
    let mut term = Terminal::new(10, 4, 100);
    term.advance(b"a\x1b_Ga=t,f=32,s=1,v=1,i=1,m=1;AAAA");
    term.advance(b"\x1b\\\x1b_Gm=0;AA==\x1b\\b");
    // The APC must not leak into the text.
    assert_eq!(text(&term, 0), "ab");
    assert_eq!(term.state().graphics.image_count(), 1);
}

#[test]
fn an_unknown_dcs_does_not_print_its_payload() {
    let mut term = Terminal::new(10, 4, 100);
    term.advance(b"a\x1bP+qpayload\x1b\\b");
    assert_eq!(text(&term, 0), "ab");
}

#[test]
fn a_malformed_apc_does_not_swallow_the_next_sequence() {
    let mut term = Terminal::new(10, 4, 100);
    // The APC never gets its terminator; the CSI that follows must still work.
    term.advance(b"a\x1b_Gi=1\x1b[1;3Hb");
    assert_eq!(text(&term, 0), "a b");
}

#[test]
fn advertises_sixel_in_the_primary_device_attributes() {
    let mut term = Terminal::new(10, 4, 100);
    term.advance(b"\x1b[c");
    let response = String::from_utf8(term.take_responses().concat()).unwrap();
    assert_eq!(response, "\x1b[?1;2;4c");
}

#[test]
fn answers_window_manipulation_queries() {
    let mut term = Terminal::new(80, 24, 100);
    term.state_mut().set_cell_size(8, 16);

    term.advance(b"\x1b[16t");
    term.advance(b"\x1b[14t");
    term.advance(b"\x1b[18t");
    let responses = term.take_responses().concat();
    assert_eq!(
        String::from_utf8(responses).unwrap(),
        "\x1b[6;16;8t\x1b[4;384;640t\x1b[8;24;80t"
    );
}

/// A small red Sixel image, eight by sixteen pixels.
fn red_sixel() -> &'static [u8] {
    b"\x1bPq\"1;1;8;16#0;2;100;0;0!8~-\x1b\\"
}

#[test]
fn erasing_the_display_removes_the_images_on_it() {
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut().set_cell_size(8, 16);
    term.advance(red_sixel());
    assert_eq!(term.state().graphics.placement_count(), 1);

    term.advance(b"\x1b[2J");
    assert_eq!(term.state().graphics.placement_count(), 0);
}

#[test]
fn an_image_in_the_scrollback_survives_erasing_the_screen() {
    let mut term = Terminal::new(20, 3, 100);
    term.state_mut().set_cell_size(8, 16);
    term.advance(red_sixel());
    // Push the image into the scrollback.
    for _ in 0..6 {
        term.advance(b"\r\n");
    }
    assert_eq!(term.state().graphics.placement_count(), 1);

    term.advance(b"\x1b[2J");
    assert_eq!(
        term.state().graphics.placement_count(),
        1,
        "the image is above the screen and stays"
    );

    // `clear` also drops the scrollback.
    term.advance(b"\x1b[3J");
    assert_eq!(term.state().graphics.placement_count(), 0);
}

#[test]
fn erasing_a_line_removes_its_image() {
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut().set_cell_size(8, 16);
    term.advance(red_sixel());
    // The cursor is on the line below the image; go back to its line.
    term.advance(b"\x1b[1;1H\x1b[K");
    assert_eq!(term.state().graphics.placement_count(), 0);
}

#[test]
fn writing_over_a_sixel_image_removes_it() {
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut().set_cell_size(8, 16);
    term.advance(b"\x1b[2;3H");
    term.advance(red_sixel());
    assert_eq!(term.state().graphics.placement_count(), 1);

    // A preview is cleared by writing spaces over its cells, as yazi does.
    term.advance(b"\x1b[2;3H ");
    assert_eq!(term.state().graphics.placement_count(), 0);
}

#[test]
fn erasing_and_replacing_an_image_in_one_chunk_keeps_the_new_one() {
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut().set_cell_size(8, 16);
    term.advance(b"\x1b[2;3H");
    term.advance(red_sixel());
    assert_eq!(term.state().graphics.placement_count(), 1);

    // yazi clears a preview with spaces and draws the next image in one burst.
    let mut chunk = b"\x1b[2;3H ".to_vec();
    chunk.extend_from_slice(red_sixel());
    term.advance(&chunk);
    assert_eq!(term.state().graphics.placement_count(), 1);
}

#[test]
fn writing_next_to_a_sixel_image_keeps_it() {
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut().set_cell_size(8, 16);
    term.advance(b"\x1b[2;3H");
    term.advance(red_sixel());

    term.advance(b"\x1b[2;1Hx");
    assert_eq!(term.state().graphics.placement_count(), 1);
}

#[test]
fn writing_over_a_kitty_image_keeps_it() {
    let mut term = Terminal::new(20, 6, 100);
    term.state_mut().set_cell_size(10, 20);
    let mut payload = String::from("\x1b_Ga=T,f=32,s=1,v=1,i=9,c=2,r=1;");
    payload.push_str("AAAAAA==");
    payload.push_str("\x1b\\");
    term.advance(payload.as_bytes());
    assert_eq!(term.state().graphics.placement_count(), 1);

    // Kitty images are deleted by the client, not by text on top of them.
    term.advance(b"\x1b[1;1Hxx");
    assert_eq!(term.state().graphics.placement_count(), 1);
}

#[test]
fn osc8_links_the_text_it_covers() {
    let mut term = Terminal::new(20, 3, 100);
    term.advance(b"\x1b]8;;https://example.com/\x1b\\ab\x1b]8;;\x1b\\cd");

    let row = term.state().active_grid().row(0);
    let id = row[0].link;
    assert_ne!(id, 0);
    assert_eq!(row[1].link, id);
    assert_eq!(term.state().hyperlink(id), Some("https://example.com/"));
    assert_eq!(row[2].link, 0);
    assert_eq!(row[3].link, 0);
}

#[test]
fn osc8_reuses_the_id_of_a_repeated_target() {
    let mut term = Terminal::new(20, 3, 100);
    term.advance(b"\x1b]8;;https://a\x1b\\x\x1b]8;;\x1b\\y\x1b]8;;https://a\x1b\\z");

    let row = term.state().active_grid().row(0);
    assert_ne!(row[0].link, 0);
    assert_eq!(row[0].link, row[2].link);
    assert_eq!(row[1].link, 0);
}

#[test]
fn osc8_keeps_semicolons_in_the_target() {
    let mut term = Terminal::new(20, 3, 100);
    term.advance(b"\x1b]8;;https://example.com/a;b\x1b\\x");

    let row = term.state().active_grid().row(0);
    assert_eq!(
        term.state().hyperlink(row[0].link),
        Some("https://example.com/a;b")
    );
}

#[test]
fn a_link_survives_its_row_entering_the_scrollback() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b]8;;https://example.com/\x1b\\x\x1b]8;;\x1b\\\r\n\r\n\r\n");

    let row = term.state().history_row(0).expect("row 0 is in history");
    let id = row.get(0).link;
    assert_ne!(id, 0);
    assert_eq!(term.state().hyperlink(id), Some("https://example.com/"));
}

#[test]
fn erasing_does_not_keep_the_link_and_a_hard_reset_drops_the_table() {
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"\x1b]8;;https://example.com/\x1b\\x\x1b]8;;\x1b\\");
    term.advance(b"\x1b[2K");
    assert_eq!(
        term.state()
            .active_grid()
            .row(0)
            .first()
            .map_or(0, |cell| cell.link),
        0
    );

    term.advance(b"\x1b[1;1H\x1b]8;;https://example.com/\x1b\\x\x1b]8;;\x1b\\");
    let id = term.state().active_grid().row(0)[0].link;
    assert_ne!(id, 0);
    term.advance(b"\x1bc");
    assert_eq!(term.state().hyperlink(id), None);
}

#[test]
fn kitty_keyboard_flags_follow_the_stack() {
    let mut term = Terminal::new(10, 3, 100);
    assert_eq!(term.state().keyboard_flags(), 0);

    term.advance(b"\x1b[?u");
    assert_eq!(term.take_responses(), vec![b"\x1b[?0u".to_vec()]);

    term.advance(b"\x1b[>1u");
    assert_eq!(term.state().keyboard_flags(), 1);
    term.advance(b"\x1b[=3;2u");
    assert_eq!(term.state().keyboard_flags(), 3);
    term.advance(b"\x1b[>0u");
    assert_eq!(term.state().keyboard_flags(), 0);
    term.advance(b"\x1b[<u");
    assert_eq!(term.state().keyboard_flags(), 3);
    term.advance(b"\x1b[<2u");
    assert_eq!(term.state().keyboard_flags(), 0);
}

#[test]
fn kitty_keyboard_flags_are_per_screen_and_mask_unsupported_bits() {
    let mut term = Terminal::new(10, 3, 100);
    // Alternate keys (bit 2) are not implemented and must not be advertised.
    term.advance(b"\x1b[>4u");
    assert_eq!(term.state().keyboard_flags(), 0);

    term.advance(b"\x1b[>1u\x1b[?1049h\x1b[>2u");
    assert_eq!(term.state().keyboard_flags(), 2);
    term.advance(b"\x1b[?1049l");
    assert_eq!(term.state().keyboard_flags(), 1);
}

#[test]
fn osc8_drops_an_oversized_target() {
    let mut term = Terminal::new(10, 3, 100);
    let mut sequence = b"\x1b]8;;https://example.com/".to_vec();
    sequence.extend_from_slice(&[b'a'; 4096]);
    sequence.extend_from_slice(b"\x1b\\x");
    term.advance(&sequence);
    assert_eq!(term.state().active_grid().row(0)[0].link, 0);
}

#[test]
fn osc8_links_with_different_ids_stay_separate() {
    let mut term = Terminal::new(20, 3, 100);
    term.advance(b"\x1b]8;id=a;https://example.com\x1b\\a\x1b]8;id=b;https://example.com\x1b\\b");

    let row = term.state().active_grid().row(0);
    assert_ne!(row[0].link, 0);
    assert_ne!(row[0].link, row[1].link);
}

#[test]
fn osc133_marks_prompts_and_command_output() {
    let mut term = Terminal::new(20, 4, 100);
    term.advance(b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\ls\r\n\x1b]133;C\x1b\\out\r\n");

    let marks = term.state().prompt_marks();
    assert_eq!(marks.len(), 2);
    assert!(!marks[0].command);
    assert_eq!(marks[0].row, 0);
    assert!(marks[1].command);
    assert_eq!(marks[1].row, 1);
}

#[test]
fn prompt_marks_leave_with_the_history() {
    let mut term = Terminal::new(10, 2, 1);
    term.advance(b"\x1b]133;A\x1b\\$");
    assert_eq!(term.state().prompt_marks().len(), 1);
    term.advance(b"\r\n\r\n\r\n");
    assert!(term.state().prompt_marks().is_empty());
}

#[test]
fn osc7_reports_the_working_directory() {
    let mut term = Terminal::new(10, 3, 100);
    term.advance(b"\x1b]7;file://meow/home/pdlayer/proj\x1b\\");
    assert_eq!(term.state().cwd(), Some("/home/pdlayer/proj"));
    term.advance(b"\x1b]7;file:///tmp\x1b\\");
    assert_eq!(term.state().cwd(), Some("/tmp"));
}

#[test]
fn sgr_underline_styles_and_colours() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b[4:4mA\x1b[0m\x1b[4:5mB\x1b[0m\x1b[58;5;9mC\x1b[0m\x1b[59mD");

    let cell = |x: usize| *term.state().active_grid().cell(x, 0);
    assert_eq!(cell(0).attrs.underline, UnderlineStyle::Dotted);
    assert_eq!(cell(1).attrs.underline, UnderlineStyle::Dashed);
    assert_eq!(cell(2).attrs.underline_color, Color::Indexed(9));
    assert_eq!(cell(2).attrs.underline, UnderlineStyle::None);
    assert_eq!(cell(3).attrs.underline_color, Color::Default);
}

#[test]
fn shrinking_scrollback_limit_trims_history_and_marks() {
    let mut term = Terminal::new(10, 2, 100);
    term.advance(b"\x1b]133;A\x1b\\line0\r\nline1\r\nline2\r\nline3\r\n\x1b]133;A\x1b\\line4\r\nline5");
    assert_eq!(term.state().history_len(), 4);
    assert_eq!(term.state().prompt_marks().len(), 2);

    term.state_mut().scroll_up_view(4);
    assert_eq!(term.state().scroll_offset, 4);

    term.state_mut().set_scrollback_limit(2);
    assert_eq!(term.state().history_len(), 2);
    assert_eq!(term.state().scroll_offset, 2);
    // The mark on row 0 was trimmed; the mark on row 4 shifted down by 2 to row 2.
    let marks = term.state().prompt_marks();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].row, 2);
}
