//! Scrollback search.

use witty_core::term::TerminalState;
use witty_render::Highlight;

/// Search scans at most this many of the newest history rows, so a 1M-row
/// scrollback cannot freeze the UI on every keystroke.
const SCAN_ROWS: usize = 20_000;
/// Hard cap on stored matches; `SearchState::truncated` tells the user.
const MATCH_CAP: usize = 5_000;

#[derive(Default)]
pub struct SearchState {
    pub active: bool,
    pub query: String,
    pub matches: Vec<Highlight>,
    pub current: usize,
    pub truncated: bool,
}

impl SearchState {
    pub fn begin(&mut self) {
        self.active = true;
        self.query.clear();
        self.matches.clear();
        self.current = 0;
        self.truncated = false;
    }

    pub fn close(&mut self) {
        self.active = false;
        self.matches.clear();
        self.query.clear();
        self.current = 0;
        self.truncated = false;
    }

    pub fn update(&mut self, term: &TerminalState) {
        self.matches = find_matches(term, &self.query);
        self.current = 0;
        let grid = term.active_grid();
        let total_rows = if term.alt_active {
            grid.rows
        } else {
            term.history_len() + grid.rows
        };
        self.truncated = total_rows > SCAN_ROWS || self.matches.len() >= MATCH_CAP;
    }

    pub fn next(&mut self, term: &mut TerminalState) {
        if self.matches.is_empty() {
            return;
        }
        self.current = (self.current + 1) % self.matches.len();
        self.scroll_to_current(term);
    }

    pub fn previous(&mut self, term: &mut TerminalState) {
        if self.matches.is_empty() {
            return;
        }
        self.current = (self.current + self.matches.len() - 1) % self.matches.len();
        self.scroll_to_current(term);
    }

    pub fn scroll_to_current(&self, term: &mut TerminalState) {
        if term.alt_active {
            return;
        }
        let Some(found) = self.matches.get(self.current) else {
            return;
        };
        let history = term.history_len();
        let rows = term.active_grid().rows;
        let desired_start = found.row.saturating_sub(rows / 3);
        term.scroll_offset = history.saturating_sub(desired_start);
    }

    pub fn status(&self) -> String {
        if self.query.is_empty() {
            String::new()
        } else if self.matches.is_empty() {
            "no match".to_string()
        } else {
            format!(
                "{}/{}{}",
                self.current + 1,
                self.matches.len(),
                if self.truncated { "+" } else { "" }
            )
        }
    }

    pub fn bar_text(&self) -> String {
        let status = self.status();
        if status.is_empty() {
            format!("/{}", self.query)
        } else {
            format!("/{}    {}", self.query, status)
        }
    }
}

pub fn find_matches(term: &TerminalState, query: &str) -> Vec<Highlight> {
    let needle: Vec<char> = query.chars().map(lower).collect();
    if needle.is_empty() {
        return Vec::new();
    }

    let grid = term.active_grid();
    let total_rows = if term.alt_active {
        grid.rows
    } else {
        term.history_len() + grid.rows
    };

    let mut matches = Vec::new();
    let mut scratch = Vec::new();
    let mut chars: Vec<char> = Vec::with_capacity(grid.cols);
    let mut display: Vec<(usize, usize)> = Vec::with_capacity(grid.cols);
    let first_row = total_rows.saturating_sub(SCAN_ROWS);
    for row in first_row..total_rows {
        let Some(row_ref) = term.history_row(row) else {
            continue;
        };
        let cells = row_ref.to_cells(&mut scratch);
        // Keep one entry per character and a parallel display-column map, so
        // wide characters match without padding and highlights still cover
        // both of their cells.
        chars.clear();
        display.clear();
        let mut column = 0;
        for cell in cells {
            if cell.continuation {
                continue;
            }
            chars.push(lower(cell.ch));
            let width = if cell.wide { 2 } else { 1 };
            display.push((column, width));
            column += width;
        }
        // Missing cells at the end of a lazily stored row are blank.
        while column < grid.cols {
            chars.push(' ');
            display.push((column, 1));
            column += 1;
        }
        if chars.len() < needle.len() {
            continue;
        }
        for start in 0..=chars.len() - needle.len() {
            if chars[start..start + needle.len()] == needle[..] {
                let (first, _) = display[start];
                let (last, last_width) = display[start + needle.len() - 1];
                matches.push(Highlight {
                    row,
                    start: first,
                    end: last + last_width,
                });
                if matches.len() >= MATCH_CAP {
                    return matches;
                }
            }
        }
    }
    matches
}

fn lower(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use witty_core::term::Terminal;

    fn terminal() -> Terminal {
        let mut term = Terminal::new(20, 3, 100);
        term.advance(b"alpha\r\nbeta\r\ngamma\r\ndelta\r\n");
        term
    }

    #[test]
    fn finds_matches_in_scrollback_and_screen() {
        let term = terminal();
        let matches = find_matches(term.state(), "gamma");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].row, 2);
        assert_eq!((matches[0].start, matches[0].end), (0, 5));
    }

    #[test]
    fn search_is_case_insensitive() {
        let term = terminal();
        assert_eq!(find_matches(term.state(), "GAMMA").len(), 1);
    }

    #[test]
    fn counts_overlapping_occurrences_per_row() {
        let term = terminal();
        assert_eq!(find_matches(term.state(), "a").len(), 6);
    }

    #[test]
    fn empty_query_matches_nothing() {
        let term = terminal();
        assert!(find_matches(term.state(), "").is_empty());
    }

    #[test]
    fn reports_status_and_bar_text() {
        let mut state = SearchState::default();
        state.begin();
        assert_eq!(state.bar_text(), "/");

        let term = terminal();
        state.query = "gamma".to_string();
        state.update(term.state());
        assert_eq!(state.status(), "1/1");
        assert_eq!(state.bar_text(), "/gamma    1/1");

        state.query = "missing".to_string();
        state.update(term.state());
        assert_eq!(state.status(), "no match");
    }

    #[test]
    fn wraps_navigation_between_matches() {
        let mut state = SearchState::default();
        state.begin();
        state.query = "a".to_string();
        let mut term = terminal();
        state.update(term.state());
        assert_eq!(state.current, 0);

        state.previous(term.state_mut());
        assert_eq!(state.current, 5);
        state.next(term.state_mut());
        assert_eq!(state.current, 0);
    }

    #[test]
    fn scrolls_to_show_the_current_match() {
        let mut term = Terminal::new(20, 3, 200);
        for i in 0..40 {
            term.advance(format!("line-{i}\r\n").as_bytes());
        }
        let history = term.state().history_len();
        let mut state = SearchState::default();
        state.begin();
        state.query = "line-20".to_string();
        state.update(term.state());
        assert_eq!(state.matches.len(), 1);

        state.scroll_to_current(term.state_mut());
        assert_eq!(term.state().scroll_offset, history - 19);
    }

    #[test]
    fn finds_wide_character_queries() {
        let mut term = Terminal::new(20, 3, 100);
        term.advance("你好世界".as_bytes());
        let matches = find_matches(term.state(), "好世");
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].start, matches[0].end), (2, 6));

        let matches = find_matches(term.state(), "你好");
        assert_eq!((matches[0].start, matches[0].end), (0, 4));
    }

    #[test]
    fn closing_clears_the_query() {
        let mut state = SearchState::default();
        state.begin();
        state.query = "abc".to_string();
        state.close();
        assert!(!state.active);
        assert!(state.query.is_empty());
        assert!(state.matches.is_empty());
    }

    #[test]
    fn matches_spaces_past_a_compact_history_row() {
        let mut term = Terminal::new(20, 2, 100);
        term.advance(b"abc\r\ndef\r\n");

        assert_eq!(term.state().history_len(), 1);
        let matches = find_matches(term.state(), "abc   ");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].row, 0);
        assert_eq!((matches[0].start, matches[0].end), (0, 6));
    }

    #[test]
    fn matches_text_after_a_blank_history_row() {
        let mut term = Terminal::new(20, 1, 100);
        term.advance(b"one\r\n\r\ntwo\r\n");

        let matches = find_matches(term.state(), "two");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].row, 2);
    }
}
