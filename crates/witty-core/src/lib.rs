//! Terminal state, grid, scrollback and PTY plumbing for witty.

pub mod color;
pub mod grid;
pub mod pty;
pub mod term;

pub use color::{Color, Palette, parse_color};
pub use grid::{Attrs, Cell, Cursor, Grid, Pen};
pub use pty::{PtyError, PtyEvent, PtySession};
pub use term::{CursorStyle, Modes, MouseEncoding, MouseMode, Terminal, TerminalState};
