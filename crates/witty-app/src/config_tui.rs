//! `witty config`: a small TUI editor for the configuration file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use witty_core::color::parse_color;

use crate::config::{Config, RendererChoice};

type Getter = Box<dyn Fn(&Config) -> String>;
type Setter = Box<dyn Fn(&mut Config, &str) -> Result<(), String>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Float,
    Int,
    Bool,
    Color,
}

struct Field {
    label: String,
    kind: Kind,
    get: Getter,
    set: Setter,
}

struct Editor {
    config: Config,
    path: PathBuf,
    fields: Vec<Field>,
    selected: usize,
    editing: Option<String>,
    dirty: bool,
    message: String,
    confirm_quit: bool,
}

pub fn run(path: PathBuf) -> Result<()> {
    let config = Config::load(&path);
    let mut editor = Editor {
        config,
        path,
        fields: build_fields(),
        selected: 0,
        editing: None,
        dirty: false,
        message: String::new(),
        confirm_quit: false,
    };

    let mut terminal = ratatui::init();
    let result = editor.event_loop(&mut terminal);
    ratatui::restore();
    result
}

impl Editor {
    fn event_loop(&mut self, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
        loop {
            terminal.draw(|frame| self.draw(frame))?;
            if !event::poll(Duration::from_millis(250))? {
                continue;
            }
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if self.handle_key(key)? {
                        return Ok(());
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }

    /// Returns true when the editor should close.
    fn handle_key(&mut self, key: KeyEvent) -> Result<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if ctrl && matches!(key.code, KeyCode::Char('s')) {
            self.save();
            return Ok(false);
        }
        if ctrl && matches!(key.code, KeyCode::Char('q')) {
            return Ok(true);
        }

        if self.editing.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.editing = None;
                    self.message.clear();
                }
                KeyCode::Enter => self.commit(),
                KeyCode::Backspace => {
                    if let Some(buffer) = self.editing.as_mut() {
                        buffer.pop();
                    }
                }
                KeyCode::Char(ch) if !ctrl => {
                    if let Some(buffer) = self.editing.as_mut() {
                        buffer.push(ch);
                    }
                }
                _ => {}
            }
            return Ok(false);
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                self.confirm_quit = false;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.fields.len() - 1);
                self.confirm_quit = false;
            }
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(10),
            KeyCode::PageDown => self.selected = (self.selected + 10).min(self.fields.len() - 1),
            KeyCode::Enter => {
                let field = &self.fields[self.selected];
                if field.kind == Kind::Bool {
                    let value = (field.get)(&self.config) != "true";
                    let _ = (field.set)(&mut self.config, if value { "true" } else { "false" });
                    self.dirty = true;
                    self.message = format!("{} = {}", field.label, value);
                } else {
                    self.editing = Some((field.get)(&self.config));
                    self.message.clear();
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                if self.dirty && !self.confirm_quit {
                    self.confirm_quit = true;
                    self.message = "unsaved changes: press q again to discard".into();
                } else {
                    return Ok(true);
                }
            }
            _ => {}
        }
        Ok(false)
    }

    fn commit(&mut self) {
        let Some(buffer) = self.editing.clone() else {
            return;
        };
        let field = &self.fields[self.selected];
        match (field.set)(&mut self.config, &buffer) {
            Ok(()) => {
                self.dirty = true;
                self.message = format!("{} updated", field.label);
                self.editing = None;
            }
            Err(error) => {
                self.message = error;
            }
        }
    }

    fn save(&mut self) {
        let config = self.config.clone().sanitized();
        match config.save(&self.path) {
            Ok(()) => {
                self.config = config;
                self.dirty = false;
                self.confirm_quit = false;
                self.message = "saved".into();
            }
            Err(error) => {
                self.message = format!("failed to save: {error}");
            }
        }
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(area);

        let title = Paragraph::new(vec![
            Line::from(Span::styled(
                "witty configuration",
                Style::new().add_modifier(Modifier::BOLD),
            )),
            Line::from(self.path.display().to_string()),
        ])
        .block(Block::bordered());
        frame.render_widget(title, chunks[0]);

        let visible = chunks[1].height.saturating_sub(2) as usize;
        let offset = self
            .selected
            .saturating_sub(visible.saturating_sub(1) / 2)
            .min(self.fields.len().saturating_sub(visible));

        let mut lines = Vec::with_capacity(self.fields.len());
        for (index, field) in self.fields.iter().enumerate() {
            let value = if index == self.selected {
                match &self.editing {
                    Some(buffer) => format!("{buffer}▏"),
                    None => (field.get)(&self.config),
                }
            } else {
                (field.get)(&self.config)
            };
            let mut text = format!("{:<26} {}", field.label, value);
            if field.kind == Kind::Bool {
                text = format!("{:<26} [{}]", field.label, value);
            }
            let style = if index == self.selected {
                Style::new()
                    .bg(Color::Rgb(0x26, 0x4f, 0x78))
                    .fg(Color::Rgb(0xff, 0xff, 0xff))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            lines.push(Line::from(Span::styled(text, style)));
        }

        let list = Paragraph::new(lines)
            .block(Block::bordered().title("settings"))
            .scroll((offset as u16, 0));
        frame.render_widget(list, chunks[1]);

        let help = if self.editing.is_some() {
            "type to edit   Enter apply   Esc cancel"
        } else {
            "↑/↓ move   Enter edit/toggle   Ctrl+S save   q quit"
        };
        let footer = Paragraph::new(vec![Line::from(help), Line::from(self.message.clone())])
            .block(Block::bordered());
        frame.render_widget(footer, chunks[2]);
    }
}

fn build_fields() -> Vec<Field> {
    let mut fields = vec![
        text_field(
            "font.family",
            |c| c.font.family.clone().unwrap_or_default(),
            |c, v| {
                let v = v.trim();
                c.font.family = if v.is_empty() {
                    None
                } else {
                    Some(v.to_string())
                };
                Ok(())
            },
        ),
        float_field("font.size", |c| c.font.size, |c, v| c.font.size = v),
        float_field(
            "font.line_height",
            |c| c.font.line_height,
            |c, v| c.font.line_height = v,
        ),
        bool_field(
            "font.ligatures",
            |c| c.font.ligatures,
            |c, v| c.font.ligatures = v,
        ),
        int_field(
            "window.width",
            |c| c.window.width as u64,
            |c, v| c.window.width = v as u32,
        ),
        int_field(
            "window.height",
            |c| c.window.height as u64,
            |c, v| c.window.height = v as u32,
        ),
        int_field(
            "window.padding",
            |c| c.window.padding as u64,
            |c, v| c.window.padding = v as u32,
        ),
        bool_field(
            "window.decorations",
            |c| c.window.decorations,
            |c, v| c.window.decorations = v,
        ),
        int_field(
            "scrollback",
            |c| c.scrollback as u64,
            |c, v| c.scrollback = v as usize,
        ),
        text_field(
            "shell",
            |c| c.shell.clone().unwrap_or_default(),
            |c, v| {
                let v = v.trim();
                c.shell = if v.is_empty() {
                    None
                } else {
                    Some(v.to_string())
                };
                Ok(())
            },
        ),
        bool_field(
            "cursor_blink",
            |c| c.cursor_blink,
            |c, v| c.cursor_blink = v,
        ),
        bool_field(
            "copy_on_select",
            |c| c.copy_on_select,
            |c, v| c.copy_on_select = v,
        ),
        bool_field(
            "erase_dust",
            |c| c.erase_dust,
            |c, v| c.erase_dust = v,
        ),
        bool_field(
            "copy_bloom",
            |c| c.copy_bloom,
            |c, v| c.copy_bloom = v,
        ),
        bool_field(
            "smooth_scroll",
            |c| c.smooth_scroll,
            |c, v| c.smooth_scroll = v,
        ),
        int_field(
            "cursor_trail",
            |c| c.cursor_trail,
            |c, v| c.cursor_trail = v,
        ),
        text_field(
            "cursor_trail_decay",
            |c| format!("{} {}", c.cursor_trail_decay[0], c.cursor_trail_decay[1]),
            |c, v| {
                let mut parts = v.split_whitespace();
                let fast: f32 = parts
                    .next()
                    .ok_or_else(|| "expected fast and slow seconds".to_string())?
                    .parse()
                    .map_err(|_| "expected a number of seconds".to_string())?;
                let slow: f32 = parts
                    .next()
                    .ok_or_else(|| "expected fast and slow seconds".to_string())?
                    .parse()
                    .map_err(|_| "expected a number of seconds".to_string())?;
                if parts.next().is_some() {
                    return Err("expected exactly two numbers".into());
                }
                c.cursor_trail_decay = [fast, slow];
                Ok(())
            },
        ),
        int_field(
            "cursor_trail_start_threshold",
            |c| c.cursor_trail_start_threshold as u64,
            |c, v| c.cursor_trail_start_threshold = v as usize,
        ),
        text_field(
            "renderer",
            |c| c.renderer.as_str().to_string(),
            |c, v| {
                c.renderer = RendererChoice::parse(v)
                    .ok_or_else(|| "expected auto, gpu or cpu".to_string())?;
                Ok(())
            },
        ),
        color_field(
            "colors.foreground",
            |c| c.colors.foreground.clone(),
            |c, v| c.colors.foreground = v,
        ),
        color_field(
            "colors.background",
            |c| c.colors.background.clone(),
            |c, v| c.colors.background = v,
        ),
        color_field(
            "colors.cursor",
            |c| c.colors.cursor.clone(),
            |c, v| c.colors.cursor = v,
        ),
        color_field(
            "colors.selection",
            |c| c.colors.selection.clone(),
            |c, v| c.colors.selection = v,
        ),
    ];

    for index in 0..16 {
        let get: Getter = Box::new(move |c: &Config| {
            c.colors
                .palette
                .get(index)
                .cloned()
                .unwrap_or_else(|| "#000000".to_string())
        });
        let set: Setter = Box::new(move |c: &mut Config, v: &str| {
            let value = v.trim();
            if parse_color(value.as_bytes()).is_none() {
                return Err(format!("invalid color: {value}"));
            }
            if c.colors.palette.len() <= index {
                c.colors.palette.resize(index + 1, "#000000".to_string());
            }
            c.colors.palette[index] = value.to_string();
            Ok(())
        });
        fields.push(Field {
            label: format!("colors.palette.{index}"),
            kind: Kind::Color,
            get,
            set,
        });
    }

    fields
}

fn text_field(
    label: &str,
    get: impl Fn(&Config) -> String + 'static,
    set: impl Fn(&mut Config, &str) -> Result<(), String> + 'static,
) -> Field {
    Field {
        label: label.to_string(),
        kind: Kind::Text,
        get: Box::new(get),
        set: Box::new(set),
    }
}

fn float_field(
    label: &str,
    get: impl Fn(&Config) -> f32 + 'static,
    set: impl Fn(&mut Config, f32) + 'static,
) -> Field {
    Field {
        label: label.to_string(),
        kind: Kind::Float,
        get: Box::new(move |c| format!("{:.2}", get(c))),
        set: Box::new(move |c, v| {
            let value: f32 = v
                .trim()
                .parse()
                .map_err(|_| format!("expected a number, got {v:?}"))?;
            set(c, value);
            Ok(())
        }),
    }
}

fn int_field(
    label: &str,
    get: impl Fn(&Config) -> u64 + 'static,
    set: impl Fn(&mut Config, u64) + 'static,
) -> Field {
    Field {
        label: label.to_string(),
        kind: Kind::Int,
        get: Box::new(move |c| get(c).to_string()),
        set: Box::new(move |c, v| {
            let value: u64 = v
                .trim()
                .parse()
                .map_err(|_| format!("expected a whole number, got {v:?}"))?;
            set(c, value);
            Ok(())
        }),
    }
}

fn bool_field(
    label: &str,
    get: impl Fn(&Config) -> bool + 'static,
    set: impl Fn(&mut Config, bool) + 'static,
) -> Field {
    Field {
        label: label.to_string(),
        kind: Kind::Bool,
        get: Box::new(move |c| get(c).to_string()),
        set: Box::new(move |c, v| {
            set(c, v == "true");
            Ok(())
        }),
    }
}

fn color_field(
    label: &str,
    get: impl Fn(&Config) -> String + 'static,
    set: impl Fn(&mut Config, String) + 'static,
) -> Field {
    Field {
        label: label.to_string(),
        kind: Kind::Color,
        get: Box::new(get),
        set: Box::new(move |c, v| {
            let value = v.trim();
            if parse_color(value.as_bytes()).is_none() {
                return Err(format!("invalid color: {value}"));
            }
            set(c, value.to_string());
            Ok(())
        }),
    }
}

#[allow(dead_code)]
fn _path_exists(path: &Path) -> bool {
    path.exists()
}
