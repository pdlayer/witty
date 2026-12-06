//! The VT state machine: grid, scrollback, modes and escape sequence handling.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use base64::Engine as _;
use vte::{Params, Perform};

use crate::color::{Color, Palette, parse_color};
use crate::grid::{BLANK, Cell, Grid, GridRow, Pen, RowRef, UnderlineStyle};
use crate::image::{Graphics, Placement, Screen};
use crate::kitty;
use crate::sixel;

/// The device control string currently being collected.
enum DcsState {
    None,
    /// A Sixel payload, up to `MAX_DCS_BYTES`.
    Sixel(Vec<u8>),
    /// A DCS this terminal does not implement.
    Ignore,
}

/// Largest Sixel payload accepted, so a runaway client cannot exhaust memory.
const MAX_DCS_BYTES: usize = 16 * 1024 * 1024;

/// Most distinct OSC 8 targets kept. Beyond this new links are dropped
/// instead of letting a program that prints unique URIs grow memory without
/// bound.
const MAX_HYPERLINKS: usize = 64 * 1024;
/// Longest OSC 8 target kept. A longer one is treated as no link.
const MAX_HYPERLINK_BYTES: usize = 2048;
/// Total bytes of OSC 8 targets kept, so a long session cannot grow the table
/// without bound even though individual targets are short.
const MAX_HYPERLINK_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// Kitty keyboard protocol flags this terminal implements: disambiguate,
/// event types, all keys as escape codes and associated text.
const KEYBOARD_FLAGS: u16 = 1 | 2 | 8 | 16;
/// Deepest keyboard flag stack kept per screen.
const MAX_KEYBOARD_STACK: usize = 32;
/// Most OSC 133 prompt marks kept.
const MAX_PROMPT_MARKS: usize = 4096;

/// A prompt or command-output start reported by OSC 133, in absolute rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptMark {
    pub row: i64,
    /// True for the start of a command's output, false for a prompt.
    pub command: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseMode {
    Off,
    Click,
    Drag,
    Motion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseEncoding {
    X10,
    Sgr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorStyle {
    Block,
    Beam,
    Underline,
}

#[derive(Clone, Debug)]
pub struct Modes {
    pub cursor_visible: bool,
    pub cursor_blink: bool,
    pub bracketed_paste: bool,
    pub application_cursor: bool,
    pub mouse_mode: MouseMode,
    pub mouse_encoding: MouseEncoding,
    pub cursor_style: CursorStyle,
    /// The application is drawing a frame and does not want it shown before
    /// it sends the end marker (`CSI ? 2026 l`).
    pub sync_output: bool,
    /// The wheel is translated to arrow keys on the alternate screen, as in
    /// foot and xterm. Applications can turn this off with `CSI ? 1007 l`.
    pub alternate_scroll: bool,
}

impl Default for Modes {
    fn default() -> Self {
        Self {
            cursor_visible: true,
            cursor_blink: true,
            bracketed_paste: false,
            application_cursor: false,
            mouse_mode: MouseMode::Off,
            mouse_encoding: MouseEncoding::X10,
            cursor_style: CursorStyle::Block,
            sync_output: false,
            alternate_scroll: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Charset {
    Ascii,
    LineDrawing,
}

/// A scrollback row. Plain default-styled ASCII is stored as bytes; anything
/// with colors, attributes or wide characters keeps its cells.
enum HistoryRow {
    Plain(Vec<u8>),
    Cells(Vec<Cell>),
}

impl HistoryRow {
    fn as_ref(&self) -> RowRef<'_> {
        match self {
            HistoryRow::Plain(bytes) => RowRef::Plain(bytes),
            HistoryRow::Cells(cells) => RowRef::Cells(cells),
        }
    }
}

/// Length of the row after dropping trailing default blanks.
fn used_len(row: &[Cell]) -> usize {
    let mut end = row.len();
    while end > 0 && row[end - 1] == BLANK {
        end -= 1;
    }
    end
}

/// The `id=` value of an OSC 8 parameter field, if any.
fn link_id(params: &[u8]) -> &[u8] {
    params
        .split(|&byte| byte == b':')
        .find_map(|part| part.strip_prefix(b"id="))
        .unwrap_or(b"")
}

/// The local path of a `file://host/path` URI.
fn parse_file_uri(uri: &[u8]) -> Option<String> {
    let rest = uri.strip_prefix(b"file://")?;
    let path = match rest.iter().position(|&byte| byte == b'/') {
        Some(index) => &rest[index..],
        None => b"/",
    };
    Some(String::from_utf8_lossy(path).into_owned())
}

/// All terminal state except the parser itself.
pub struct TerminalState {
    pub main: Grid,
    pub alt: Grid,
    pub alt_active: bool,
    scrollback: VecDeque<HistoryRow>,
    pub scrollback_limit: usize,
    pub scroll_offset: usize,
    pub modes: Modes,
    pub palette: Palette,
    pub title: String,
    pub pen: Pen,
    /// OSC 8 targets, indexed by cell link id minus one. Shared with the key
    /// map so a target is stored once.
    hyperlinks: Vec<Arc<str>>,
    /// `(id parameter, target)` to link id, so two spans with the same URL
    /// but different `id` parameters stay separate.
    hyperlink_ids: HashMap<(Arc<str>, Arc<str>), u32>,
    hyperlink_bytes: usize,
    /// OSC 133 prompt and command-output rows.
    marks: Vec<PromptMark>,
    /// OSC 7 working directory.
    cwd: Option<String>,
    /// Kitty keyboard flag stacks, one for the main and one for the
    /// alternate screen.
    keyboard: [Vec<u16>; 2],
    pub responses: Vec<Vec<u8>>,
    pub bell: bool,
    /// Reused buffer for rows a newline scrolls out of the screen.
    scrolled_rows: Vec<GridRow>,
    pub dirty: bool,
    pub clipboard: Option<String>,
    /// Counts the times the client placed the cursor explicitly (CUP/HVP and
    /// VPA), as opposed to the cursor advancing on its own while text is
    /// printed. A trail waits for such a placement to settle before it
    /// starts, but keeps following the cursor in between.
    pub cursor_positioned: u64,
    charsets: [Charset; 4],
    active_charset: usize,
    last_printed: Option<char>,
    /// Printable ASCII waiting to be written in one batch.
    pending: String,
    /// Scratch buffer for CSIs with more parameters than fit on the stack.
    csi_values: Vec<u16>,
    /// Images placed by Sixel or the Kitty graphics protocol.
    pub graphics: Graphics,
    /// The font's cell size in pixels, needed to lay images out on the grid.
    cell_size: [u32; 2],
    /// The DCS string being collected, if any.
    dcs: DcsState,
}

impl TerminalState {
    pub fn new(cols: usize, rows: usize, scrollback_limit: usize) -> Self {
        Self {
            main: Grid::new(cols, rows),
            alt: Grid::new(cols, rows),
            alt_active: false,
            scrollback: VecDeque::new(),
            scrollback_limit,
            scroll_offset: 0,
            modes: Modes::default(),
            palette: Palette::default(),
            title: String::new(),
            pen: Pen::default(),
            hyperlinks: Vec::new(),
            hyperlink_ids: HashMap::new(),
            hyperlink_bytes: 0,
            marks: Vec::new(),
            cwd: None,
            keyboard: [Vec::new(), Vec::new()],
            responses: Vec::new(),
            bell: false,
            scrolled_rows: Vec::new(),
            dirty: true,
            clipboard: None,
            cursor_positioned: 0,
            charsets: [Charset::Ascii; 4],
            active_charset: 0,
            last_printed: None,
            pending: String::new(),
            csi_values: Vec::new(),
            graphics: Graphics::default(),
            cell_size: [8, 16],
            dcs: DcsState::None,
        }
    }

    /// Move the cursor to a one-based row and column (CUP/HVP).
    pub(crate) fn cursor_address(&mut self, row: u16, col: u16) {
        self.cursor_positioned += 1;
        let grid = self.grid_mut();
        grid.move_to(col.max(1) as usize - 1, row.max(1) as usize - 1);
        self.dirty = true;
    }

    pub fn active_grid(&self) -> &Grid {
        if self.alt_active {
            &self.alt
        } else {
            &self.main
        }
    }

    pub fn active_grid_mut(&mut self) -> &mut Grid {
        if self.alt_active {
            &mut self.alt
        } else {
            &mut self.main
        }
    }

    fn grid(&self) -> &Grid {
        self.active_grid()
    }

    fn grid_mut(&mut self) -> &mut Grid {
        self.active_grid_mut()
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.main.resize(cols, rows);
        self.alt.resize(cols, rows);
        self.scroll_offset = 0;
        self.dirty = true;
    }

    pub fn scroll_up_view(&mut self, n: usize) {
        // The alternate screen has no scrollback; letting the offset grow
        // there leaves the main screen scrolled up once the TUI exits.
        if self.alt_active {
            return;
        }
        self.scroll_offset = (self.scroll_offset + n).min(self.scrollback.len());
    }

    pub fn scroll_down_view(&mut self, n: usize) {
        if self.alt_active {
            return;
        }
        self.scroll_offset = self.scroll_offset.saturating_sub(n);
    }

    pub fn reset_scroll(&mut self) {
        self.scroll_offset = 0;
    }

    /// Update the scrollback capacity, trimming oldest rows if the new limit is
    /// smaller than the current history length.
    pub fn set_scrollback_limit(&mut self, limit: usize) {
        self.scrollback_limit = limit;
        let trimmed = self.scrollback.len().saturating_sub(limit);
        if trimmed == 0 {
            return;
        }
        for _ in 0..trimmed {
            self.graphics.trim_history();
            if let Some(HistoryRow::Cells(old_cells)) = self.scrollback.pop_front() {
                self.main.recycle_row(GridRow {
                    cells: old_cells,
                    plain: false,
                });
            }
        }
        let trimmed_i64 = trimmed as i64;
        self.marks.retain(|mark| mark.row >= trimmed_i64);
        for mark in &mut self.marks {
            mark.row -= trimmed_i64;
        }
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
        self.dirty = true;
    }

    /// Number of rows currently held in scrollback.
    pub fn history_len(&self) -> usize {
        self.scrollback.len()
    }

    /// First history row shown at the top of the screen.
    pub fn visible_start(&self) -> usize {
        if self.alt_active {
            0
        } else {
            self.scrollback.len().saturating_sub(self.scroll_offset)
        }
    }

    /// Look up a row by its absolute history index (scrollback followed by the screen).
    pub fn history_row(&self, index: usize) -> Option<RowRef<'_>> {
        let grid = self.active_grid();
        if self.alt_active {
            return (index < grid.rows).then(|| RowRef::Cells(grid.row(index)));
        }
        if index < self.scrollback.len() {
            self.scrollback.get(index).map(HistoryRow::as_ref)
        } else {
            let gy = index - self.scrollback.len();
            (gy < grid.rows).then(|| RowRef::Cells(grid.row(gy)))
        }
    }

    /// The row currently visible at screen line `y`, accounting for scrollback.
    pub fn visible_row(&self, y: usize) -> RowRef<'_> {
        let grid = self.active_grid();
        if y >= grid.rows {
            return RowRef::Plain(&[]);
        }
        if self.alt_active || self.scroll_offset == 0 {
            return RowRef::Cells(grid.row(y));
        }
        self.history_row(self.visible_start() + y)
            .unwrap_or(RowRef::Plain(&[]))
    }

    pub fn cursor_position(&self) -> Option<(usize, usize)> {
        if self.alt_active || self.scroll_offset == 0 {
            let grid = self.active_grid();
            Some((grid.cursor.x, grid.cursor.y))
        } else {
            None
        }
    }

    /// Tell the terminal how large a cell is, so Sixel images can be sized in
    /// cells and the cursor can move past them.
    pub fn set_cell_size(&mut self, width: u32, height: u32) {
        self.cell_size = [width.max(1), height.max(1)];
    }

    pub fn cell_size(&self) -> [u32; 2] {
        self.cell_size
    }

    /// The absolute row of the screen's first line.
    fn screen_base(&self) -> usize {
        if self.alt_active {
            0
        } else {
            self.history_len()
        }
    }

    /// The cursor's row as an absolute history row.
    fn absolute_row(&self) -> usize {
        self.screen_base() + self.active_grid().cursor.y
    }

    fn screen(&self) -> Screen {
        if self.alt_active {
            Screen::Alt
        } else {
            Screen::Main
        }
    }

    /// Handle a Kitty graphics APC payload.
    fn handle_apc(&mut self, payload: &[u8]) {
        self.flush_pending();
        let cursor = self.active_grid().cursor;
        let screen = self.screen();
        let absolute_row = self.absolute_row();
        let cell = (self.cell_size[0], self.cell_size[1]);
        let grid = (self.active_grid().cols, self.active_grid().rows);
        let mut ctx = kitty::Context {
            graphics: &mut self.graphics,
            responses: &mut self.responses,
            screen,
            cursor: (cursor.x, cursor.y),
            absolute_row,
            cell,
            grid,
        };
        let outcome = kitty::handle(payload, &mut ctx);
        if let Some(outcome) = outcome
            && outcome.move_cursor
        {
            // The image starts on the cursor's row, so only the rows below it
            // have to be cleared.
            self.make_room(outcome.rows);
            self.advance_cursor(outcome.cols, outcome.rows.saturating_sub(1), false);
        }
        self.dirty = true;
    }

    /// Drop the images that text written since the last call covered.
    ///
    /// Sixel images live in the cells they were drawn over, as in foot and
    /// xterm, so a program clears a preview by writing spaces over it.
    fn flush_written(&mut self) {
        let written = self.grid_mut().take_written();
        if written.is_empty() {
            return;
        }
        let screen = self.screen();
        let base = self.screen_base();
        self.graphics.clear_written(screen, base, &written);
    }

    /// Decode and place a Sixel image at the cursor.
    fn place_sixel(&mut self, payload: &[u8]) {
        // Cells written before this image belong to the previous content. Drop
        // the images they covered now, so a client that erases a preview and
        // draws the next one in the same burst does not lose the new image.
        self.flush_written();
        let Some(image) = sixel::decode(payload, &self.palette) else {
            return;
        };
        let [cell_width, cell_height] = self.cell_size;
        let cols = (image.width as usize).div_ceil(cell_width as usize);
        let rows = (image.height as usize).div_ceil(cell_height as usize);
        let id = self.graphics.new_id();
        self.graphics.insert_image(id, image);
        // Make room first: the image stays anchored to the cursor's line, so
        // scrolling moves both up together.
        self.make_room(rows);
        let cursor = self.active_grid().cursor;
        let placement = Placement {
            image: id,
            placement: 0,
            screen: self.screen(),
            row: self.absolute_row() as i64,
            col: cursor.x,
            cols,
            rows,
            x_offset: 0,
            y_offset: 0,
            z: 0,
            source: [0, 0, 0, 0],
            exact: true,
            attached: true,
        };
        self.graphics.add_placement(placement);
        // Later writes in this chunk must be able to erase this image.
        self.grid_mut().set_track_written(true);
        // Sixel leaves the cursor at the start of the line below the image.
        self.advance_cursor(0, rows, true);
        self.dirty = true;
    }

    /// Scroll the main screen up so `rows` more rows fit below the cursor.
    ///
    /// The cursor keeps its line: scrolling moves the content up, so the
    /// cursor row moves up with it. Returns how many rows were scrolled.
    fn make_room(&mut self, rows: usize) -> usize {
        if self.alt_active || self.scroll_offset != 0 {
            return 0;
        }
        let grid = self.active_grid();
        let need = (grid.cursor.y + rows).saturating_sub(grid.rows);
        if need == 0 || rows > grid.rows {
            return 0;
        }
        let pen = self.pen;
        let removed = self.grid_mut().scroll_up(need, pen);
        self.push_scrollback(removed);
        let grid = self.grid_mut();
        grid.cursor.y = grid.cursor.y.saturating_sub(need);
        need
    }

    /// Move the cursor down `rows` and right `cols`, scrolling at the bottom.
    fn advance_cursor(&mut self, cols: usize, rows: usize, reset_col: bool) {
        if reset_col {
            self.grid_mut().cursor.x = 0;
        }
        for _ in 0..rows {
            self.linefeed();
        }
        let grid = self.grid_mut();
        grid.cursor.x = (grid.cursor.x + cols).min(grid.cols.saturating_sub(1));
        grid.wrap_pending = false;
    }

    pub fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
    }

    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell)
    }

    /// Line feed on the active grid, with no allocation when it scrolls.
    #[inline]
    fn linefeed(&mut self) {
        let pen = self.pen;
        let mut rows = std::mem::take(&mut self.scrolled_rows);
        self.grid_mut().linefeed_into(pen, &mut rows);
        if !rows.is_empty() {
            self.push_scrollback_rows(&mut rows);
        }
        self.scrolled_rows = rows;
    }

    fn push_scrollback(&mut self, mut rows: Vec<GridRow>) {
        self.push_scrollback_rows(&mut rows);
    }

    /// Move `rows` into the scrollback, leaving the buffer empty for reuse.
    fn push_scrollback_rows(&mut self, rows: &mut Vec<GridRow>) {
        if rows.is_empty() {
            return;
        }
        // The alternate screen has no scrollback; recycle those rows instead
        // of leaking alternate-screen contents into history.
        if self.alt_active || self.scrollback_limit == 0 {
            for row in rows.drain(..) {
                self.grid_mut().recycle_row(row);
            }
            self.scroll_offset = 0;
            return;
        }
        let pushed = rows.len();
        for row in rows.drain(..) {
            self.push_history_row(row);
        }
        if self.scroll_offset > 0 {
            self.scroll_offset = (self.scroll_offset + pushed).min(self.scrollback.len());
        }
    }

    fn push_history_row(&mut self, row: GridRow) {
        let old = if self.scrollback.len() >= self.scrollback_limit {
            self.graphics.trim_history();
            self.trim_marks();
            self.scrollback.pop_front()
        } else {
            None
        };
        let GridRow { cells, plain } = row;
        let end = used_len(&cells);
        if plain {
            let mut bytes = match old {
                Some(HistoryRow::Plain(mut buf)) => {
                    buf.clear();
                    buf
                }
                Some(HistoryRow::Cells(cells)) => {
                    self.main.recycle_row(GridRow {
                        cells,
                        plain: false,
                    });
                    Vec::with_capacity(end)
                }
                None => Vec::with_capacity(end),
            };
            bytes.extend(cells[..end].iter().map(|cell| cell.ch as u8));
            self.main.recycle_row(GridRow { cells, plain: true });
            self.scrollback.push_back(HistoryRow::Plain(bytes));
        } else {
            let mut cells = cells;
            cells.truncate(end);
            if let Some(HistoryRow::Cells(old_cells)) = old {
                self.main.recycle_row(GridRow {
                    cells: old_cells,
                    plain: false,
                });
            }
            self.scrollback.push_back(HistoryRow::Cells(cells));
        }
    }

    fn enter_alt(&mut self, save_cursor: bool) {
        if !self.alt_active {
            // Writes made so far belong to the main screen.
            self.flush_written();
            if save_cursor {
                self.main.saved_cursor = self.main.cursor;
            }
            self.alt.reset();
            // The alternate screen starts empty, so its images and keyboard
            // protocol stack go with it.
            self.graphics.retain_placements(|p| p.screen != Screen::Alt);
            self.keyboard[1].clear();
            self.alt_active = true;
            self.scroll_offset = 0;
            self.dirty = true;
        }
    }

    fn exit_alt(&mut self, restore_cursor: bool) {
        if self.alt_active {
            // Writes made so far belong to the alternate screen.
            self.flush_written();
            self.alt_active = false;
            self.graphics.retain_placements(|p| p.screen != Screen::Alt);
            if restore_cursor {
                self.main.cursor = self.main.saved_cursor;
            }
            self.scroll_offset = 0;
            self.dirty = true;
        }
    }

    /// Leave the alternate screen after the foreground program died without
    /// restoring it, for example when a TUI was killed or crashed.
    ///
    /// The shell has already taken the terminal back, so its next prompt
    /// belongs on the main screen. Input modes the dead program may have
    /// left enabled are reset too; a live shell enables what it needs.
    pub fn leave_alt_after_foreground_exit(&mut self) {
        if !self.alt_active {
            return;
        }
        self.flush_written();
        self.alt_active = false;
        self.graphics.retain_placements(|p| p.screen != Screen::Alt);
        self.scroll_offset = 0;
        self.modes.mouse_mode = MouseMode::Off;
        self.modes.mouse_encoding = MouseEncoding::X10;
        self.modes.application_cursor = false;
        self.modes.bracketed_paste = false;
        self.modes.cursor_visible = true;
        self.keyboard[1].clear();
        self.dirty = true;
    }

    fn reset(&mut self) {
        self.main.reset();
        self.alt.reset();
        self.alt_active = false;
        self.scrollback.clear();
        self.scroll_offset = 0;
        self.modes = Modes::default();
        self.palette = Palette::default();
        self.clipboard = None;
        self.pen = Pen::default();
        self.hyperlinks.clear();
        self.hyperlink_ids.clear();
        self.hyperlink_bytes = 0;
        self.marks.clear();
        self.cwd = None;
        self.keyboard = [Vec::new(), Vec::new()];
        self.charsets = [Charset::Ascii; 4];
        self.active_charset = 0;
        self.last_printed = None;
        self.pending.clear();
        self.title.clear();
        self.responses.clear();
        self.graphics.clear();
        self.bell = false;
        self.dirty = true;
    }

    fn soft_reset(&mut self) {
        self.pen = Pen::default();
        self.modes.cursor_visible = true;
        self.modes.cursor_blink = true;
        self.modes.bracketed_paste = false;
        self.modes.application_cursor = false;
        self.modes.mouse_mode = MouseMode::Off;
        self.modes.mouse_encoding = MouseEncoding::X10;
        self.modes.cursor_style = CursorStyle::Block;
        // DECSTR applies to whichever screen is active; it must not drop the
        // user out of the alternate screen.
        let grid = self.grid_mut();
        grid.origin_mode = false;
        grid.auto_wrap = true;
        grid.insert_mode = false;
        grid.reset_scroll_region();
        grid.move_to(0, 0);
        self.dirty = true;
    }

    /// Write buffered ASCII to the grid and update the derived state.
    fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        // A cursor move between every character is common in full-screen
        // programs; writing that one byte directly skips the run machinery.
        if self.pending.len() == 1 {
            let byte = self.pending.as_bytes()[0];
            self.pending.clear();
            let pen = self.pen;
            let mut removed = Vec::new();
            self.grid_mut().put_ascii(byte, pen, &mut removed);
            self.push_scrollback(removed);
            self.last_printed = Some(byte as char);
            self.dirty = true;
            return;
        }
        let mut text = std::mem::take(&mut self.pending);
        let pen = self.pen;
        let removed = self.grid_mut().put_ascii_str(text.as_bytes(), pen);
        self.push_scrollback(removed);
        self.last_printed = text.chars().next_back();
        self.dirty = true;
        // Keep the allocation for the next batch.
        text.clear();
        self.pending = text;
    }

    /// Handle text the parser would see in the ground state, up to (not
    /// including) the next escape. Mirrors `vte`'s ground handling exactly,
    /// except that runs of printable ASCII are written as a whole.
    ///
    /// Returns the number of bytes consumed. Fewer than `text.len()` means a
    /// UTF-8 sequence is cut off by the end of the chunk; the caller hands
    /// the rest to the parser. `before_escape` says an escape follows `text`.
    pub(crate) fn ground_text(&mut self, text: &[u8], before_escape: bool) -> usize {
        let mut i = 0;
        while i < text.len() {
            match std::str::from_utf8(&text[i..]) {
                Ok(valid) => {
                    self.ground_str(valid);
                    return text.len();
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    // SAFETY: `from_utf8` validated these bytes.
                    let prefix = unsafe { std::str::from_utf8_unchecked(&text[i..i + valid]) };
                    self.ground_str(prefix);
                    i += valid;
                    match error.error_len() {
                        Some(len) => {
                            if len == 1 && text[i] <= 0x9f {
                                self.execute(text[i]);
                            } else {
                                self.print('\u{fffd}');
                            }
                            i += len;
                        }
                        None if before_escape => {
                            self.print('\u{fffd}');
                            return text.len();
                        }
                        None => return i,
                    }
                }
            }
        }
        i
    }

    fn ground_str(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let run = printable_ascii_len(&bytes[i..]);
            if run > 0 {
                self.print_ascii_run(&bytes[i..i + run]);
                i += run;
                continue;
            }
            // SAFETY: `i` is on a char boundary: runs and chars advance by
            // whole characters.
            let c = unsafe { text.get_unchecked(i..) }
                .chars()
                .next()
                .unwrap_or('\0');
            match c {
                '\x00'..='\x1f' | '\u{80}'..='\u{9f}' => self.execute(c as u8),
                _ => self.print(c),
            }
            i += c.len_utf8();
        }
    }

    /// Same as printing every byte of `run` (printable ASCII) in turn.
    fn print_ascii_run(&mut self, run: &[u8]) {
        if self.charsets[self.active_charset.min(3)] != Charset::Ascii {
            for &byte in run {
                self.print(byte as char);
            }
            return;
        }
        // SAFETY: the run is printable ASCII.
        self.pending
            .push_str(unsafe { std::str::from_utf8_unchecked(run) });
        if self.pending.len() >= 8192 {
            self.flush_pending();
        }
    }

    fn translate(&self, c: char) -> char {
        if self.charsets[self.active_charset.min(3)] == Charset::LineDrawing {
            line_drawing(c)
        } else {
            c
        }
    }

    fn sgr(&mut self, values: &[u16]) {
        if values.is_empty() {
            self.pen = Pen::default();
            return;
        }
        let mut i = 0;
        while i < values.len() {
            let n = values[i];
            match n {
                0 => self.pen = Pen::default(),
                1 => self.pen.attrs.bold = true,
                2 => self.pen.attrs.dim = true,
                3 => self.pen.attrs.italic = true,
                4 => self.pen.attrs.underline = UnderlineStyle::Single,
                5 | 6 => self.pen.attrs.blink = true,
                7 => self.pen.attrs.reverse = true,
                8 => self.pen.attrs.hidden = true,
                9 => self.pen.attrs.strikethrough = true,
                21 => self.pen.attrs.underline = UnderlineStyle::Double,
                22 => {
                    self.pen.attrs.bold = false;
                    self.pen.attrs.dim = false;
                }
                23 => self.pen.attrs.italic = false,
                24 => self.pen.attrs.underline = UnderlineStyle::None,
                25 => self.pen.attrs.blink = false,
                27 => self.pen.attrs.reverse = false,
                28 => self.pen.attrs.hidden = false,
                29 => self.pen.attrs.strikethrough = false,
                30..=37 => self.pen.fg = Color::Indexed((n - 30) as u8),
                38 => {
                    if let Some((color, consumed)) = parse_extended_color(values, i) {
                        self.pen.fg = color;
                        i += consumed;
                    }
                }
                39 => self.pen.fg = Color::Default,
                40..=47 => self.pen.bg = Color::Indexed((n - 40) as u8),
                48 => {
                    if let Some((color, consumed)) = parse_extended_color(values, i) {
                        self.pen.bg = color;
                        i += consumed;
                    }
                }
                49 => self.pen.bg = Color::Default,
                59 => self.pen.attrs.underline_color = Color::Default,
                90..=97 => self.pen.fg = Color::Indexed((n - 90 + 8) as u8),
                100..=107 => self.pen.bg = Color::Indexed((n - 100 + 8) as u8),
                _ => {}
            }
            i += 1;
        }
    }

    /// SGR with sub-parameter awareness. `CSI 4:3 m` is a curly underline,
    /// not italic plus underline, and `CSI 38:2::r:g:b m` carries an optional
    /// colour-space id.
    fn sgr_params(&mut self, params: &Params) {
        // Dense coloured output emits one SGR sequence per cell, so collecting
        // the parameter groups into a `Vec` here is a hot allocation. Keep the
        // common case (a handful of parameters) on the stack and fall back to
        // the heap only for unusually long sequences.
        const INLINE_GROUPS: usize = 16;
        let mut inline: [&[u16]; INLINE_GROUPS] = [&[]; INLINE_GROUPS];
        let mut overflow: Vec<&[u16]> = Vec::new();
        let mut count = 0usize;
        for group in params.iter() {
            if count < INLINE_GROUPS {
                inline[count] = group;
            } else {
                overflow.push(group);
            }
            count += 1;
        }
        let heap;
        let groups: &[&[u16]] = if overflow.is_empty() {
            &inline[..count]
        } else {
            let mut all = Vec::with_capacity(count);
            all.extend_from_slice(&inline[..INLINE_GROUPS]);
            all.extend(overflow);
            heap = all;
            &heap
        };

        if groups.is_empty() || groups.iter().all(|group| group.is_empty()) {
            self.pen = Pen::default();
            return;
        }
        let mut i = 0;
        while i < groups.len() {
            let group = groups[i];
            if group.is_empty() {
                self.pen = Pen::default();
                i += 1;
                continue;
            }
            match group[0] {
                4 if group.len() > 1 => {
                    self.pen.attrs.underline = match group[1] {
                        1 => UnderlineStyle::Single,
                        2 => UnderlineStyle::Double,
                        3 => UnderlineStyle::Curly,
                        4 => UnderlineStyle::Dotted,
                        5 => UnderlineStyle::Dashed,
                        _ => UnderlineStyle::None,
                    };
                }
                21 if group.len() == 1 => {
                    self.pen.attrs.underline = UnderlineStyle::Double;
                }
                38 | 48 | 58 if group.len() > 1 => {
                    let color = match group[1] {
                        5 => group.get(2).map(|&n| Color::Indexed(n as u8)),
                        2 => {
                            let (r, g, b) = if group.len() >= 6 {
                                (group[3], group[4], group[5])
                            } else {
                                (group[2], group[3], group[4])
                            };
                            Some(Color::Rgb(r as u8, g as u8, b as u8))
                        }
                        _ => None,
                    };
                    if let Some(color) = color {
                        match group[0] {
                            38 => self.pen.fg = color,
                            48 => self.pen.bg = color,
                            _ => self.pen.attrs.underline_color = color,
                        }
                    }
                }
                38 | 48 | 58 => {
                    // Semicolon form: `38;5;n` or `38;2;r;g;b`. Consume the
                    // following groups so their values are not read as SGR.
                    // Flatten into a small stack buffer: the longest supported
                    // form has six values.
                    let mut flat = [0u16; 8];
                    let mut flat_len = 0usize;
                    'flatten: for next in &groups[i..] {
                        for &value in *next {
                            if flat_len == flat.len() {
                                break 'flatten;
                            }
                            flat[flat_len] = value;
                            flat_len += 1;
                        }
                    }
                    if let Some((color, consumed)) = parse_extended_color(&flat[..flat_len], 0) {
                        match group[0] {
                            38 => self.pen.fg = color,
                            48 => self.pen.bg = color,
                            _ => self.pen.attrs.underline_color = color,
                        }
                        let mut remaining = consumed;
                        i += 1;
                        while i < groups.len() && remaining > 0 {
                            remaining = remaining.saturating_sub(groups[i].len());
                            i += 1;
                        }
                        continue;
                    }
                }
                n => self.sgr(&[n]),
            }
            i += 1;
        }
    }

    /// The DECRQM answer for a private mode: 1 set, 2 reset, 0 unknown.
    fn private_mode_state(&self, mode: u16) -> u8 {
        let grid = self.active_grid();
        let set = match mode {
            1 => self.modes.application_cursor,
            6 => grid.origin_mode,
            7 => grid.auto_wrap,
            9 | 1000 => self.modes.mouse_mode != MouseMode::Off,
            12 => self.modes.cursor_blink,
            25 => self.modes.cursor_visible,
            47 | 1047 | 1049 => self.alt_active,
            1002 => matches!(self.modes.mouse_mode, MouseMode::Drag | MouseMode::Motion),
            1003 => self.modes.mouse_mode == MouseMode::Motion,
            1006 => self.modes.mouse_encoding == MouseEncoding::Sgr,
            1007 => self.modes.alternate_scroll,
            2004 => self.modes.bracketed_paste,
            2026 => self.modes.sync_output,
            _ => return 0,
        };
        if set { 1 } else { 2 }
    }

    fn set_mode(&mut self, mode: u16, enable: bool, private: bool) {
        if private {
            match mode {
                1 => self.modes.application_cursor = enable,
                6 => {
                    let grid = self.grid_mut();
                    grid.origin_mode = enable;
                    grid.move_to(0, 0);
                }
                7 => self.grid_mut().auto_wrap = enable,
                12 => self.modes.cursor_blink = enable,
                25 => self.modes.cursor_visible = enable,
                47 | 1047 => {
                    if enable {
                        self.enter_alt(false);
                    } else {
                        self.exit_alt(false);
                    }
                }
                1049 => {
                    if enable {
                        self.enter_alt(true);
                    } else {
                        self.exit_alt(true);
                    }
                }
                1048 => {
                    if enable {
                        self.grid_mut().save_cursor();
                    } else {
                        self.grid_mut().restore_cursor();
                    }
                }
                9 | 1000 => {
                    self.modes.mouse_mode = if enable {
                        MouseMode::Click
                    } else {
                        MouseMode::Off
                    }
                }
                1002 => {
                    self.modes.mouse_mode = if enable {
                        MouseMode::Drag
                    } else {
                        MouseMode::Off
                    }
                }
                1003 => {
                    self.modes.mouse_mode = if enable {
                        MouseMode::Motion
                    } else {
                        MouseMode::Off
                    }
                }
                1006 => {
                    self.modes.mouse_encoding = if enable {
                        MouseEncoding::Sgr
                    } else {
                        MouseEncoding::X10
                    }
                }
                1007 => self.modes.alternate_scroll = enable,
                2004 => self.modes.bracketed_paste = enable,
                2026 => self.modes.sync_output = enable,
                _ => {}
            }
        } else if mode == 4 {
            self.grid_mut().insert_mode = enable;
        }
    }

    fn set_cursor_style(&mut self, style: u16) {
        match style {
            0 | 1 => {
                self.modes.cursor_style = CursorStyle::Block;
                self.modes.cursor_blink = true;
            }
            2 => {
                self.modes.cursor_style = CursorStyle::Block;
                self.modes.cursor_blink = false;
            }
            3 => {
                self.modes.cursor_style = CursorStyle::Underline;
                self.modes.cursor_blink = true;
            }
            4 => {
                self.modes.cursor_style = CursorStyle::Underline;
                self.modes.cursor_blink = false;
            }
            5 => {
                self.modes.cursor_style = CursorStyle::Beam;
                self.modes.cursor_blink = true;
            }
            6 => {
                self.modes.cursor_style = CursorStyle::Beam;
                self.modes.cursor_blink = false;
            }
            _ => {}
        }
    }

    /// Collect the parameters and dispatch, without a heap allocation for
    /// the common short parameter lists.
    fn handle_csi_flat(&mut self, params: &Params, intermediates: &[u8], action: char) {
        let mut stack = [0u16; 8];
        let mut len = 0;
        let mut overflow = false;
        'params: for sub in params.iter() {
            for &value in sub {
                if len == stack.len() {
                    overflow = true;
                    break 'params;
                }
                stack[len] = value;
                len += 1;
            }
        }
        if overflow {
            self.csi_values.clear();
            for sub in params.iter() {
                self.csi_values.extend_from_slice(sub);
            }
            let values = std::mem::take(&mut self.csi_values);
            self.handle_csi(&values, intermediates, action);
            self.csi_values = values;
        } else {
            self.handle_csi(&stack[..len], intermediates, action);
        }
    }

    fn handle_csi(&mut self, values: &[u16], intermediates: &[u8], action: char) {
        let private = intermediates.first() == Some(&b'?');
        let first = values.first().copied().unwrap_or(0);
        let count = |idx: usize| -> usize {
            values.get(idx).copied().filter(|&v| v != 0).unwrap_or(1) as usize
        };

        match action {
            '@' => {
                let n = count(0);
                let pen = self.pen;
                self.grid_mut().insert_chars(n, pen);
            }
            'A' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.y = grid.cursor.y.saturating_sub(n);
                grid.wrap_pending = false;
            }
            'B' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.y = (grid.cursor.y + n).min(grid.rows - 1);
                grid.wrap_pending = false;
            }
            'C' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.x = (grid.cursor.x + n).min(grid.cols - 1);
                grid.wrap_pending = false;
            }
            'D' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.x = grid.cursor.x.saturating_sub(n);
                grid.wrap_pending = false;
            }
            'E' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.y = (grid.cursor.y + n).min(grid.rows - 1);
                grid.cursor.x = 0;
                grid.wrap_pending = false;
            }
            'F' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.y = grid.cursor.y.saturating_sub(n);
                grid.cursor.x = 0;
                grid.wrap_pending = false;
            }
            'G' | '`' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.x = (n - 1).min(grid.cols - 1);
                grid.wrap_pending = false;
            }
            'H' | 'f' => {
                let row = values.first().copied().unwrap_or(1).max(1) as usize - 1;
                let col = values.get(1).copied().unwrap_or(1).max(1) as usize - 1;
                self.cursor_positioned += 1;
                self.grid_mut().move_to(col, row);
            }
            'J' => {
                let mode = first;
                let screen = self.screen();
                match mode {
                    2 => {
                        let pen = self.pen;
                        self.grid_mut().erase_in_display(mode, pen);
                        // Erasing the display takes the images on it with it,
                        // as in kitty. Images in the scrollback stay.
                        let first = self.screen_base();
                        let rows = self.active_grid().rows;
                        self.graphics.clear_visible(screen, first, rows);
                    }
                    3 => {
                        self.scrollback.clear();
                        self.marks.clear();
                        self.scroll_offset = 0;
                        // The saved lines are gone, and so are their images.
                        self.graphics.clear_screen(screen);
                    }
                    _ => {
                        let pen = self.pen;
                        self.grid_mut().erase_in_display(mode, pen);
                    }
                }
            }
            'K' => {
                let mode = first;
                let pen = self.pen;
                self.grid_mut().erase_in_line(mode, pen);
            }
            'L' => {
                let n = count(0);
                let pen = self.pen;
                self.grid_mut().insert_lines(n, pen);
            }
            'M' => {
                let n = count(0);
                let pen = self.pen;
                self.grid_mut().delete_lines(n, pen);
            }
            'P' => {
                let n = count(0);
                let pen = self.pen;
                self.grid_mut().delete_chars(n, pen);
            }
            'S' => {
                let n = count(0);
                let pen = self.pen;
                let removed = self.grid_mut().scroll_up(n, pen);
                self.push_scrollback(removed);
            }
            'T' => {
                let n = count(0);
                let pen = self.pen;
                self.grid_mut().scroll_down(n, pen);
            }
            'X' => {
                let n = count(0);
                let pen = self.pen;
                self.grid_mut().erase_chars(n, pen);
            }
            'Z' => {
                let n = count(0);
                for _ in 0..n {
                    self.grid_mut().backtab();
                }
            }
            'b' => {
                let n = count(0);
                if let Some(ch) = self.last_printed {
                    for _ in 0..n {
                        let pen = self.pen;
                        let removed = self.grid_mut().put_char(ch, pen);
                        self.push_scrollback(removed);
                    }
                }
            }
            'c' => {
                if intermediates.first() == Some(&b'>') {
                    self.responses.push(b"\x1b[>0;0;0c".to_vec());
                } else {
                    // Attribute 4 advertises Sixel graphics, which clients
                    // such as chafa probe for before sending an image.
                    self.responses.push(b"\x1b[?1;2;4c".to_vec());
                }
            }
            'd' => {
                let row = values.first().copied().unwrap_or(1).max(1) as usize - 1;
                let x = self.grid().cursor.x;
                self.cursor_positioned += 1;
                self.grid_mut().move_to(x, row);
            }
            'e' => {
                let n = count(0);
                let grid = self.grid_mut();
                grid.cursor.y = (grid.cursor.y + n).min(grid.rows - 1);
                grid.wrap_pending = false;
            }
            'g' => {
                let mode = first;
                self.grid_mut().clear_tab(mode);
            }
            'h' => {
                for &mode in values {
                    self.set_mode(mode, true, private);
                }
            }
            'l' => {
                for &mode in values {
                    self.set_mode(mode, false, private);
                }
            }
            // Private sequences such as `CSI > 4 ; 1 m` (xterm modifyOtherKeys)
            // are not SGR; applying their parameters would turn on underline.
            'm' => {}
            'n' => match first {
                5 => self.responses.push(b"\x1b[0n".to_vec()),
                6 => {
                    let grid = self.grid();
                    let response = format!("\x1b[{};{}R", grid.cursor.y + 1, grid.cursor.x + 1);
                    self.responses.push(response.into_bytes());
                }
                _ => {}
            },
            'p' => {
                if intermediates == b"!" {
                    self.soft_reset();
                } else if intermediates == b"?$" {
                    // DECRQM: `CSI ? Pm $ p` asks whether a private mode is
                    // set. Programs use it to detect synchronized output and
                    // the other modes instead of guessing.
                    for &mode in values {
                        let state = self.private_mode_state(mode);
                        self.responses
                            .push(format!("\x1b[?{mode};{state}$y").into_bytes());
                    }
                } else if intermediates == b"$" {
                    // The same query for ANSI modes; 4 is insert mode.
                    for &mode in values {
                        let state = match mode {
                            4 if self.grid().insert_mode => 1,
                            4 => 2,
                            _ => 0,
                        };
                        self.responses
                            .push(format!("\x1b[{mode};{state}$y").into_bytes());
                    }
                }
            }
            'q' => {
                if intermediates == b" " {
                    self.set_cursor_style(first);
                }
            }
            'r' => {
                let rows = self.grid().rows;
                let top = values.first().copied().unwrap_or(1).max(1) as usize - 1;
                let bottom = values.get(1).copied().unwrap_or(rows as u16).max(1) as usize - 1;
                self.grid_mut().set_scroll_region(top, bottom);
            }
            // `CSI s` / `CSI u` are ANSI.SYS save/restore. The prefixed forms
            // are not: `CSI ? u` is the kitty keyboard protocol query, and
            // treating it as a restore would jump the cursor to (0, 0) and
            // print the shell prompt over the top of the screen after a TUI
            // exits.
            's' if intermediates.is_empty() => self.grid_mut().save_cursor(),
            'u' if intermediates.is_empty() => self.grid_mut().restore_cursor(),
            'u' => self.keyboard_control(intermediates.first().copied(), values),
            't' => {
                // Window manipulation queries. Clients use the pixel sizes to
                // pick an image size that keeps its aspect ratio.
                let [cell_width, cell_height] = self.cell_size;
                let grid = self.active_grid();
                let reply = match first {
                    // Text area size in pixels.
                    14 => Some(format!(
                        "\x1b[4;{};{}t",
                        grid.rows as u32 * cell_height,
                        grid.cols as u32 * cell_width
                    )),
                    // Cell size in pixels: `CSI 6 ; height ; width t`.
                    16 => Some(format!("\x1b[6;{cell_height};{cell_width}t")),
                    // Text area size in cells.
                    18 => Some(format!("\x1b[8;{};{}t", grid.rows, grid.cols)),
                    _ => None,
                };
                if let Some(reply) = reply {
                    self.responses.push(reply.into_bytes());
                }
            }
            _ => {}
        }
    }

    fn handle_osc(&mut self, params: &[&[u8]]) {
        if params.is_empty() {
            return;
        }
        match params[0] {
            b"0" | b"2" => {
                self.title = params[1..]
                    .iter()
                    .map(|p| String::from_utf8_lossy(p))
                    .collect::<Vec<_>>()
                    .join(";");
            }
            b"4" => {
                // Pairs of `index;value`; `?` queries the current colour.
                let mut i = 1;
                while i + 1 < params.len() {
                    if let Ok(index) = std::str::from_utf8(params[i])
                        .unwrap_or("")
                        .parse::<usize>()
                        && index < 16
                    {
                        if params[i + 1] == b"?" {
                            let rgb = self.palette.ansi[index];
                            self.push_osc_color(4, Some(index), rgb);
                        } else if let Some(rgb) = parse_color(params[i + 1]) {
                            self.palette.ansi[index] = rgb;
                        }
                    }
                    i += 2;
                }
            }
            b"8" => {
                // `OSC 8 ; params ; URI ST`. An empty URI closes the link.
                // The `id` parameter only groups cells: two spans with the
                // same target but different ids stay separate.
                let field = params.get(1).copied().unwrap_or(b"");
                let uri_len = params
                    .get(2..)
                    .unwrap_or(&[])
                    .iter()
                    .map(|part| part.len())
                    .sum::<usize>()
                    + params.len().saturating_sub(3);
                self.pen.link = if uri_len == 0 || uri_len > MAX_HYPERLINK_BYTES {
                    0
                } else {
                    let uri = params[2..]
                        .iter()
                        .map(|part| String::from_utf8_lossy(part))
                        .collect::<Vec<_>>()
                        .join(";");
                    self.intern_hyperlink(link_id(field), &uri)
                };
            }
            b"7" => {
                if let Some(path) = parse_file_uri(params.get(1).copied().unwrap_or(b"")) {
                    self.cwd = Some(path);
                }
            }
            b"133" => match params.get(1).copied().unwrap_or(b"") {
                b"A" | b"P" => self.push_mark(false),
                b"C" => self.push_mark(true),
                _ => {}
            },
            b"10" => self.handle_osc_dynamic_color(params, 10),
            b"11" => self.handle_osc_dynamic_color(params, 11),
            b"52" => {
                let selection = params.get(1).copied().unwrap_or(b"c");
                let data = params.get(2).copied();
                let query = data == Some(b"?") || (data.is_none() && selection == b"?");
                let clipboard_selection = selection.is_empty() || selection == b"c";
                if query {
                    let encoded = base64::engine::general_purpose::STANDARD
                        .encode(self.clipboard.as_deref().unwrap_or(""));
                    self.responses
                        .push(format!("\x1b]52;c;{encoded}\x1b\\").into_bytes());
                } else if clipboard_selection
                    && let Some(encoded) = data
                    && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
                {
                    self.clipboard = Some(String::from_utf8_lossy(&bytes).into_owned());
                }
            }
            _ => {}
        }
    }

    /// Intern an OSC 8 target so cells can refer to it with a small id.
    fn intern_hyperlink(&mut self, id: &[u8], uri: &str) -> u32 {
        let key = (
            Arc::<str>::from(String::from_utf8_lossy(id).as_ref()),
            Arc::<str>::from(uri),
        );
        if let Some(&existing) = self.hyperlink_ids.get(&key) {
            return existing;
        }
        if self.hyperlinks.len() >= MAX_HYPERLINKS
            || self.hyperlink_bytes + key.1.len() > MAX_HYPERLINK_TOTAL_BYTES
        {
            return 0;
        }
        let id = self.hyperlinks.len() as u32 + 1;
        self.hyperlink_bytes += key.1.len();
        self.hyperlinks.push(Arc::clone(&key.1));
        self.hyperlink_ids.insert(key, id);
        id
    }

    /// The target of an OSC 8 link, by the id stored in a cell.
    pub fn hyperlink(&self, id: u32) -> Option<&str> {
        id.checked_sub(1)
            .and_then(|index| self.hyperlinks.get(index as usize))
            .map(|uri| &**uri)
    }

    /// Prompt and command-output marks reported by OSC 133.
    pub fn prompt_marks(&self) -> &[PromptMark] {
        &self.marks
    }

    /// Working directory reported by OSC 7.
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    fn push_mark(&mut self, command: bool) {
        if self.alt_active {
            return;
        }
        let row = self.absolute_row() as i64;
        if self.marks.last().is_some_and(|mark| mark.row == row) {
            return;
        }
        self.marks.push(PromptMark { row, command });
        if self.marks.len() > MAX_PROMPT_MARKS {
            self.marks.drain(..self.marks.len() - MAX_PROMPT_MARKS);
        }
    }

    fn trim_marks(&mut self) {
        self.marks.retain(|mark| mark.row > 0);
        for mark in &mut self.marks {
            mark.row -= 1;
        }
    }

    /// Current kitty keyboard flags for the active screen.
    pub fn keyboard_flags(&self) -> u16 {
        self.keyboard[usize::from(self.alt_active)]
            .last()
            .copied()
            .unwrap_or(0)
    }

    /// Kitty keyboard protocol state: `CSI > flags u` pushes, `CSI < n u`
    /// pops, `CSI = flags ; mode u` edits the top and `CSI ? u` reports.
    fn keyboard_control(&mut self, prefix: Option<u8>, values: &[u16]) {
        let index = usize::from(self.alt_active);
        let mut report = None;
        {
            let stack = &mut self.keyboard[index];
            match prefix {
                Some(b'>') => {
                    if stack.len() >= MAX_KEYBOARD_STACK {
                        stack.remove(0);
                    }
                    stack.push(values.first().copied().unwrap_or(0) & KEYBOARD_FLAGS);
                }
                Some(b'<') => {
                    let count = values.first().copied().unwrap_or(1).max(1) as usize;
                    for _ in 0..count {
                        stack.pop();
                    }
                }
                Some(b'=') => {
                    let flags = values.first().copied().unwrap_or(0) & KEYBOARD_FLAGS;
                    let mode = values.get(1).copied().unwrap_or(1);
                    if stack.is_empty() {
                        stack.push(0);
                    }
                    if let Some(top) = stack.last_mut() {
                        match mode {
                            2 => *top |= flags,
                            3 => *top &= !flags,
                            _ => *top = flags,
                        }
                    }
                }
                Some(b'?') => report = Some(stack.last().copied().unwrap_or(0)),
                _ => {}
            }
        }
        if let Some(flags) = report {
            self.responses.push(format!("\x1b[?{flags}u").into_bytes());
        }
    }

    fn handle_osc_dynamic_color(&mut self, params: &[&[u8]], code: u16) {
        let current = if code == 10 {
            self.palette.foreground
        } else {
            self.palette.background
        };
        match params.get(1).copied() {
            Some(b"?") => self.push_osc_color(code, None, current),
            Some(value) => {
                if let Some(rgb) = parse_color(value) {
                    if code == 10 {
                        self.palette.foreground = rgb;
                    } else {
                        self.palette.background = rgb;
                    }
                }
            }
            None => {}
        }
    }

    fn push_osc_color(&mut self, code: u16, index: Option<usize>, rgb: [u8; 3]) {
        let value = format!(
            "rgb:{:04x}/{:04x}/{:04x}",
            rgb[0] as u16 * 0x101,
            rgb[1] as u16 * 0x101,
            rgb[2] as u16 * 0x101
        );
        let response = match index {
            Some(index) => format!("\x1b]{code};{index};{value}\x1b\\"),
            None => format!("\x1b]{code};{value}\x1b\\"),
        };
        self.responses.push(response.into_bytes());
    }
}

impl Perform for TerminalState {
    fn print(&mut self, c: char) {
        // Plain ASCII is the overwhelmingly common case; buffer it so the
        // grid can write whole runs without per-character parser overhead.
        if c.is_ascii() && self.charsets[self.active_charset.min(3)] == Charset::Ascii {
            self.pending.push(c);
            if self.pending.len() >= 8192 {
                self.flush_pending();
            }
            return;
        }
        self.flush_pending();
        let c = self.translate(c);
        let pen = self.pen;
        let removed = self.grid_mut().put_char(c, pen);
        self.push_scrollback(removed);
        self.last_printed = Some(c);
        self.dirty = true;
    }

    fn execute(&mut self, byte: u8) {
        self.flush_pending();
        match byte {
            0x07 => self.bell = true,
            0x08 => self.grid_mut().backspace(),
            0x09 => self.grid_mut().tab(),
            0x0A..=0x0C => {
                self.linefeed();
            }
            0x0D => self.grid_mut().carriage_return(),
            0x0E => self.active_charset = 1,
            0x0F => self.active_charset = 0,
            _ => {}
        }
        self.dirty = true;
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.flush_pending();
        if ignore {
            return;
        }
        if action == 'm' && intermediates.is_empty() {
            self.sgr_params(params);
        } else if (action == 'H' || action == 'f')
            && intermediates.is_empty()
            && let Some((row, col)) = simple_cursor_address(params)
        {
            self.cursor_address(row, col);
        } else {
            self.handle_csi_flat(params, intermediates, action);
        }
        self.dirty = true;
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        self.flush_pending();
        if ignore {
            return;
        }
        match byte {
            b'7' => self.grid_mut().save_cursor(),
            b'8' if intermediates.first() == Some(&b'#') => {
                let pen = self.pen;
                self.grid_mut().fill('E', pen);
            }
            b'8' => self.grid_mut().restore_cursor(),
            b'D' => {
                self.linefeed();
            }
            b'E' => {
                self.grid_mut().carriage_return();
                self.linefeed();
            }
            b'M' => {
                let pen = self.pen;
                self.grid_mut().reverse_index(pen);
            }
            b'c' => self.reset(),
            b'H' => self.grid_mut().set_tab(),
            b'0' | b'B' => {
                let index = match intermediates.first() {
                    Some(b'(') => 0,
                    Some(b')') => 1,
                    Some(b'*') => 2,
                    Some(b'+') => 3,
                    _ => 0,
                };
                self.charsets[index] = if byte == b'0' {
                    Charset::LineDrawing
                } else {
                    Charset::Ascii
                };
            }
            b'=' | b'>' => {}
            _ => {}
        }
        self.dirty = true;
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.flush_pending();
        self.handle_osc(params);
        self.dirty = true;
    }

    fn hook(&mut self, _params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.flush_pending();
        // Some encoders write `DCS 0;1;0 q` with a space intermediate.
        let sixel = intermediates.is_empty() || intermediates == b" ";
        self.dcs = if !ignore && sixel && action == 'q' {
            DcsState::Sixel(Vec::new())
        } else {
            DcsState::Ignore
        };
    }

    fn put(&mut self, byte: u8) {
        if let DcsState::Sixel(buffer) = &mut self.dcs
            && buffer.len() < MAX_DCS_BYTES
        {
            buffer.push(byte);
        }
    }

    fn unhook(&mut self) {
        if let DcsState::Sixel(buffer) = std::mem::replace(&mut self.dcs, DcsState::None) {
            self.place_sixel(&buffer);
        }
    }
}

/// Whether the VT parser is back in the ground state after these bytes.
///
/// Only the last escape matters: everything before it was parsed by the time
/// that escape arrived. `closed_strings` says that a string opened in this
/// chunk was also closed in it.
/// Shortest run of plain text worth taking past the parser.
const MIN_PLAIN_RUN: usize = 16;

/// Smallest distance between two escapes for which the sequence in between
/// is checked for its end: room for the sequence and a [`MIN_PLAIN_RUN`].
/// Closer escapes stay with the parser in one batch, as before.
const SCAN_GAP: usize = 40;

/// Index of the escape after the one at `at`, or the end of `bytes`.
#[inline]
fn next_escape(bytes: &[u8], at: usize) -> usize {
    memchr::memchr(0x1b, &bytes[at + 1..]).map_or(bytes.len(), |offset| at + 1 + offset)
}

/// Whether `text` ends inside a UTF-8 sequence, which the parser would keep
/// as a partial character.
#[inline]
fn ends_in_partial_utf8(text: &[u8]) -> bool {
    // An unfinished sequence is at most three bytes long, so only the tail
    // matters; an invalid sequence earlier in the text does not.
    let from = text.len().saturating_sub(3);
    let Some(lead) = (from..text.len())
        .rev()
        .find(|&i| !(0x80..=0xbf).contains(&text[i]))
    else {
        return false;
    };
    if text[lead] < 0xc0 {
        return false;
    }
    matches!(
        std::str::from_utf8(&text[lead..]),
        Err(error) if error.valid_up_to() == 0 && error.error_len().is_none()
    )
}

/// Length of the leading run of printable ASCII (0x20..=0x7e).
#[inline]
fn printable_ascii_len(bytes: &[u8]) -> usize {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let mut i = 0;
    // Eight bytes at a time: a word is all printable when no byte is below
    // 0x20 and none is above 0x7e.
    while i + 8 <= bytes.len() {
        let mut word = [0u8; 8];
        word.copy_from_slice(&bytes[i..i + 8]);
        let w = u64::from_le_bytes(word);
        let below = w.wrapping_sub(LOW * 0x20) & !w & HIGH;
        let above = (w.wrapping_add(LOW) | w) & HIGH;
        if below | above != 0 {
            break;
        }
        i += 8;
    }
    while i < bytes.len() && (0x20..=0x7e).contains(&bytes[i]) {
        i += 1;
    }
    i
}

/// Length of a complete `ESC [ params intermediates final` sequence at the
/// start of `bytes`, or `None` when it is incomplete or something the
/// parser treats specially (embedded controls, misplaced bytes).
#[inline]
fn csi_len(bytes: &[u8]) -> Option<usize> {
    let mut i = 2;
    while i < bytes.len() && (0x30..=0x3f).contains(&bytes[i]) {
        i += 1;
    }
    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
        i += 1;
    }
    match bytes.get(i) {
        Some(byte) if (0x40..=0x7e).contains(byte) => Some(i + 1),
        _ => None,
    }
}

/// Length of a complete `ESC intermediates final` sequence at the start of
/// `bytes`, or `None` when it is incomplete or unusual.
#[inline]
fn esc_len(bytes: &[u8]) -> Option<usize> {
    let mut i = 1;
    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
        i += 1;
    }
    match bytes.get(i) {
        Some(byte) if (0x30..=0x7e).contains(byte) => Some(i + 1),
        _ => None,
    }
}

fn ends_in_ground(bytes: &[u8], closed_strings: bool) -> bool {
    let Some(pos) = memchr::memrchr(0x1b, bytes) else {
        return true;
    };
    let seq = &bytes[pos..];
    match seq.get(1) {
        // A dangling escape continues in the next chunk.
        None => false,
        Some(b'[') => seq[2..].iter().any(|byte| (0x40..=0x7e).contains(byte)),
        Some(b']') | Some(b'P') | Some(b'X') | Some(b'^') => closed_strings,
        // APC is peeled off before the parser sees it.
        Some(b'_') => true,
        Some(byte) if *byte >= 0x30 => true,
        Some(byte) if (0x20..=0x2f).contains(byte) => seq.get(2).is_some_and(|byte| *byte >= 0x30),
        _ => false,
    }
}

/// One-based position from a plain `row;col` CUP parameter list, or `None`
/// when the list has subparameters or more than two entries.
fn simple_cursor_address(params: &Params) -> Option<(u16, u16)> {
    let mut sub = params.iter();
    let row = sub.next();
    let col = sub.next();
    if sub.next().is_some() {
        return None;
    }
    if row.is_some_and(|values| values.len() != 1) || col.is_some_and(|values| values.len() != 1) {
        return None;
    }
    let row = row.and_then(|values| values.first().copied()).unwrap_or(1);
    let col = col.and_then(|values| values.first().copied()).unwrap_or(1);
    Some((row, col))
}

/// Index just past the terminator of an OSC/DCS/SOS/PM string, or `None`
/// when the chunk ends inside the string.
///
/// An escape that is not `ESC \\` aborts the string; the escape itself is
/// then parsed normally, so the returned index points at it.
fn string_end(bytes: &[u8], from: usize, bel: bool) -> Option<(usize, bool)> {
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            0x07 if bel => return Some((i + 1, false)),
            // CAN and SUB abort the string in the VT parser as well.
            0x18 | 0x1a => return Some((i + 1, false)),
            0x1b => {
                if bytes.get(i + 1) == Some(&b'\\') {
                    return Some((i + 2, false));
                }
                // An escape that is not ST aborts the string.
                return Some((i, true));
            }
            _ => i += 1,
        }
    }
    None
}

/// Recognise `ESC [ row ; col H` (and `f`) without running the VT state
/// machine. Returns the sequence length and the one-based position.
///
/// Anything unusual -- intermediates, subparameters, extra parameters,
/// oversized values, or a sequence split across chunks -- returns `None` and
/// is left to the parser.
fn parse_cup(bytes: &[u8]) -> Option<(usize, u16, u16)> {
    if bytes.len() < 3 || bytes[0] != 0x1b || bytes[1] != b'[' {
        return None;
    }
    let mut i = 2;
    let mut row: u32 = 0;
    let mut col: u32 = 0;
    let mut digits = 0;
    while let Some(&byte) = bytes.get(i) {
        if !byte.is_ascii_digit() {
            break;
        }
        digits += 1;
        if digits > 5 {
            return None;
        }
        row = row * 10 + (byte - b'0') as u32;
        i += 1;
    }
    if row > u16::MAX as u32 {
        return None;
    }
    if bytes.get(i) == Some(&b';') {
        i += 1;
        let mut digits = 0;
        while let Some(&byte) = bytes.get(i) {
            if !byte.is_ascii_digit() {
                break;
            }
            digits += 1;
            if digits > 5 {
                return None;
            }
            col = col * 10 + (byte - b'0') as u32;
            i += 1;
        }
        if col > u16::MAX as u32 {
            return None;
        }
        if bytes.get(i) == Some(&b';') {
            return None;
        }
    }
    match bytes.get(i) {
        Some(b'H') | Some(b'f') => Some((i + 1, row.max(1) as u16, col.max(1) as u16)),
        _ => None,
    }
}

/// The terminal parser plus its state.
pub struct Terminal {
    parser: vte::Parser,
    state: TerminalState,
    /// APC strings are not part of `vte`, so they are peeled off here.
    apc: ApcScanner,
    /// An OSC, DCS, SOS or PM string is open. Cursor addressing must not be
    /// fast-pathed while its payload is passing through.
    string_open: bool,
    /// The open string is an OSC, which may also end with BEL.
    string_bel: bool,
    /// An escape inside a string aborted it, so the parser may be in the
    /// middle of a sequence that started in the previous chunk. Skip the
    /// cursor-addressing shortcut for the next chunk as well.
    pause_fast: bool,
    /// Everything handed to the parser so far left it in the ground state,
    /// so plain text can be written without running its state machine.
    ground: bool,
}

/// Splits APC strings (`ESC _ ... ESC \`) out of the byte stream. Everything
/// else goes to the VT parser untouched.
#[derive(Default)]
struct ApcScanner {
    /// Payload collected so far.
    buffer: Vec<u8>,
    in_apc: bool,
    /// A trailing ESC that may be the start of the terminator in the next
    /// chunk.
    tail: Vec<u8>,
}

/// Largest APC payload accepted.
const MAX_APC_BYTES: usize = 16 * 1024 * 1024;

impl Terminal {
    pub fn new(cols: usize, rows: usize, scrollback_limit: usize) -> Self {
        Self {
            parser: vte::Parser::new(),
            state: TerminalState::new(cols, rows, scrollback_limit),
            apc: ApcScanner::default(),
            string_open: false,
            string_bel: false,
            pause_fast: false,
            ground: true,
        }
    }

    pub fn advance(&mut self, bytes: &[u8]) {
        let joined;
        let bytes: &[u8] = if self.apc.tail.is_empty() {
            bytes
        } else {
            let mut tail = std::mem::take(&mut self.apc.tail);
            tail.extend_from_slice(bytes);
            joined = tail;
            &joined
        };
        let fast = !std::mem::take(&mut self.pause_fast);

        // Recording written cells is only needed while a cell-attached image
        // can be erased by text; otherwise it costs ~20% on a text flood.
        let track = self.state.graphics.attached_placements() > 0;
        self.state.grid_mut().set_track_written(track);

        let mut start = 0;
        let mut i = 0;
        // Feeding `bytes[start..i]` to the parser now would leave it in the
        // ground state. Complete sequences are not fed one by one: they wait
        // in `start..i` until plain text worth the shortcut follows.
        let mut clean = self.ground;
        // Start of the trailing text when the chunk ends without an escape.
        let mut tail_text = None;
        while i < bytes.len() {
            if self.apc.in_apc {
                if bytes[i] == 0x1b {
                    match bytes.get(i + 1) {
                        Some(b'\\') => {
                            self.finish_apc();
                            i += 2;
                        }
                        Some(b'_') => {
                            // A new APC starts without terminating the previous
                            // one. Close it and reprocess the escape.
                            self.finish_apc();
                        }
                        Some(_) => {
                            // A malformed string still ends at the next escape,
                            // which is then parsed as a normal sequence.
                            self.finish_apc();
                        }
                        None => {
                            self.apc.tail.push(0x1b);
                            start = bytes.len();
                            i = bytes.len();
                            continue;
                        }
                    }
                    start = i;
                    continue;
                }
                if self.apc.buffer.len() < MAX_APC_BYTES {
                    self.apc.buffer.push(bytes[i]);
                }
                i += 1;
                if i == bytes.len() {
                    start = bytes.len();
                }
                continue;
            }

            if self.string_open {
                match string_end(bytes, i, self.string_bel) {
                    Some((end, false)) => {
                        // The whole string, introducer included, still goes
                        // through the parser; only the scan for its end is
                        // ours.
                        self.parser.advance(&mut self.state, &bytes[start..end]);
                        i = end;
                        start = end;
                        self.string_open = false;
                        clean = true;
                    }
                    Some((_, true)) => {
                        // An escape aborts the string and starts a new
                        // sequence; hand the rest to the parser so its state
                        // stays in sync.
                        self.string_open = false;
                        clean = false;
                        self.parser.advance(&mut self.state, &bytes[start..]);
                        start = bytes.len();
                        i = bytes.len();
                    }
                    None => {
                        // The string continues in the next chunk.
                        clean = false;
                        self.parser.advance(&mut self.state, &bytes[start..]);
                        start = bytes.len();
                        i = bytes.len();
                    }
                }
                continue;
            }

            let end = memchr::memchr(0x1b, &bytes[i..]).map_or(bytes.len(), |offset| i + offset);
            if clean && end - i >= MIN_PLAIN_RUN {
                // Plain text between escapes is the bulk of most output. The
                // parser would only print and execute it, so do that here and
                // write printable ASCII to the grid in whole runs. Short runs
                // stay with the parser, where batching the sequences around
                // them is cheaper than splitting its input.
                if start < i {
                    self.parser.advance(&mut self.state, &bytes[start..i]);
                }
                let used = self.state.ground_text(&bytes[i..end], end < bytes.len());
                i += used;
                start = i;
                if i < end {
                    // A UTF-8 sequence is cut off by the end of the chunk. The
                    // parser keeps the partial character for the next one.
                    self.parser.advance(&mut self.state, &bytes[i..end]);
                    clean = false;
                    start = end;
                    i = end;
                }
                if i >= bytes.len() {
                    break;
                }
                continue;
            }
            if end == bytes.len() {
                tail_text = Some(i);
                break;
            }
            if clean && ends_in_partial_utf8(&bytes[i..end]) {
                clean = false;
            }

            i = end;
            match bytes.get(i + 1) {
                Some(b'_') => {
                    if start < i {
                        self.parser.advance(&mut self.state, &bytes[start..i]);
                    }
                    self.apc.in_apc = true;
                    self.apc.buffer.clear();
                    i += 2;
                    start = i;
                }
                Some(b']') => {
                    self.string_open = true;
                    self.string_bel = true;
                    i += 2;
                }
                Some(b'P' | b'X' | b'^') => {
                    self.string_open = true;
                    self.string_bel = false;
                    i += 2;
                }
                Some(b'[') => {
                    // Cursor addressing is the most frequent CSI in
                    // full-screen programs; handling it here skips the
                    // per-byte state machine for the whole sequence.
                    if fast && let Some((len, row, col)) = parse_cup(&bytes[i..]) {
                        if start < i {
                            self.parser.advance(&mut self.state, &bytes[start..i]);
                        }
                        self.state.flush_pending();
                        self.state.cursor_address(row, col);
                        i += len;
                        start = i;
                    } else {
                        let next = next_escape(bytes, i);
                        // A complete CSI sequence returns the parser to the
                        // ground state, so the text after it can take the
                        // shortcut again. Only worth checking when a long
                        // enough run of text can follow it.
                        if next - i >= SCAN_GAP
                            && let Some(len) = csi_len(&bytes[i..next])
                        {
                            i += len;
                            clean = true;
                        } else {
                            clean = false;
                            i = next;
                        }
                    }
                }
                Some(_) => {
                    let next = next_escape(bytes, i);
                    if next - i >= SCAN_GAP
                        && let Some(len) = esc_len(&bytes[i..next])
                    {
                        i += len;
                        clean = true;
                    } else {
                        clean = false;
                        i = next;
                    }
                }
                None => {
                    // The escape continues in the next chunk.
                    if start < i {
                        self.parser.advance(&mut self.state, &bytes[start..i]);
                    }
                    self.apc.tail.push(0x1b);
                    start = bytes.len();
                    i = bytes.len();
                }
            }
        }
        if start < bytes.len() {
            self.parser.advance(&mut self.state, &bytes[start..]);
        }
        self.ground = match tail_text {
            Some(text) => clean && !ends_in_partial_utf8(&bytes[text..]),
            None => clean,
        };
        self.state.flush_pending();
        self.state.flush_written();
        // A chunk can end in the middle of a sequence. The parser keeps its
        // own state, so the shortcut has to stay off until the sequence can
        // no longer be pending.
        if !self.pause_fast {
            self.pause_fast = !ends_in_ground(bytes, !self.string_open && !self.apc.in_apc);
        }
    }

    fn finish_apc(&mut self) {
        let payload = std::mem::take(&mut self.apc.buffer);
        self.apc.in_apc = false;
        self.state.handle_apc(&payload);
    }

    pub fn state(&self) -> &TerminalState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut TerminalState {
        &mut self.state
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.state.resize(cols, rows);
    }

    pub fn take_responses(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.state.responses)
    }
}

fn parse_extended_color(values: &[u16], i: usize) -> Option<(Color, usize)> {
    let kind = *values.get(i + 1)?;
    match kind {
        5 => Some((Color::Indexed(*values.get(i + 2)? as u8), 2)),
        2 => {
            if values.get(i + 2) == Some(&0) && i + 5 < values.len() {
                Some((
                    Color::Rgb(
                        values[i + 3] as u8,
                        values[i + 4] as u8,
                        values[i + 5] as u8,
                    ),
                    5,
                ))
            } else {
                Some((
                    Color::Rgb(
                        *values.get(i + 2)? as u8,
                        *values.get(i + 3)? as u8,
                        *values.get(i + 4)? as u8,
                    ),
                    4,
                ))
            }
        }
        _ => None,
    }
}

fn line_drawing(c: char) -> char {
    match c {
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'q' => '─',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'a' => '▒',
        'f' => '°',
        'g' => '±',
        '~' => '·',
        'o' => '⎺',
        'p' => '⎻',
        'r' => '⎼',
        's' => '⎽',
        '`' => '◆',
        '0' => '█',
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_text(row: RowRef<'_>) -> String {
        match row {
            RowRef::Plain(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            RowRef::Cells(cells) => cells.iter().map(|cell| cell.ch).collect(),
        }
    }

    fn screen(term: &Terminal) -> Vec<String> {
        let state = term.state();
        (0..state.active_grid().rows)
            .map(|y| row_text(state.visible_row(y)).trim_end().to_string())
            .collect()
    }

    #[test]
    fn cursor_addressing_moves_the_cursor() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"ab\x1b[4;7Hcd");
        assert_eq!(term.state().cursor_position(), Some((8, 3)));
        let screen = screen(&term);
        assert!(screen[3].starts_with("      cd"));
    }

    #[test]
    fn an_incomplete_sequence_at_a_chunk_boundary_still_parses() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b[1");
        term.advance(b";2Hx");
        assert_eq!(term.state().cursor_position(), Some((2, 0)));

        // An escape aborts the pending sequence; the shortcut must not hide
        // it from the parser.
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b[1");
        term.advance(b"\x1b[4;7Hx");
        assert_eq!(term.state().cursor_position(), Some((7, 3)));
    }

    #[test]
    fn cursor_addressing_split_across_chunks_moves_the_cursor() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b[4");
        term.advance(b";7Hx");
        assert_eq!(term.state().cursor_position(), Some((7, 3)));
    }

    #[test]
    fn an_escape_inside_a_string_aborts_it_like_the_parser_does() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b]0;abc\x1b[2;3Hxy\x07z");
        // The escape ends the OSC and the cursor sequence runs.
        assert_eq!(term.state().cursor_position(), Some((5, 1)));
        assert_eq!(term.state().title, "abc");

        // The same, with the string and the escape split across chunks.
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b]0;abc");
        term.advance(b"\x1b[2;3Hxy\x07z");
        assert_eq!(term.state().cursor_position(), Some((5, 1)));
        assert_eq!(term.state().title, "abc");
    }

    #[test]
    fn a_terminated_string_is_still_dispatched() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b]0;a title\x07\x1b[2;3Hok");
        assert_eq!(term.state().title, "a title");
        assert_eq!(term.state().cursor_position(), Some((4, 1)));
    }

    #[test]
    fn subparameters_are_left_to_the_parser() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b[1:2Hx");
        assert_eq!(term.state().cursor_position(), Some((2, 0)));
    }

    #[test]
    fn alternate_screen_content_is_discarded_on_exit() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"before\r\n");
        term.advance(b"\x1b[?1049h");
        term.advance(b"ALT-CONTENT");
        assert!(term.state().alt_active);
        term.advance(b"\x1b[?1049l");
        assert!(!term.state().alt_active);
        term.advance(b"after");

        let screen = screen(&term);
        assert!(screen.iter().any(|line| line.contains("before")));
        assert!(screen.iter().any(|line| line.contains("after")));
        assert!(!screen.iter().any(|line| line.contains("ALT-CONTENT")));
        assert_eq!(term.state().history_len(), 0);
    }

    #[test]
    fn a_dead_tui_is_restored_to_the_main_screen() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b[?1049h");
        term.advance(b"ALT-CONTENT");
        assert!(term.state().alt_active);

        term.state_mut().leave_alt_after_foreground_exit();
        assert!(!term.state().alt_active);
        term.advance(b"PROMPT");

        let screen = screen(&term);
        assert!(screen.iter().any(|line| line.contains("PROMPT")));
        assert!(!screen.iter().any(|line| line.contains("ALT-CONTENT")));
        assert_eq!(term.state().history_len(), 0);
    }

    #[test]
    fn leaving_a_dead_tui_resets_modes_it_left_enabled() {
        let mut term = Terminal::new(20, 5, 100);
        term.advance(b"\x1b[?1049h\x1b[?1h\x1b[?1000h\x1b[?1006h\x1b[?2004h");
        term.state_mut().leave_alt_after_foreground_exit();

        let modes = &term.state().modes;
        assert_eq!(modes.mouse_mode, MouseMode::Off);
        assert_eq!(modes.mouse_encoding, MouseEncoding::X10);
        assert!(!modes.application_cursor);
        assert!(!modes.bracketed_paste);
        assert!(modes.cursor_visible);
    }

    #[test]
    fn scrolling_is_ignored_on_the_alternate_screen() {
        let mut term = Terminal::new(20, 2, 100);
        term.advance(b"one\r\ntwo\r\nthree\r\n");
        assert!(term.state().history_len() >= 1);

        term.advance(b"\x1b[?1049h");
        term.state_mut().scroll_up_view(3);
        assert_eq!(term.state().scroll_offset, 0);
        term.advance(b"\x1b[?1049l");
        assert_eq!(term.state().scroll_offset, 0);
    }

    #[test]
    fn entering_the_alternate_screen_clears_a_scrolled_view() {
        let mut term = Terminal::new(20, 2, 100);
        term.advance(b"one\r\ntwo\r\nthree\r\n");
        term.state_mut().scroll_up_view(1);
        assert_eq!(term.state().scroll_offset, 1);

        term.advance(b"\x1b[?1049h");
        assert_eq!(term.state().scroll_offset, 0);
    }
}
