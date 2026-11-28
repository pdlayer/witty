//! Terminal state, grid, scrollback and PTY plumbing for witty.

pub mod color;
pub mod grid;
pub mod image;
pub mod kitty;
pub mod pty;
pub mod sixel;
pub mod term;

pub use color::{Color, Palette, parse_color};
pub use grid::{Attrs, Cell, Cursor, Grid, Pen};
pub use image::{Graphics, Placement, RgbaImage, Screen};
pub use pty::{PtyError, PtyEvent, PtySession};
pub use term::{CursorStyle, Modes, MouseEncoding, MouseMode, Terminal, TerminalState};
