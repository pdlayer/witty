//! The visible character grid: cells, cursor, scrolling and erase operations.

use std::collections::VecDeque;
use unicode_normalization::UnicodeNormalization;
use unicode_width::UnicodeWidthChar;

use crate::color::Color;

/// How a cell's text is underlined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Text attributes applied to a cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: UnderlineStyle,
    pub blink: bool,
    pub reverse: bool,
    pub hidden: bool,
    pub strikethrough: bool,
    /// Color of the underline, or `Color::Default` to follow the text.
    pub underline_color: Color,
}

const DEFAULT_ATTRS: Attrs = Attrs {
    bold: false,
    dim: false,
    italic: false,
    underline: UnderlineStyle::None,
    blink: false,
    reverse: false,
    hidden: false,
    strikethrough: false,
    underline_color: Color::Default,
};

/// A single terminal cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    /// A combining mark attached to `ch`, or `'\0'`.
    pub combining: char,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// Identifier of the OSC 8 hyperlink covering this cell, or 0.
    pub link: u32,
    /// First half of a double-width character.
    pub wide: bool,
    /// Second half of a double-width character.
    pub continuation: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self::blank()
    }
}

impl Cell {
    pub const fn blank() -> Self {
        Self {
            ch: ' ',
            combining: '\0',
            fg: Color::Default,
            bg: Color::Default,
            attrs: DEFAULT_ATTRS,
            link: 0,
            wide: false,
            continuation: false,
        }
    }

    /// A blank cell with the pen's colors but no attributes or link. Erasing
    /// is not printing, so it does not extend the hyperlink the pen carries.
    pub const fn blank_with(pen: Pen) -> Self {
        Self {
            ch: ' ',
            combining: '\0',
            fg: pen.fg,
            bg: pen.bg,
            attrs: DEFAULT_ATTRS,
            link: 0,
            wide: false,
            continuation: false,
        }
    }
}

/// A logically blank cell with default colors. Cells beyond a row's `len`
/// are treated as this value, so rows only materialize the prefix that was
/// actually written.
pub const BLANK: Cell = Cell::blank();

/// Blank cells with non-default colors are visible, so they must be stored.
#[inline]
fn pen_is_default(pen: Pen) -> bool {
    pen.fg == Color::Default && pen.bg == Color::Default
}

/// Whether a cell can be represented by a single plain ASCII byte.
#[inline]
fn cell_is_plain(cell: &Cell) -> bool {
    cell.ch.is_ascii()
        && !cell.ch.is_ascii_control()
        && cell.combining == '\0'
        && cell.fg == Color::Default
        && cell.bg == Color::Default
        && cell.attrs == Attrs::default()
        && cell.link == 0
        && !cell.wide
        && !cell.continuation
}

/// Materialize a cell at `x`, padding the gap with default blanks.
#[inline]
fn ensure_cell(row: &mut Vec<Cell>, x: usize) -> &mut Cell {
    if row.len() <= x {
        row.resize(x + 1, BLANK);
    }
    &mut row[x]
}

#[inline]
fn trim_trailing_blanks(row: &mut Vec<Cell>) {
    while row.last() == Some(&BLANK) {
        row.pop();
    }
}

/// A borrowed terminal row. Scrollback stores plain text compactly, so a row
/// may need materializing before it can be treated as cells.
#[derive(Clone, Copy, Debug)]
pub enum RowRef<'a> {
    Cells(&'a [Cell]),
    Plain(&'a [u8]),
}

impl<'a> RowRef<'a> {
    #[inline]
    pub fn is_empty(self) -> bool {
        match self {
            RowRef::Cells(cells) => cells.is_empty(),
            RowRef::Plain(bytes) => bytes.is_empty(),
        }
    }

    #[inline]
    pub fn len(self) -> usize {
        match self {
            RowRef::Cells(cells) => cells.len(),
            RowRef::Plain(bytes) => bytes.len(),
        }
    }

    /// Read one cell; columns past the stored prefix are blank.
    #[inline]
    pub fn get(self, x: usize) -> Cell {
        match self {
            RowRef::Cells(cells) => cells.get(x).copied().unwrap_or(BLANK),
            RowRef::Plain(bytes) => bytes.get(x).map_or(BLANK, |&byte| Cell {
                ch: byte as char,
                ..BLANK
            }),
        }
    }

    /// Materialize a plain row into `out` and return a cell slice. Cell rows
    /// are returned directly without copying.
    pub fn to_cells<'b>(self, out: &'b mut Vec<Cell>) -> &'b [Cell]
    where
        'a: 'b,
    {
        match self {
            RowRef::Cells(cells) => cells,
            RowRef::Plain(bytes) => {
                out.clear();
                out.reserve(bytes.len());
                out.extend(bytes.iter().map(|&byte| Cell {
                    ch: byte as char,
                    ..BLANK
                }));
                out
            }
        }
    }
}

/// The current drawing attributes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pen {
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
    /// OSC 8 hyperlink applied to printed text, or 0 for none.
    pub link: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub x: usize,
    pub y: usize,
}

/// One grid row. `plain` is true while every materialized cell is printable
/// ASCII with default colors and attributes, which lets scrollback store the
/// row as bytes instead of a full cell buffer.
pub struct GridRow {
    pub(crate) cells: Vec<Cell>,
    pub(crate) plain: bool,
}

impl GridRow {
    #[inline]
    fn new(capacity: usize) -> Self {
        Self {
            cells: Vec::with_capacity(capacity),
            plain: true,
        }
    }
}

/// A rectangular character grid with its own cursor and scroll region.
///
/// Rows are stored separately so scrolling moves row pointers instead of
/// copying the whole screen. This is the hot path for `cat`-style output.
pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    /// Screen rows. A deque makes a full-screen scroll a pop at the front
    /// and a push at the back instead of shifting every row pointer.
    cells: VecDeque<GridRow>,
    pub cursor: Cursor,
    pub saved_cursor: Cursor,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    pub wrap_pending: bool,
    pub origin_mode: bool,
    pub auto_wrap: bool,
    pub insert_mode: bool,
    pub tabs: Vec<bool>,
    /// Recycled row buffers, so scrolling does not allocate per line.
    spare_rows: Vec<GridRow>,
    /// Cells written since the terminal last looked, as `(row, start, end)`.
    /// The terminal uses this to drop images that the text covered.
    written: Vec<(usize, usize, usize)>,
    /// Whether `written` is worth recording. Only cell-attached images care,
    /// and the bookkeeping costs about 20% on a text flood.
    track_written: bool,
}

impl Grid {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            cells: (0..rows).map(|_| GridRow::new(cols)).collect(),
            cursor: Cursor::default(),
            saved_cursor: Cursor::default(),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            wrap_pending: false,
            origin_mode: false,
            auto_wrap: true,
            insert_mode: false,
            tabs: default_tabs(cols),
            spare_rows: Vec::new(),
            written: Vec::new(),
            track_written: false,
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let mut cells: Vec<GridRow> = (0..rows).map(|_| GridRow::new(cols)).collect();
        let copy_rows = rows.min(self.rows);
        let copy_cols = cols.min(self.cols);
        for y in 0..copy_rows {
            let src = &self.cells[y];
            let n = copy_cols.min(src.cells.len());
            cells[y].cells.extend_from_slice(&src.cells[..n]);
            // Truncation can only remove cells, so the flag stays valid.
            cells[y].plain = src.plain;
        }
        self.cols = cols;
        self.rows = rows;
        self.cells = VecDeque::from(cells);
        self.cursor.x = self.cursor.x.min(cols - 1);
        self.cursor.y = self.cursor.y.min(rows - 1);
        self.saved_cursor.x = self.saved_cursor.x.min(cols - 1);
        self.saved_cursor.y = self.saved_cursor.y.min(rows - 1);
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        self.wrap_pending = false;
        self.tabs = default_tabs(cols);
        self.spare_rows.clear();
        self.written.clear();
        self.track_written = false;
    }

    pub fn reset(&mut self) {
        for row in &mut self.cells {
            row.cells.clear();
            row.plain = true;
        }
        self.cursor = Cursor::default();
        self.saved_cursor = Cursor::default();
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.wrap_pending = false;
        self.origin_mode = false;
        self.auto_wrap = true;
        self.insert_mode = false;
        self.tabs = default_tabs(self.cols);
        self.spare_rows.clear();
        self.written.clear();
        self.track_written = false;
    }

    #[inline]
    pub fn cell(&self, x: usize, y: usize) -> &Cell {
        self.cells[y].cells.get(x).unwrap_or(&BLANK)
    }

    #[inline]
    pub fn cell_mut(&mut self, x: usize, y: usize) -> &mut Cell {
        let row = &mut self.cells[y];
        // The caller can write any style through this reference.
        row.plain = false;
        ensure_cell(&mut row.cells, x)
    }

    #[inline]
    pub fn row(&self, y: usize) -> &[Cell] {
        &self.cells[y].cells
    }

    #[inline]
    pub fn set_cell(&mut self, x: usize, y: usize, cell: Cell) {
        if x < self.cols && y < self.rows {
            let row = &mut self.cells[y];
            if !cell_is_plain(&cell) {
                row.plain = false;
            }
            *ensure_cell(&mut row.cells, x) = cell;
            self.note_written(y, x, x + 1);
        }
    }

    /// Record that `x0..x1` on `y` was overwritten.
    ///
    /// Runs are merged with the previous one when they touch, so a full-row
    /// erase or a long ASCII run costs one entry per row.
    #[inline]
    fn note_written(&mut self, y: usize, x0: usize, x1: usize) {
        if !self.track_written {
            return;
        }
        let x1 = x1.min(self.cols);
        if x0 >= x1 || y >= self.rows {
            return;
        }
        if let Some(last) = self.written.last_mut()
            && last.0 == y
            && x0 <= last.2
            && last.1 <= x1
        {
            last.1 = last.1.min(x0);
            last.2 = last.2.max(x1);
            return;
        }
        self.written.push((y, x0, x1));
    }

    /// Start or stop recording written cells. `Terminal` turns this on only
    /// while a Sixel image could be invalidated by text.
    pub fn set_track_written(&mut self, track: bool) {
        self.track_written = track;
    }

    /// The runs written since the last call, as `(row, start, end)`.
    pub fn take_written(&mut self) -> Vec<(usize, usize, usize)> {
        std::mem::take(&mut self.written)
    }

    fn clear_row(&mut self, y: usize, pen: Pen) {
        if y >= self.rows {
            return;
        }
        self.note_written(y, 0, self.cols);
        let row = &mut self.cells[y];
        if pen_is_default(pen) {
            row.cells.clear();
            row.plain = true;
        } else {
            row.cells.clear();
            row.cells.resize(self.cols, Cell::blank_with(pen));
            row.plain = false;
        }
    }

    /// Materialize the missing tail so the classic full-width edit logic can
    /// run unchanged. The implicit tail is always default blank, regardless
    /// of the pen: only cells the edit actually writes should take its style.
    fn ensure_full_row(&mut self, y: usize) {
        let row = &mut self.cells[y];
        if row.cells.len() < self.cols {
            row.cells.resize(self.cols, BLANK);
        }
    }

    /// Blank `start..end` on a row, keeping the logical tail implicit when the
    /// pen is default and the erase reaches the end of the line.
    fn erase_range(&mut self, y: usize, start: usize, end_exclusive: usize, pen: Pen) {
        if y >= self.rows {
            return;
        }
        let start = start.min(self.cols);
        let end = end_exclusive.min(self.cols);
        if start >= end {
            return;
        }
        self.note_written(y, start, end);
        let blank = Cell::blank_with(pen);
        let default_pen = pen_is_default(pen);
        let row = &mut self.cells[y];
        if start >= row.cells.len() {
            if default_pen {
                return;
            }
            if row.cells.len() < start {
                row.cells.resize(start, BLANK);
            }
            if row.cells.len() < end {
                row.cells.resize(end, blank);
            }
            row.cells[start..end].fill(blank);
            row.plain = false;
            return;
        }
        if row.cells.len() < end {
            row.cells.resize(end, blank);
        }
        if default_pen && end == row.cells.len() {
            row.cells.truncate(start);
        } else {
            row.cells[start..end].fill(blank);
            if !default_pen {
                row.plain = false;
            }
        }
    }

    pub fn carriage_return(&mut self) {
        self.cursor.x = 0;
        self.wrap_pending = false;
    }

    pub fn backspace(&mut self) {
        if self.cursor.x > 0 {
            self.cursor.x -= 1;
        }
        self.wrap_pending = false;
    }

    pub fn tab(&mut self) {
        let mut x = self.cursor.x + 1;
        while x < self.cols && !self.tabs.get(x).copied().unwrap_or(false) {
            x += 1;
        }
        self.cursor.x = x.min(self.cols - 1);
        self.wrap_pending = false;
    }

    pub fn backtab(&mut self) {
        let mut x = self.cursor.x;
        while x > 0 {
            x -= 1;
            if self.tabs.get(x).copied().unwrap_or(false) {
                break;
            }
        }
        self.cursor.x = x;
        self.wrap_pending = false;
    }

    pub fn set_tab(&mut self) {
        if self.cursor.x < self.tabs.len() {
            self.tabs[self.cursor.x] = true;
        }
    }

    pub fn clear_tab(&mut self, mode: u16) {
        match mode {
            0 => {
                if self.cursor.x < self.tabs.len() {
                    self.tabs[self.cursor.x] = false;
                }
            }
            3 => self.tabs.fill(false),
            _ => {}
        }
    }

    pub fn move_to(&mut self, x: usize, y: usize) {
        let y = if self.origin_mode {
            self.scroll_top + y
        } else {
            y
        };
        let max_y = if self.origin_mode {
            self.scroll_bottom
        } else {
            self.rows - 1
        };
        self.cursor.x = x.min(self.cols - 1);
        self.cursor.y = y.min(max_y);
        self.wrap_pending = false;
    }

    pub fn linefeed(&mut self, pen: Pen) -> Vec<GridRow> {
        let mut removed = Vec::new();
        self.linefeed_into(pen, &mut removed);
        removed
    }

    /// [`Self::linefeed`] that appends scrolled-out rows to `removed`.
    #[inline]
    pub fn linefeed_into(&mut self, pen: Pen, removed: &mut Vec<GridRow>) {
        self.wrap_pending = false;
        if self.cursor.y >= self.scroll_bottom {
            self.scroll_up_into(1, pen, removed);
        } else {
            self.cursor.y += 1;
        }
    }

    pub fn reverse_index(&mut self, pen: Pen) {
        self.wrap_pending = false;
        if self.cursor.y == self.scroll_top {
            self.scroll_down(1, pen);
        } else if self.cursor.y > 0 {
            self.cursor.y -= 1;
        }
    }

    /// Return a scrolled-out row to the pool for reuse.
    pub fn recycle_row(&mut self, row: GridRow) {
        if self.spare_rows.len() >= 64 || row.cells.capacity() == 0 {
            return;
        }
        let mut row = row;
        row.cells.clear();
        row.plain = true;
        if row.cells.capacity() < self.cols {
            row.cells.reserve(self.cols);
        }
        self.spare_rows.push(row);
    }

    fn blank_row(&mut self, pen: Pen) -> GridRow {
        let blank = Cell::blank_with(pen);
        let default_pen = pen_is_default(pen);
        match self.spare_rows.pop() {
            Some(mut row) => {
                row.cells.clear();
                if default_pen {
                    if row.cells.capacity() < self.cols {
                        row.cells.reserve(self.cols);
                    }
                } else {
                    row.cells.resize(self.cols, blank);
                }
                row.plain = default_pen;
                row
            }
            None => {
                if default_pen {
                    GridRow::new(self.cols)
                } else {
                    GridRow {
                        cells: vec![blank; self.cols],
                        plain: false,
                    }
                }
            }
        }
    }

    /// Scroll the scroll region up, returning rows that left the full screen.
    pub fn scroll_up(&mut self, n: usize, pen: Pen) -> Vec<GridRow> {
        let mut removed = Vec::new();
        self.scroll_up_into(n, pen, &mut removed);
        removed
    }

    /// Scroll the scroll region up and append the rows that left the full
    /// screen to `removed`. Reusing the caller's buffer keeps the newline hot
    /// path free of allocations.
    pub fn scroll_up_into(&mut self, n: usize, pen: Pen, removed: &mut Vec<GridRow>) {
        let region = self.scroll_bottom.saturating_sub(self.scroll_top) + 1;
        let n = n.min(region);
        if n == 0 {
            return;
        }
        let full_screen = self.scroll_top == 0 && self.scroll_bottom + 1 == self.rows;
        if full_screen {
            for _ in 0..n {
                let Some(row) = self.cells.pop_front() else {
                    break;
                };
                removed.push(row);
                let blank = self.blank_row(pen);
                self.cells.push_back(blank);
            }
            return;
        }
        for _ in 0..n {
            if let Some(row) = self.cells.remove(self.scroll_top) {
                self.recycle_row(row);
            }
            let blank = self.blank_row(pen);
            self.cells.insert(self.scroll_bottom, blank);
        }
    }

    pub fn scroll_down(&mut self, n: usize, pen: Pen) {
        let region = self.scroll_bottom.saturating_sub(self.scroll_top) + 1;
        let n = n.min(region);
        if n == 0 {
            return;
        }
        for _ in 0..n {
            if let Some(row) = self.cells.remove(self.scroll_bottom) {
                self.recycle_row(row);
            }
            let blank = self.blank_row(pen);
            self.cells.insert(self.scroll_top, blank);
        }
    }

    /// Write a run of printable text. ASCII is written directly into the row
    /// without per-character width lookups or wide-cell checks.
    pub fn put_text(&mut self, text: &str, pen: Pen) -> Vec<GridRow> {
        if text.is_ascii() {
            return self.put_ascii_str(text.as_bytes(), pen);
        }
        let mut removed = Vec::new();
        for ch in text.chars() {
            removed.extend(self.put_char(ch, pen));
        }
        removed
    }

    /// Write a run of printable ASCII bytes.
    pub fn put_ascii_str(&mut self, bytes: &[u8], pen: Pen) -> Vec<GridRow> {
        let mut removed = Vec::new();
        let template = Cell {
            ch: ' ',
            combining: '\0',
            fg: pen.fg,
            bg: pen.bg,
            attrs: pen.attrs,
            link: pen.link,
            wide: false,
            continuation: false,
        };
        let template_plain = cell_is_plain(&template);
        let mut i = 0;
        while i < bytes.len() {
            if self.insert_mode {
                for &byte in &bytes[i..] {
                    self.put_ascii(byte, pen, &mut removed);
                }
                break;
            }
            if self.wrap_pending {
                if self.auto_wrap {
                    self.linefeed_into(pen, &mut removed);
                    self.cursor.x = 0;
                    self.wrap_pending = false;
                } else {
                    self.put_ascii(bytes[i], pen, &mut removed);
                    i += 1;
                    continue;
                }
            }
            let y = self.cursor.y;
            let x = self.cursor.x;
            let available = self.cols - x;
            let run = available.min(bytes.len() - i);
            // Wide characters from earlier output need their partner fixed
            // up; that is rare, so let the scalar path handle the cell.
            {
                let row = &mut self.cells[y];
                if row.cells.len() < x {
                    row.cells.resize(x, BLANK);
                }
                let overlap = (x + run).min(row.cells.len());
                if row.cells[x..overlap]
                    .iter()
                    .any(|cell| cell.wide || cell.continuation)
                {
                    self.put_ascii(bytes[i], pen, &mut removed);
                    i += 1;
                    continue;
                }
                if !template_plain {
                    row.plain = false;
                }
                let written = overlap - x;
                for (cell, &byte) in row.cells[x..overlap].iter_mut().zip(&bytes[i..i + written]) {
                    *cell = Cell {
                        ch: byte as char,
                        ..template
                    };
                }
                if written < run {
                    // The tail beyond the materialized prefix is logically
                    // blank, so only the new cells need to be appended.
                    row.cells
                        .extend(bytes[i + written..i + run].iter().map(|&byte| Cell {
                            ch: byte as char,
                            ..template
                        }));
                }
            }
            self.note_written(y, x, x + run);
            i += run;
            if run == available {
                self.cursor.x = self.cols - 1;
                self.wrap_pending = self.auto_wrap;
            } else {
                self.cursor.x = x + run;
            }
        }
        removed
    }

    #[inline]
    pub(crate) fn put_ascii(&mut self, byte: u8, pen: Pen, removed: &mut Vec<GridRow>) {
        if self.insert_mode {
            removed.extend(self.put_char(byte as char, pen));
            return;
        }
        if self.wrap_pending {
            if self.auto_wrap {
                self.linefeed_into(pen, removed);
                self.cursor.x = 0;
                self.wrap_pending = false;
            } else {
                removed.extend(self.put_char(byte as char, pen));
                return;
            }
        }
        let y = self.cursor.y;
        let x = self.cursor.x;
        let existing = *self.cell(x, y);
        if existing.wide || existing.continuation {
            removed.extend(self.put_char(byte as char, pen));
            return;
        }
        self.set_cell(
            x,
            y,
            Cell {
                ch: byte as char,
                combining: '\0',
                fg: pen.fg,
                bg: pen.bg,
                attrs: pen.attrs,
                link: pen.link,
                wide: false,
                continuation: false,
            },
        );
        if x + 1 >= self.cols {
            self.cursor.x = self.cols - 1;
            self.wrap_pending = self.auto_wrap;
        } else {
            self.cursor.x = x + 1;
        }
    }

    pub fn put_char(&mut self, ch: char, pen: Pen) -> Vec<GridRow> {
        let width = ch.width().unwrap_or(0);
        if width == 0 {
            self.attach_combining(ch);
            return Vec::new();
        }
        let mut removed = Vec::new();
        if self.wrap_pending {
            if self.auto_wrap {
                self.linefeed_into(pen, &mut removed);
                self.cursor.x = 0;
            }
            self.wrap_pending = false;
        }
        if width == 2 && self.cursor.x + 1 >= self.cols && self.auto_wrap {
            self.linefeed_into(pen, &mut removed);
            self.cursor.x = 0;
        }
        if self.insert_mode {
            self.insert_chars(width, pen);
        }
        let x = self.cursor.x.min(self.cols - 1);
        let y = self.cursor.y.min(self.rows - 1);
        // Overwriting either half of a wide character must not leave an
        // orphaned partner cell behind.
        self.split_wide_at(x, y, pen);
        let wide = width == 2 && x + 1 < self.cols;
        if wide {
            self.split_wide_at(x + 1, y, pen);
        }
        self.set_cell(
            x,
            y,
            Cell {
                ch,
                combining: '\0',
                fg: pen.fg,
                bg: pen.bg,
                attrs: pen.attrs,
                link: pen.link,
                wide,
                continuation: false,
            },
        );
        if wide {
            self.set_cell(
                x + 1,
                y,
                Cell {
                    ch: ' ',
                    combining: '\0',
                    fg: pen.fg,
                    bg: pen.bg,
                    attrs: pen.attrs,
                    link: pen.link,
                    wide: false,
                    continuation: true,
                },
            );
        }
        self.cursor.x = x + if wide { 2 } else { 1 };
        if self.cursor.x >= self.cols {
            self.cursor.x = self.cols - 1;
            self.wrap_pending = self.auto_wrap;
        }
        removed
    }

    /// Attach a zero-width character to the preceding cell. NFC composition
    /// turns `e` + U+0301 into `é`; marks without a precomposed form are kept
    /// in `Cell::combining` for the renderer.
    fn attach_combining(&mut self, mark: char) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }
        let y = self.cursor.y.min(self.rows - 1);
        let row = &mut self.cells[y];
        let mut x = if self.wrap_pending {
            self.cols - 1
        } else {
            self.cursor.x.saturating_sub(1).min(self.cols - 1)
        };
        if x >= row.cells.len() {
            return;
        }
        if row.cells[x].continuation && x > 0 {
            x -= 1;
        }
        if row.cells[x].ch == ' ' && row.cells[x].combining == '\0' {
            return;
        }
        let base = row.cells[x].ch;
        let mut text = String::new();
        text.push(base);
        if row.cells[x].combining != '\0' {
            text.push(row.cells[x].combining);
        }
        text.push(mark);
        let composed: String = text.nfc().collect();
        let mut chars = composed.chars();
        let Some(first) = chars.next() else {
            return;
        };
        let second = chars.next();
        if chars.next().is_none() {
            row.cells[x].ch = first;
            row.cells[x].combining = second.unwrap_or('\0');
            if !cell_is_plain(&row.cells[x]) {
                row.plain = false;
            }
        }
    }

    /// Blank the partner of a wide character at `(x, y)`. The cell itself is
    /// left alone because the caller is about to overwrite it.
    fn split_wide_at(&mut self, x: usize, y: usize, pen: Pen) {
        if y >= self.rows || x >= self.cols {
            return;
        }
        self.note_written(y, x.saturating_sub(1), (x + 2).min(self.cols));
        let row = &mut self.cells[y];
        if x >= row.cells.len() {
            return;
        }
        if row.cells[x].wide {
            if x + 1 < self.cols {
                *ensure_cell(&mut row.cells, x + 1) = Cell::blank_with(pen);
                if !pen_is_default(pen) {
                    row.plain = false;
                }
            }
        } else if row.cells[x].continuation && x > 0 {
            *ensure_cell(&mut row.cells, x - 1) = Cell::blank_with(pen);
            if !pen_is_default(pen) {
                row.plain = false;
            }
        }
    }

    /// Remove wide/continuation cells that lost their partner after an edit.
    fn normalize_row(&mut self, y: usize, pen: Pen) {
        if y >= self.rows {
            return;
        }
        let row = &mut self.cells[y];
        let len = row.cells.len();
        let mut styled_blank = false;
        let mut x = 0;
        while x < len {
            if row.cells[x].wide {
                if x + 1 < len && row.cells[x + 1].continuation {
                    x += 2;
                } else {
                    row.cells[x] = Cell::blank_with(pen);
                    styled_blank |= !pen_is_default(pen);
                    x += 1;
                }
            } else if row.cells[x].continuation {
                row.cells[x] = Cell::blank_with(pen);
                styled_blank |= !pen_is_default(pen);
                x += 1;
            } else {
                x += 1;
            }
        }
        if styled_blank {
            row.plain = false;
        }
        trim_trailing_blanks(&mut row.cells);
    }

    pub fn insert_chars(&mut self, n: usize, pen: Pen) {
        let y = self.cursor.y;
        if y >= self.rows {
            return;
        }
        let x = self.cursor.x.min(self.cols - 1);
        let n = n.min(self.cols - x);
        self.note_written(y, x, self.cols);
        if x >= self.cells[y].cells.len() {
            if !pen_is_default(pen) {
                self.erase_range(y, x, x + n, pen);
            }
            return;
        }
        self.ensure_full_row(y);
        let count = self.cols - x - n;
        {
            let row = &mut self.cells[y];
            if count > 0 {
                row.cells.copy_within(x..x + count, x + n);
            }
            row.cells[x..x + n].fill(Cell::blank_with(pen));
            if !pen_is_default(pen) {
                row.plain = false;
            }
        }
        self.normalize_row(y, pen);
    }

    pub fn delete_chars(&mut self, n: usize, pen: Pen) {
        let y = self.cursor.y;
        if y >= self.rows {
            return;
        }
        let x = self.cursor.x.min(self.cols - 1);
        let n = n.min(self.cols - x);
        self.note_written(y, x, self.cols);
        if x >= self.cells[y].cells.len() {
            if !pen_is_default(pen) {
                self.erase_range(y, self.cols - n, self.cols, pen);
            }
            return;
        }
        if pen_is_default(pen) {
            let row = &mut self.cells[y];
            let end = (x + n).min(row.cells.len());
            row.cells.drain(x..end);
        } else {
            self.ensure_full_row(y);
            let count = self.cols - x - n;
            let row = &mut self.cells[y];
            if count > 0 {
                row.cells.copy_within(x + n..x + n + count, x);
            }
            row.cells[self.cols - n..].fill(Cell::blank_with(pen));
            row.plain = false;
        }
        self.normalize_row(y, pen);
    }

    pub fn erase_chars(&mut self, n: usize, pen: Pen) {
        let y = self.cursor.y;
        if y >= self.rows {
            return;
        }
        let x = self.cursor.x.min(self.cols - 1);
        let n = n.min(self.cols - x);
        self.erase_range(y, x, x + n, pen);
        self.normalize_row(y, pen);
    }

    pub fn insert_lines(&mut self, n: usize, pen: Pen) {
        if self.cursor.y < self.scroll_top || self.cursor.y > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor.y;
        self.scroll_down(n, pen);
        self.scroll_top = saved_top;
    }

    pub fn delete_lines(&mut self, n: usize, pen: Pen) {
        if self.cursor.y < self.scroll_top || self.cursor.y > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor.y;
        self.scroll_up(n, pen);
        self.scroll_top = saved_top;
    }

    pub fn erase_in_display(&mut self, mode: u16, pen: Pen) {
        match mode {
            0 => {
                let y = self.cursor.y;
                let start = self.cursor.x.min(self.cols - 1);
                self.erase_range(y, start, self.cols, pen);
                for row in y + 1..self.rows {
                    self.clear_row(row, pen);
                }
                for row in y..self.rows {
                    self.normalize_row(row, pen);
                }
            }
            1 => {
                for row in 0..self.cursor.y {
                    self.clear_row(row, pen);
                }
                let end = self.cursor.x.min(self.cols - 1) + 1;
                self.erase_range(self.cursor.y, 0, end, pen);
                for row in 0..=self.cursor.y {
                    self.normalize_row(row, pen);
                }
            }
            2 => {
                for row in 0..self.rows {
                    self.clear_row(row, pen);
                }
            }
            _ => {}
        }
    }

    pub fn erase_in_line(&mut self, mode: u16, pen: Pen) {
        let y = self.cursor.y;
        if y >= self.rows {
            return;
        }
        match mode {
            0 => self.erase_range(y, self.cursor.x, self.cols, pen),
            1 => {
                let end = self.cursor.x.min(self.cols - 1) + 1;
                self.erase_range(y, 0, end, pen);
            }
            2 => self.clear_row(y, pen),
            _ => {}
        }
        self.normalize_row(y, pen);
    }

    pub fn set_scroll_region(&mut self, top: usize, bottom: usize) {
        if top < bottom && bottom < self.rows {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
            self.cursor.x = 0;
            self.cursor.y = if self.origin_mode { top } else { 0 };
            self.wrap_pending = false;
        }
    }

    pub fn reset_scroll_region(&mut self) {
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
    }

    pub fn save_cursor(&mut self) {
        self.saved_cursor = self.cursor;
    }

    pub fn restore_cursor(&mut self) {
        self.cursor.x = self.saved_cursor.x.min(self.cols - 1);
        self.cursor.y = self.saved_cursor.y.min(self.rows - 1);
        self.wrap_pending = false;
    }

    pub fn fill(&mut self, ch: char, pen: Pen) {
        let cell = Cell {
            ch,
            combining: '\0',
            fg: pen.fg,
            bg: pen.bg,
            attrs: pen.attrs,
            link: pen.link,
            wide: false,
            continuation: false,
        };
        let plain = cell_is_plain(&cell);
        for row in &mut self.cells {
            row.cells.clear();
            row.cells.resize(self.cols, cell);
            row.plain = plain;
        }
        self.cursor = Cursor::default();
        self.wrap_pending = false;
    }
}

fn default_tabs(cols: usize) -> Vec<bool> {
    let mut tabs = vec![false; cols];
    let mut x = 8;
    while x < cols {
        tabs[x] = true;
        x += 8;
    }
    tabs
}
