//! Converting a grid selection into clipboard text.

use witty_core::term::TerminalState;
use witty_render::Selection;

/// Extract the selected cells, trimming trailing blanks on every row.
///
/// Selection coordinates are absolute history rows and display columns, so
/// scrollback, wide characters and selections that span rows all work.
pub fn selection_text(term: &TerminalState, selection: Selection) -> String {
    let selection = selection.normalized();
    let width = term.active_grid().cols;
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut scratch = Vec::new();

    for row in selection.start.0..=selection.end.0 {
        let cells = match term.history_row(row) {
            Some(row_ref) => row_ref.to_cells(&mut scratch),
            None => &[],
        };
        let start = if row == selection.start.0 {
            selection.start.1.min(width - 1)
        } else {
            0
        };
        let end = if row == selection.end.0 {
            selection.end.1.min(width - 1)
        } else {
            width - 1
        };
        if start > end {
            continue;
        }

        let mut line = String::new();
        for col in start..=end {
            let cell = cells.get(col).copied().unwrap_or_default();
            if !cell.continuation {
                line.push(cell.ch);
            }
        }
        while line.ends_with(' ') {
            line.pop();
        }
        out.push_str(&line);
        if row != selection.end.0 {
            out.push('\n');
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use witty_core::term::Terminal;

    fn terminal() -> Terminal {
        let mut term = Terminal::new(20, 4, 100);
        term.advance(b"first line\r\nsecond line\r\n");
        term
    }

    #[test]
    fn copies_a_single_row() {
        let term = terminal();
        let text = selection_text(
            term.state(),
            Selection {
                start: (0, 0),
                end: (0, 5),
            },
        );
        assert_eq!(text, "first");
    }

    #[test]
    fn copies_multiple_rows() {
        let term = terminal();
        let text = selection_text(
            term.state(),
            Selection {
                start: (0, 6),
                end: (1, 5),
            },
        );
        assert_eq!(text, "line\nsecond");
    }

    #[test]
    fn normalizes_reversed_selections() {
        let term = terminal();
        let forward = Selection {
            start: (0, 0),
            end: (1, 5),
        };
        let backward = Selection {
            start: (1, 5),
            end: (0, 0),
        };
        assert_eq!(
            selection_text(term.state(), forward),
            selection_text(term.state(), backward)
        );
    }

    #[test]
    fn trims_trailing_blank_cells() {
        let term = terminal();
        let text = selection_text(
            term.state(),
            Selection {
                start: (0, 0),
                end: (0, 19),
            },
        );
        assert_eq!(text, "first line");
    }

    #[test]
    fn keeps_wide_characters_intact() {
        let mut term = Terminal::new(20, 4, 100);
        term.advance("你好世界".as_bytes());
        let text = selection_text(
            term.state(),
            Selection {
                start: (0, 0),
                end: (0, 7),
            },
        );
        assert_eq!(text, "你好世界");
    }

    #[test]
    fn selects_across_short_and_blank_history_rows() {
        let mut term = Terminal::new(10, 1, 100);
        term.advance(b"one\r\n\r\ntwo\r\n");

        let text = selection_text(
            term.state(),
            Selection {
                start: (0, 0),
                end: (2, 3),
            },
        );
        assert_eq!(text, "one\n\ntwo");
    }
}
