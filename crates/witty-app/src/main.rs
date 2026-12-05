//! witty: a Vulkan-rendered terminal emulator.

mod config;
mod config_tui;
#[cfg(target_os = "linux")]
mod config_watch;
#[cfg(all(unix, not(target_os = "macos")))]
mod dnd;
mod input;
mod search;
mod selection;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use arboard::Clipboard;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use tracing::{debug, error, info, trace, warn};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, ResizeDirection, Window};

use witty_core::grid::{Grid, RowRef};
use witty_core::pty::{PtyEvent, PtySession};
use witty_core::term::{CursorStyle, MouseEncoding, MouseMode, Terminal};
use witty_font::{Atlas, DirtyRect, FontConfig, FontSet};
use witty_render::{
    COPY_FLASH_DURATION, CopyFlash, CpuRenderer, CursorTrail, DustCell, Frame, FrameBuilder,
    FrameOptions, GpuRenderer, SETTLE_DURATION, SearchBar, Selection, Settling, Titlebar,
    TitlebarButton,
};

use crate::config::{Config, RendererChoice};
use crate::input::{FLAG_EVENT_TYPES, KeyState, Shortcut, encode_key, shortcut};
use crate::search::SearchState;
use crate::selection::selection_text;

const BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// A small cursor hop this soon before a real jump is treated as part of the
/// jump, not as the place the jump started from.
const SMALL_MOVE_GRACE: Duration = Duration::from_millis(80);
/// Animation frame interval while a trail or a settling glyph is moving.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(8);
/// How long a synchronized update may hold the screen before the frame is
/// shown anyway, so a client that dies mid-update cannot freeze the window.
const SYNC_TIMEOUT: Duration = Duration::from_millis(1000);
/// How close in time and space two clicks must be to count as one gesture.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(400);
const MULTI_CLICK_DISTANCE: f64 = 4.0;
/// How often the view scrolls while a selection is dragged past an edge.
const DRAG_SCROLL_INTERVAL: Duration = Duration::from_millis(40);
/// How long a typed character may take to come back from the shell before its
/// pending echo is forgotten.
const ECHO_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum PTY bytes parsed before yielding back to the event loop.
const PTY_BATCH_BYTES: usize = 2 * 1024 * 1024;
/// Maximum number of PTY reads handled in one batch.
const PTY_BATCH_EVENTS: usize = 256;

/// A key just sent to the PTY that the shell is expected to echo back at a
/// known cell.
#[derive(Clone, Copy, Debug)]
struct PendingEcho {
    at: Instant,
    row: usize,
    col: usize,
    /// The typed character, or `None` when a control key was sent: its echo is
    /// whatever the shell draws there, usually caret notation such as `^C`.
    ch: Option<char>,
    /// Contents of the two cells at the cursor before a control key.
    before: [char; 2],
}

/// Logical dimensions of the custom client-side titlebar.
const TITLEBAR_HEIGHT_LOGICAL: f32 = 30.0;
const TITLEBAR_BUTTON_WIDTH_LOGICAL: f32 = 38.0;
const RESIZE_BORDER_LOGICAL: f32 = 6.0;
const TITLEBAR_DBLCLICK: Duration = Duration::from_millis(400);

/// How long an erase streak stays active between consecutive erase keys.
const ERASE_STREAK_WINDOW: Duration = Duration::from_millis(650);
/// Minimum erased characters (in one shot or a streak) before dust triggers.
const ERASE_DUST_THRESHOLD: usize = 4;

/// Which side of the cursor an erase key removes characters from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EraseDirection {
    /// Backspace, Ctrl+W, Ctrl+U, Ctrl+H: erases to the left of the cursor.
    Backward,
    /// Delete: erases a single character at the cursor.
    ForwardChar,
    /// Ctrl+K, Alt+D: erases multiple characters to the right of the cursor.
    ForwardBulk,
}

/// Snapshot of a single cell captured before an erase key is sent.
#[derive(Clone, Copy, Debug)]
struct EraseCell {
    ch: char,
    color: [u8; 3],
    dim: bool,
}

/// Snapshot of the cursor's row taken right before an erase key is sent.
#[derive(Clone, Debug)]
struct PendingErase {
    at: Instant,
    row: usize,
    cursor_col: usize,
    direction: EraseDirection,
    cells: Vec<EraseCell>,
}

/// How often `--perf` prints a window of measurements.
const PERF_REPORT_INTERVAL: Duration = Duration::from_secs(2);
/// A longer gap between frames is idle time, not frame pacing.
const PERF_IDLE_FRAME: Duration = Duration::from_millis(250);
/// Most samples kept per window, so a burst of tiny frames cannot grow memory.
const PERF_MAX_SAMPLES: usize = 8192;

/// Latency and frame-time samples printed by `--perf`.
struct Perf {
    enabled: bool,
    window_started: Instant,
    frames: u32,
    build: Vec<Duration>,
    render: Vec<Duration>,
    intervals: Vec<Duration>,
    input: Vec<Duration>,
    last_frame: Option<Instant>,
}

impl Perf {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            window_started: Instant::now(),
            frames: 0,
            build: Vec::new(),
            render: Vec::new(),
            intervals: Vec::new(),
            input: Vec::new(),
            last_frame: None,
        }
    }

    fn frame(&mut self, at: Instant, build: Duration, render: Duration) {
        if !self.enabled {
            return;
        }
        self.frames += 1;
        if self.build.len() < PERF_MAX_SAMPLES {
            self.build.push(build);
            self.render.push(render);
        }
        if let Some(last) = self.last_frame {
            let interval = at.saturating_duration_since(last);
            if interval <= PERF_IDLE_FRAME && self.intervals.len() < PERF_MAX_SAMPLES {
                self.intervals.push(interval);
            }
        }
        self.last_frame = Some(at);
    }

    /// Key press to the first frame with the shell's response.
    fn input(&mut self, latency: Duration) {
        if self.enabled && self.input.len() < PERF_MAX_SAMPLES {
            self.input.push(latency);
        }
    }

    fn report(&mut self, at: Instant) {
        if !self.enabled || self.frames == 0 {
            return;
        }
        let window = at.saturating_duration_since(self.window_started);
        if window < PERF_REPORT_INTERVAL {
            return;
        }
        let fps = self.frames as f64 / window.as_secs_f64();
        let input_samples = self.input.len();
        let (build_p50, build_p99) = percentiles(std::mem::take(&mut self.build));
        let (render_p50, render_p99) = percentiles(std::mem::take(&mut self.render));
        let (frame_p50, frame_p99) = percentiles(std::mem::take(&mut self.intervals));
        let (input_p50, input_p99) = percentiles(std::mem::take(&mut self.input));
        info!(
            frames = self.frames,
            fps = format!("{fps:.1}"),
            build_p50_us = build_p50,
            build_p99_us = build_p99,
            render_p50_us = render_p50,
            render_p99_us = render_p99,
            frame_p50_us = frame_p50,
            frame_p99_us = frame_p99,
            input_samples,
            input_p50_us = input_p50,
            input_p99_us = input_p99,
            "perf"
        );
        self.frames = 0;
        self.window_started = at;
    }
}

/// Median and 99th percentile in microseconds.
fn percentiles(mut samples: Vec<Duration>) -> (u128, u128) {
    if samples.is_empty() {
        return (0, 0);
    }
    samples.sort_unstable();
    let at = |p: f64| {
        let index = (((samples.len() - 1) as f64) * p).round() as usize;
        samples[index].as_micros()
    };
    (at(0.5), at(0.99))
}

/// What a mouse drag selects, decided by how many clicks started it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectMode {
    Char,
    Word,
    Line,
}

#[derive(Debug)]
enum UserEvent {
    Wake,
    /// Configuration file on disk changed and should be reloaded.
    ConfigChanged,
    /// A drag operation entered or left the window.
    DragHover(bool),
    /// Files were dropped onto the window by the Wayland drag-and-drop
    /// adapter (the X11 backend reports drops through `WindowEvent`).
    DroppedFiles(Vec<PathBuf>),
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,witty=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let perf = args.iter().position(|arg| arg == "--perf");
    let perf = perf.map(|index| args.remove(index)).is_some();
    match args.first().map(String::as_str) {
        Some("config") => return config_tui::run(Config::path()),
        Some("--version" | "-V") => {
            println!("witty {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            print_help();
            return Ok(());
        }
        _ => {}
    }

    let config_path = Config::path();
    let config = Config::load(&config_path);

    let command = if let Some(position) = args
        .iter()
        .position(|arg| arg == "-e" || arg == "--execute")
    {
        let program = args
            .get(position + 1)
            .cloned()
            .ok_or_else(|| anyhow!("-e requires a command to run"))?;
        Some((program, args[position + 2..].to_vec()))
    } else if !args.is_empty() {
        print_help();
        return Ok(());
    } else {
        None
    };

    run_gui(config, config_path, command, perf)
}

fn print_help() {
    println!(
        "witty {version}\n\
         \n\
         USAGE:\n    \
             witty [OPTIONS]\n    \
             witty config\n\
         \n\
         OPTIONS:\n    \
             -e, --execute <COMMAND> [ARGS...]  run a command instead of the shell\n    \
             --perf                             log input latency and frame times\n    \
             -h, --help                         print this help\n    \
             -V, --version                      print the version\n\
         \n\
         CONFIG:\n    \
             {path}\n\
         \n\
         KEY BINDINGS:\n    \
             Ctrl+Shift+C / V     copy, paste\n    \
             Ctrl+Shift+F         search scrollback\n    \
             Ctrl+Shift+Up/Down   previous, next prompt\n    \
             Ctrl+Shift+ +/-      font size\n    \
             Shift+PageUp/Down    scroll\n    \
             Shift+Insert         paste",
        version = env!("CARGO_PKG_VERSION"),
        path = Config::path().display(),
    );
}

fn run_gui(
    config: Config,
    config_path: PathBuf,
    command: Option<(String, Vec<String>)>,
    perf: bool,
) -> Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let mut app = App {
        config,
        config_path,
        command,
        perf,
        proxy,
        state: None,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

struct App {
    config: Config,
    config_path: PathBuf,
    command: Option<(String, Vec<String>)>,
    perf: bool,
    proxy: EventLoopProxy<UserEvent>,
    state: Option<State>,
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }
        match State::new(
            self.config.clone(),
            self.config_path.clone(),
            self.command.clone(),
            self.perf,
            self.proxy.clone(),
            event_loop,
        ) {
            Ok(state) => {
                state.window.request_redraw();
                self.state = Some(state);
            }
            Err(error) => {
                error!("failed to start: {error:#}");
                event_loop.exit();
            }
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // The adapter talks to winit's Wayland display, so it must be torn
        // down before the event loop disconnects it.
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(state) = self.state.as_mut() {
            state.dnd = None;
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        if window_id != state.window.id() {
            return;
        }

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                state.resize(size);
                state.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                state.scale_changed(scale_factor)
            }
            WindowEvent::RedrawRequested => state.redraw(event_loop),
            WindowEvent::KeyboardInput { event, .. } => {
                let flags = state.term.state().keyboard_flags();
                let release =
                    event.state == ElementState::Released && flags & FLAG_EVENT_TYPES != 0;
                if event.state == ElementState::Pressed || release {
                    state.handle_key(event);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                state.modifiers = modifiers.state();
                state.update_hover();
            }
            WindowEvent::CursorMoved { position, .. } => state.cursor_moved(position),
            WindowEvent::CursorLeft { .. } => state.cursor_left(),
            WindowEvent::MouseInput {
                state: element,
                button,
                ..
            } => {
                state.mouse_button(element, button);
            }
            WindowEvent::MouseWheel { delta, .. } => state.wheel(delta),
            WindowEvent::Focused(focused) => {
                state.focused = focused;
                state.blink_on = true;
                state.next_blink = Instant::now() + BLINK_INTERVAL;
                state.update_hover();
                state.window.request_redraw();
            }
            WindowEvent::Ime(Ime::Commit(text)) => state.ime_commit(text),
            WindowEvent::Ime(Ime::Preedit(text, _)) => {
                state.preedit = if text.is_empty() { None } else { Some(text) };
                state.window.request_redraw();
            }
            WindowEvent::Occluded(true) => state.blink_on = false,
            WindowEvent::Occluded(false) => state.blink_on = true,
            WindowEvent::HoveredFile(_) => state.window.set_cursor(CursorIcon::Copy),
            WindowEvent::HoveredFileCancelled => state.window.set_cursor(CursorIcon::Text),
            WindowEvent::DroppedFile(path) => {
                state.window.set_cursor(CursorIcon::Text);
                state.drop_paths(std::slice::from_ref(&path));
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        match event {
            // Parse as soon as the reader wakes up. Rendering still happens on
            // the compositor's schedule; waiting for `RedrawRequested` before
            // touching the PTY made throughput follow the frame rate.
            UserEvent::Wake => {
                state.pty_activity = true;
                state.drain_pty();
            }
            UserEvent::ConfigChanged => {
                state.reload_config();
            }
            UserEvent::DragHover(hover) => {
                state.window.set_cursor(if hover {
                    CursorIcon::Copy
                } else {
                    CursorIcon::Text
                });
            }
            UserEvent::DroppedFiles(paths) => {
                state.window.set_cursor(CursorIcon::Text);
                state.drop_paths(&paths);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        if state.exit_requested {
            event_loop.exit();
            return;
        }
        // Sampling the foreground process group here keeps it independent of
        // redraws: a compositor can stop delivering frame callbacks while the
        // window is hidden.
        #[cfg(unix)]
        state.check_foreground();
        if state.pty_activity || state.pty_pending {
            state.pty_activity = false;
            state.window.request_redraw();
        }

        let now = Instant::now();
        // Animations are paced here instead of asking for another redraw from
        // inside `redraw`, which the compositor would serve as fast as it can.
        let animating = !state.settling.is_empty()
            || !state.dust.is_empty()
            || state.copy_flash.is_some()
            || state.scroll_offset_px != 0.0
            || state.trail.rendering;
        let mut wake = None;
        if animating {
            if now >= state.next_animation_frame {
                state.window.request_redraw();
                state.next_animation_frame = now + ANIMATION_INTERVAL;
            }
            wake = Some(state.next_animation_frame);
        }
        // A synchronized update that never ends must still get a frame once
        // the timeout passes.
        if let Some(started) = state.sync_started_at
            && !state.sync_expired
        {
            let due = started + SYNC_TIMEOUT;
            if now >= due {
                state.window.request_redraw();
            } else {
                wake = Some(wake.map_or(due, |at: Instant| at.min(due)));
            }
        }
        // Keep scrolling while a selection is dragged past an edge.
        if state.selecting && state.drag_scroll != 0 {
            if now >= state.next_drag_scroll {
                state.drag_scroll_step();
                state.next_drag_scroll = now + DRAG_SCROLL_INTERVAL;
            }
            wake = Some(wake.map_or(state.next_drag_scroll, |at: Instant| {
                at.min(state.next_drag_scroll)
            }));
        }
        // A trail waits for the cursor to settle after an explicit placement;
        // wake up when that wait is over instead of delaying the trail until
        // the next keypress.
        if state.trail.target_due {
            let due = state.trail.settled_at + Duration::from_millis(state.config.cursor_trail);
            if now >= due {
                state.window.request_redraw();
            } else {
                wake = Some(wake.map_or(due, |at: Instant| at.min(due)));
            }
        }
        if state.config.cursor_blink && state.focused {
            if now >= state.next_blink {
                state.blink_on = !state.blink_on;
                state.next_blink = now + BLINK_INTERVAL;
                state.window.request_redraw();
            }
            wake = Some(wake.map_or(state.next_blink, |at: Instant| at.min(state.next_blink)));
        }
        match wake {
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

enum Renderer {
    Gpu(Box<GpuRenderer>),
    Cpu(CpuRenderer),
}

fn create_renderer(config: &Config, window: Arc<Window>, atlas: &Atlas) -> Result<Renderer> {
    let choice = std::env::var("WITTY_RENDERER")
        .ok()
        .and_then(|value| RendererChoice::parse(&value))
        .unwrap_or(config.renderer);

    if choice == RendererChoice::Cpu {
        info!("using the software renderer");
        return CpuRenderer::new(window)
            .map(Renderer::Cpu)
            .map_err(|error| anyhow!("failed to create the software renderer: {error}"));
    }

    match GpuRenderer::new(window.clone(), atlas) {
        Ok(gpu) => Ok(Renderer::Gpu(Box::new(gpu))),
        Err(error) if choice == RendererChoice::Gpu => {
            Err(anyhow!("failed to create the Vulkan renderer: {error:#}"))
        }
        Err(error) => {
            warn!("Vulkan renderer unavailable ({error:#}); falling back to software");
            CpuRenderer::new(window)
                .map(Renderer::Cpu)
                .map_err(|error| anyhow!("failed to create the software renderer: {error}"))
        }
    }
}

/// winit 0.30 does not implement `wl_data_device` drag-and-drop on Wayland,
/// so witty drives the protocol itself on the existing display connection.
#[cfg(all(unix, not(target_os = "macos")))]
fn create_dnd(
    window: &Window,
    event_loop: &ActiveEventLoop,
    proxy: EventLoopProxy<UserEvent>,
) -> Option<dnd::WaylandDnd> {
    debug!("drag-and-drop: initialising");
    let display = match event_loop.display_handle() {
        Ok(handle) => match handle.as_raw() {
            RawDisplayHandle::Wayland(display) => display.display.as_ptr(),
            _ => {
                debug!("drag-and-drop: not a Wayland display");
                return None;
            }
        },
        Err(error) => {
            debug!("drag-and-drop disabled: {error}");
            return None;
        }
    };
    let surface = match window.window_handle() {
        Ok(handle) => match handle.as_raw() {
            RawWindowHandle::Wayland(window) => window.surface.as_ptr(),
            _ => {
                debug!("drag-and-drop: not a Wayland surface");
                return None;
            }
        },
        Err(error) => {
            debug!("drag-and-drop disabled: {error}");
            return None;
        }
    };
    dnd::WaylandDnd::new(display, surface, proxy)
}

impl Renderer {
    fn render(
        &mut self,
        frame: &Frame,
        atlas: &Atlas,
        atlas_dirty: Option<DirtyRect>,
    ) -> Result<()> {
        match self {
            Renderer::Gpu(gpu) => gpu.render(frame, atlas, atlas_dirty),
            Renderer::Cpu(cpu) => cpu
                .render(frame, atlas)
                .map_err(|error| anyhow!("software renderer failed: {error}")),
        }
    }

    fn reset_atlas(&mut self) {
        if let Renderer::Gpu(gpu) = self {
            gpu.reset_atlas();
        }
    }

    fn notify_resized(&mut self) {
        if let Renderer::Gpu(gpu) = self {
            gpu.notify_resized();
        }
    }
}

struct State {
    window: Arc<Window>,
    config: Config,
    /// Font size from the config; `Ctrl+Shift+0` returns to it.
    base_font_size: f32,
    config_path: PathBuf,
    #[cfg(target_os = "linux")]
    _config_watcher: Option<config_watch::ConfigWatcher>,
    fonts: FontSet,
    frame_builder: FrameBuilder,
    renderer: Renderer,
    #[cfg(all(unix, not(target_os = "macos")))]
    dnd: Option<dnd::WaylandDnd>,
    term: Terminal,
    pty: Option<PtySession>,
    #[cfg(unix)]
    shell_pgrp: Option<u32>,
    /// Process group that entered the alternate screen, when it is not the
    /// shell's own.
    #[cfg(unix)]
    alt_owner: Option<u32>,
    padding: f32,
    last_size: PhysicalSize<u32>,
    perf_frames: u32,
    perf_build: Duration,
    perf_render: Duration,
    /// Rolling measurements for `--perf`.
    perf: Perf,
    /// When the last key was sent, and whether output arrived since.
    key_sent_at: Option<Instant>,
    key_answered: bool,
    ime_area: Option<(f64, f64, u32, u32)>,
    pty_pending: bool,
    pty_activity: bool,
    exit_requested: bool,
    selection: Option<Selection>,
    /// The granularity of the selection and the cell it started from.
    select_mode: SelectMode,
    select_anchor: (usize, usize),
    /// The last left click, for recognizing double and triple clicks.
    last_click: Option<(Instant, PhysicalPosition<f64>)>,
    click_count: u8,
    /// Which way the view scrolls while the pointer is past an edge during a
    /// selection drag, and when it should scroll next.
    drag_scroll: i32,
    next_drag_scroll: Instant,
    selecting: bool,
    mouse_pos: PhysicalPosition<f64>,
    /// The SGR code of the button held down, if any.
    mouse_button_down: Option<u8>,
    modifiers: ModifiersState,
    preedit: Option<String>,
    search: SearchState,
    last_search_refresh: Option<Instant>,
    search_stale: bool,
    clipboard: Option<Clipboard>,
    focused: bool,
    blink_on: bool,
    next_blink: Instant,
    next_animation_frame: Instant,
    /// When the current synchronized update started, if one is in progress.
    sync_started_at: Option<Instant>,
    /// The update outlived `SYNC_TIMEOUT`; frames are shown until it ends.
    sync_expired: bool,
    title: String,
    /// Glyphs the user typed that are still settling into place.
    settling: Vec<Settling>,
    /// Erased cells dissolving into dust particles.
    dust: Vec<DustCell>,
    /// Soft bloom over a just-copied selection.
    copy_flash: Option<CopyFlash>,
    dust_seed: u32,
    /// The echo of the key that was sent last.
    pending_echo: Option<PendingEcho>,
    /// Row snapshot taken before an erase key was sent.
    pending_erase: Option<PendingErase>,
    erase_streak: usize,
    erase_streak_at: Option<Instant>,
    /// The cursor trail, advanced once per frame.
    trail: TrailState,
    /// OSC 8 link highlighted under the pointer, or 0.
    hover_link: u32,
    /// Hovered button in the custom CSD titlebar, if any.
    hover_titlebar: Option<TitlebarButton>,
    /// Last click on the empty titlebar area, for double-click maximize.
    last_titlebar_click: Option<Instant>,
    /// Visual pixel offset that decays to 0 for smooth scrolling.
    scroll_offset_px: f32,
    last_scroll_offset: usize,
    last_visible_start: usize,
    scroll_anim_at: Instant,
    last_cursor: CursorIcon,
}

impl State {
    fn new(
        config: Config,
        config_path: PathBuf,
        command: Option<(String, Vec<String>)>,
        perf: bool,
        proxy: EventLoopProxy<UserEvent>,
        event_loop: &ActiveEventLoop,
    ) -> Result<Self> {
        let attributes = Window::default_attributes()
            .with_title("witty")
            .with_inner_size(LogicalSize::new(
                config.window.width as f64,
                config.window.height as f64,
            ))
            .with_min_inner_size(LogicalSize::new(320.0, 200.0));
        let attributes = attributes.with_decorations(false);

        let window = Arc::new(event_loop.create_window(attributes)?);
        window.set_ime_allowed(true);
        window.set_cursor(CursorIcon::Text);

        let scale = window.scale_factor() as f32;
        let fonts = build_fonts(&config, scale)?;
        let padding = config.window.padding as f32 * scale;
        let top_inset = if config.window.decorations {
            TITLEBAR_HEIGHT_LOGICAL * scale
        } else {
            0.0
        };
        let (cols, rows) = compute_grid(window.inner_size(), &fonts, padding, top_inset);

        let mut term = Terminal::new(cols, rows, config.scrollback);
        term.state_mut().palette = config.palette();
        let metrics = fonts.metrics();
        let cell_width = metrics.width.round().max(1.0) as u32;
        let cell_height = metrics.height.round().max(1.0) as u32;
        term.state_mut().set_cell_size(cell_width, cell_height);

        let (program, args) = command.unwrap_or_else(|| (config.shell_program(), Vec::new()));
        // Bring the renderer up before the shell starts producing output, so a
        // slow Vulkan initialization cannot stall the first PTY batches.
        let renderer = create_renderer(&config, window.clone(), fonts.atlas())?;

        #[cfg(all(unix, not(target_os = "macos")))]
        let dnd = create_dnd(&window, event_loop, proxy.clone());

        #[cfg(target_os = "linux")]
        let _config_watcher = {
            let watch_proxy = proxy.clone();
            config_watch::ConfigWatcher::start(config_path.clone(), move || {
                let _ = watch_proxy.send_event(UserEvent::ConfigChanged);
            })
        };

        let pty = PtySession::spawn(
            &program,
            &args,
            cols as u16,
            rows as u16,
            (cols as u32 * cell_width) as u16,
            (rows as u32 * cell_height) as u16,
            move || {
                let _ = proxy.send_event(UserEvent::Wake);
            },
        )
        .with_context(|| format!("failed to spawn {program}"))?;

        #[cfg(unix)]
        let shell_pgrp = pty.shell_pgrp();

        let clipboard = match Clipboard::new() {
            Ok(clipboard) => Some(clipboard),
            Err(error) => {
                warn!("clipboard unavailable: {error}");
                None
            }
        };

        info!(
            cols,
            rows,
            scale,
            font = fonts.family(),
            gpu = matches!(renderer, Renderer::Gpu(_)),
            "witty started"
        );

        Ok(Self {
            base_font_size: config.font.size,
            window,
            config,
            config_path,
            #[cfg(target_os = "linux")]
            _config_watcher,
            fonts,
            frame_builder: FrameBuilder::new(),
            renderer,
            #[cfg(all(unix, not(target_os = "macos")))]
            dnd,
            term,
            pty: Some(pty),
            #[cfg(unix)]
            shell_pgrp,
            #[cfg(unix)]
            alt_owner: None,
            padding,
            last_size: PhysicalSize::new(0, 0),
            perf_frames: 0,
            perf_build: Duration::ZERO,
            perf_render: Duration::ZERO,
            perf: Perf::new(perf),
            key_sent_at: None,
            key_answered: false,
            ime_area: None,
            pty_pending: false,
            pty_activity: false,
            exit_requested: false,
            selection: None,
            select_mode: SelectMode::Char,
            select_anchor: (0, 0),
            last_click: None,
            click_count: 0,
            drag_scroll: 0,
            next_drag_scroll: Instant::now(),
            selecting: false,
            mouse_pos: PhysicalPosition::new(0.0, 0.0),
            mouse_button_down: None,
            modifiers: ModifiersState::empty(),
            preedit: None,
            search: SearchState::default(),
            last_search_refresh: None,
            search_stale: false,
            clipboard,
            focused: true,
            blink_on: true,
            settling: Vec::new(),
            dust: Vec::new(),
            copy_flash: None,
            dust_seed: 1,
            pending_echo: None,
            pending_erase: None,
            erase_streak: 0,
            erase_streak_at: None,
            trail: TrailState::new(Instant::now()),
            hover_link: 0,
            hover_titlebar: None,
            last_titlebar_click: None,
            scroll_offset_px: 0.0,
            last_scroll_offset: 0,
            last_visible_start: 0,
            scroll_anim_at: Instant::now(),
            last_cursor: CursorIcon::Text,
            next_blink: Instant::now() + BLINK_INTERVAL,
            next_animation_frame: Instant::now(),
            sync_started_at: None,
            sync_expired: false,
            title: String::new(),
        })
    }

    fn rows(&self) -> usize {
        self.term.state().active_grid().rows
    }

    fn cols(&self) -> usize {
        self.term.state().active_grid().cols
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        if size == self.last_size {
            return;
        }
        self.last_size = size;
        self.renderer.notify_resized();

        // Sixel and kitty images are laid out in cells, so the terminal needs
        // the current cell size in pixels.
        let metrics = self.fonts.metrics();
        let cell_width = metrics.width.round().max(1.0) as u32;
        let cell_height = metrics.height.round().max(1.0) as u32;
        self.term.state_mut().set_cell_size(cell_width, cell_height);

        let (cols, rows) = compute_grid(size, &self.fonts, self.padding, self.titlebar_height());
        if cols != self.cols() || rows != self.rows() {
            self.term.resize(cols, rows);
            self.trail.reset();
            if let Some(pty) = &mut self.pty
                && let Err(error) = pty.resize(
                    cols as u16,
                    rows as u16,
                    (cols as u32 * cell_width) as u16,
                    (rows as u32 * cell_height) as u16,
                )
            {
                warn!("failed to resize pty: {error}");
            }
            debug!(cols, rows, "grid resized");
        }
    }

    fn scale_changed(&mut self, scale_factor: f64) {
        let scale = scale_factor as f32;
        match build_fonts(&self.config, scale) {
            Ok(fonts) => {
                self.fonts = fonts;
                self.padding = self.config.window.padding as f32 * scale;
                self.renderer.reset_atlas();
                self.last_size = PhysicalSize::new(0, 0);
                self.resize(self.window.inner_size());
                self.window.request_redraw();
            }
            Err(error) => warn!("failed to reload fonts after scale change: {error:#}"),
        }
    }

    fn rebuild_fonts(&mut self) {
        let scale = self.window.scale_factor() as f32;
        match build_fonts(&self.config, scale) {
            Ok(fonts) => {
                self.fonts = fonts;
                self.padding = self.config.window.padding as f32 * scale;
                self.renderer.reset_atlas();
                self.last_size = PhysicalSize::new(0, 0);
                self.resize(self.window.inner_size());
                self.window.request_redraw();
            }
            Err(error) => warn!("failed to rebuild fonts: {error:#}"),
        }
    }

    fn reload_config(&mut self) {
        let mut next = match Config::try_load(&self.config_path) {
            Ok(config) => config,
            Err(error) => {
                warn!(
                    %error,
                    path = %self.config_path.display(),
                    "failed to reload config, keeping current settings"
                );
                return;
            }
        };

        let new_base_font_size = next.font.size;
        next.font.size = resolve_reloaded_font_size(
            self.config.font.size,
            self.base_font_size,
            new_base_font_size,
        );

        if next == self.config && (new_base_font_size - self.base_font_size).abs() < f32::EPSILON {
            return;
        }

        self.base_font_size = new_base_font_size;

        if next.shell != self.config.shell
            || next.renderer != self.config.renderer
            || next.window.width != self.config.window.width
            || next.window.height != self.config.window.height
        {
            info!(
                "config changes to shell, renderer, or initial window size take effect after restart"
            );
        }

        let fonts_changed = next.font != self.config.font;
        let layout_changed = next.window.padding != self.config.window.padding
            || next.window.decorations != self.config.window.decorations;
        let colors_changed = next.colors != self.config.colors;
        let scrollback_changed = next.scrollback != self.config.scrollback;
        let blink_changed = next.cursor_blink != self.config.cursor_blink;
        let trail_disabled = next.cursor_trail == 0 && self.config.cursor_trail != 0;
        let dust_disabled = !next.erase_dust && self.config.erase_dust;
        let bloom_disabled = !next.copy_bloom && self.config.copy_bloom;
        let smooth_scroll_disabled = !next.smooth_scroll && self.config.smooth_scroll;

        self.config = next;

        if colors_changed {
            let palette = self.config.palette();
            let state = self.term.state_mut();
            state.palette = palette;
            state.dirty = true;
        }
        if scrollback_changed {
            self.term
                .state_mut()
                .set_scrollback_limit(self.config.scrollback);
        }
        if blink_changed {
            self.blink_on = true;
            self.next_blink = Instant::now() + BLINK_INTERVAL;
        }
        if trail_disabled {
            self.trail.reset();
        }
        if dust_disabled {
            self.dust.clear();
            self.pending_erase = None;
        }
        if bloom_disabled {
            self.copy_flash = None;
        }
        if smooth_scroll_disabled {
            self.scroll_offset_px = 0.0;
        }
        if !self.config.window.decorations {
            self.hover_titlebar = None;
        }

        if fonts_changed {
            self.rebuild_fonts();
        } else if layout_changed {
            let scale = self.window.scale_factor() as f32;
            self.padding = self.config.window.padding as f32 * scale;
            self.last_size = PhysicalSize::new(0, 0);
            self.resize(self.window.inner_size());
            self.window.request_redraw();
        } else {
            self.window.request_redraw();
        }

        info!(path = %self.config_path.display(), "config reloaded");
    }

    fn drain_pty(&mut self) -> bool {
        let parse_started = Instant::now();
        let mut received = false;
        let mut exited = false;
        let mut bytes = 0;
        let mut events = 0;
        let mut pending = false;

        while let Some(pty) = self.pty.as_ref() {
            if bytes >= PTY_BATCH_BYTES || events >= PTY_BATCH_EVENTS {
                pending = true;
                break;
            }
            let Some(event) = pty.try_recv() else {
                break;
            };
            events += 1;
            match event {
                PtyEvent::Data(data) => {
                    bytes += data.len();
                    self.term.advance(&data);
                    pty.recycle(data);
                    received = true;
                }
                PtyEvent::Exit => {
                    exited = true;
                    break;
                }
                PtyEvent::Error(error) => {
                    error!("pty read error: {error}");
                    exited = true;
                    break;
                }
            }
        }
        self.pty_pending = pending;

        if received && self.key_sent_at.is_some() {
            self.key_answered = true;
        }

        if received {
            self.collect_echo();
            self.collect_erase();
            trace!(
                bytes,
                events,
                parse_us = parse_started.elapsed().as_micros(),
                pending,
                "pty batch"
            );
            let responses = self.term.take_responses();
            for response in responses {
                self.write_pty(&response);
            }
            if let Some(text) = self.term.state_mut().take_clipboard() {
                self.set_clipboard(text);
            }
            if self.term.state_mut().take_bell() {
                debug!("bell");
            }
            if self.search.active {
                self.refresh_search_throttled();
            }

            // A shell that reports its directory with OSC 7 and sets no title
            // gets the directory in the window title.
            let state = self.term.state();
            let title = if state.title.is_empty() {
                state.cwd().unwrap_or("")
            } else {
                state.title.as_str()
            };
            if !title.is_empty() && title != self.title {
                let owned = title.to_string();
                self.window.set_title(&format!("{owned} — witty"));
                self.title = owned;
            }
        }

        if exited {
            info!("shell exited");
            self.exit_requested = true;
        }

        received || pending || exited
    }

    /// What the shell is expected to echo for the key that is about to be
    /// sent, if it is a key the user pressed rather than a program event.
    fn echo_for(&self, event: &KeyEvent, modifiers: ModifiersState) -> Option<PendingEcho> {
        let state = self.term.state();
        let (col, row) = state.cursor_position()?;
        let grid = state.active_grid();
        if row >= grid.rows || col >= grid.cols {
            return None;
        }
        let ch = typed_char(event.text.as_deref(), modifiers);
        // Ctrl+letter and Ctrl+symbol make the shell draw caret notation such
        // as `^C`, so those two cells are compared with their contents.
        let caret = ch.is_none()
            && modifiers.control_key()
            && !modifiers.alt_key()
            && !modifiers.super_key();
        if ch.is_none() && !caret {
            return None;
        }
        let before = if caret {
            [
                grid.cell(col, row).ch,
                grid.cell((col + 1).min(grid.cols - 1), row).ch,
            ]
        } else {
            ['\0'; 2]
        };
        Some(PendingEcho {
            at: Instant::now(),
            row,
            col,
            ch,
            before,
        })
    }

    /// Animate the glyphs the shell echoed back where the cursor was when the
    /// key was typed.
    fn collect_echo(&mut self) {
        let Some(pending) = self.pending_echo else {
            return;
        };
        if pending.at.elapsed() > ECHO_TIMEOUT {
            self.pending_echo = None;
            return;
        }
        if self.term.state().scroll_offset != 0 {
            return;
        }
        let landed = echoed_glyphs(&pending, self.term.state().active_grid());
        if landed.is_empty() {
            return;
        }
        self.pending_echo = None;
        for (col, ch) in landed {
            self.push_settling(pending.row, col, ch);
        }
    }

    /// Snapshot the cursor's row when an erase key is pressed on the main
    /// screen so we can detect which characters disappeared.
    fn erase_for(&self, event: &KeyEvent, modifiers: ModifiersState) -> Option<PendingErase> {
        if !self.config.erase_dust {
            return None;
        }
        let state = self.term.state();
        if state.alt_active || state.scroll_offset != 0 || modifiers.super_key() {
            return None;
        }
        let direction = match &event.logical_key {
            Key::Named(NamedKey::Backspace) => Some(EraseDirection::Backward),
            Key::Named(NamedKey::Delete) => Some(EraseDirection::ForwardChar),
            Key::Character(s) if modifiers.control_key() && !modifiers.alt_key() => {
                match s.as_str() {
                    "w" | "W" | "u" | "U" | "h" | "H" => Some(EraseDirection::Backward),
                    "k" | "K" => Some(EraseDirection::ForwardBulk),
                    _ => None,
                }
            }
            Key::Character(s) if modifiers.alt_key() && !modifiers.control_key() => {
                match s.as_str() {
                    "d" | "D" => Some(EraseDirection::ForwardBulk),
                    _ => None,
                }
            }
            _ => None,
        };
        let direction = direction?;
        let grid = state.active_grid();
        let row = grid.cursor.y.min(grid.rows.saturating_sub(1));
        let cursor_col = grid.cursor.x.min(grid.cols);
        let palette = &state.palette;
        let cells = (0..grid.cols)
            .map(|col| {
                let cell = grid.cell(col, row);
                EraseCell {
                    ch: cell.ch,
                    color: palette.resolve_fg(cell.fg),
                    dim: cell.attrs.dim,
                }
            })
            .collect();
        Some(PendingErase {
            at: Instant::now(),
            row,
            cursor_col,
            direction,
            cells,
        })
    }

    /// Turn erased characters into drifting dust once the user erases enough
    /// text in one shot or in a rapid streak.
    fn collect_erase(&mut self) {
        let Some(ref pending) = self.pending_erase else {
            return;
        };
        if pending.at.elapsed() > ECHO_TIMEOUT {
            self.pending_erase = None;
            return;
        }
        let state = self.term.state();
        if state.alt_active || state.scroll_offset != 0 {
            return;
        }
        let grid = state.active_grid();
        if pending.row >= grid.rows {
            self.pending_erase = None;
            return;
        }
        let after_row = grid.cursor.y.min(grid.rows.saturating_sub(1));
        let after_col = grid.cursor.x.min(grid.cols);
        let after_chars: Vec<char> = (0..grid.cols)
            .map(|col| grid.cell(col, pending.row).ch)
            .collect();
        let erased = collect_erased_cells(
            pending.direction,
            pending.row,
            pending.cursor_col,
            after_row,
            after_col,
            &pending.cells,
            &after_chars,
        );
        if erased.is_empty() {
            return;
        }
        let row = pending.row;
        self.pending_erase = None;

        let now = Instant::now();
        if self
            .erase_streak_at
            .is_some_and(|t| now.saturating_duration_since(t) <= ERASE_STREAK_WINDOW)
        {
            self.erase_streak += erased.len();
        } else {
            self.erase_streak = erased.len();
        }
        self.erase_streak_at = Some(now);

        if self.erase_streak >= ERASE_DUST_THRESHOLD {
            const MAX_DUST_CELLS: usize = 160;
            let bulk = erased.len() > 1;
            for (idx, (col, color)) in erased.into_iter().rev().enumerate() {
                self.dust_seed = self.dust_seed.wrapping_add(1);
                let delay = if bulk {
                    Duration::from_millis((idx as u64 * 14).min(180))
                } else {
                    Duration::ZERO
                };
                self.dust.push(DustCell {
                    row,
                    col,
                    color,
                    start: now,
                    delay,
                    seed: self.dust_seed,
                });
            }
            if self.dust.len() > MAX_DUST_CELLS {
                let drop = self.dust.len() - MAX_DUST_CELLS;
                self.dust.drain(..drop);
            }
        }
    }

    /// Advance the cursor trail by one frame.
    fn update_cursor_trail(&mut self) {
        let now = Instant::now();
        let state = self.term.state();
        let cursor = state
            .modes
            .cursor_visible
            .then(|| state.cursor_position())
            .flatten();
        let target = cursor
            .map(|(col, row)| self.cursor_corners(col, row))
            .unwrap_or([[0.0; 2]; 4]);
        let positioned = state.cursor_positioned;
        let settings = TrailSettings {
            dwell: Duration::from_millis(self.config.cursor_trail),
            threshold: self.config.cursor_trail_start_threshold,
            decay: self.config.cursor_trail_decay,
        };
        self.trail
            .update(now, cursor, target, positioned, &settings);
    }

    /// The cursor shape as four corners in cell units, in kitty's order:
    /// top-right, bottom-right, bottom-left, top-left.
    fn cursor_corners(&self, col: usize, row: usize) -> [[f32; 2]; 4] {
        let metrics = self.fonts.metrics();
        let (x, y) = (col as f32, row as f32);
        let (right, bottom) = match self.term.state().modes.cursor_style {
            CursorStyle::Block => (x + 1.0, y + 1.0),
            CursorStyle::Beam => (x + 2.0 / metrics.width, y + 1.0),
            CursorStyle::Underline => (x + 1.0, y + 1.0 - 2.0 / metrics.height),
        };
        [[right, y], [right, bottom], [x, bottom], [x, y]]
    }

    /// Start the settle animation for one cell, replacing an older one so a
    /// quickly retyped cell does not finish too early.
    fn push_settling(&mut self, row: usize, col: usize, ch: char) {
        self.settling
            .retain(|settling| settling.row != row || settling.col != col);
        self.settling.push(Settling {
            row,
            col,
            ch,
            start: Instant::now(),
        });
    }

    /// Track which foreground job owns the alternate screen and recover from a
    /// job that died without restoring it.
    ///
    /// When the shell owns the terminal again while the alternate screen is
    /// still active, the job that entered it is gone (killed, crashed or
    /// suspended) and its screen is stale. This is an invariant rather than a
    /// one-shot transition check, so it also holds when the app never saw the
    /// switch, for example while the window was hidden and the compositor
    /// stopped delivering frames.
    #[cfg(unix)]
    fn check_foreground(&mut self) {
        if !self.term.state().alt_active && self.alt_owner.is_none() {
            return;
        }
        let Some(shell) = self.shell_pgrp else {
            return;
        };
        let Some(pty) = self.pty.as_ref() else {
            return;
        };
        let Some(current) = pty.foreground_pgrp() else {
            return;
        };
        if track_alt_owner(
            self.term.state().alt_active,
            shell,
            current,
            &mut self.alt_owner,
        ) {
            debug!(
                shell,
                "the shell owns the terminal but the alternate screen is still active; restoring the main screen"
            );
            self.term.state_mut().leave_alt_after_foreground_exit();
            self.window.request_redraw();
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(unix)]
        self.check_foreground();
        self.drain_pty();
        // Under a flood, parse several batches before presenting a frame:
        // each present waits for vsync, and intermediate screens are not
        // useful when the child is far ahead.
        let parse_until = Instant::now() + Duration::from_millis(16);
        while self.pty_pending && Instant::now() < parse_until {
            self.drain_pty();
        }

        // A synchronized update is meant to be shown as a whole: keep the
        // last presented frame on screen until the client ends the update,
        // unless it holds it too long.
        let now = Instant::now();
        if self.term.state().modes.sync_output {
            let started = *self.sync_started_at.get_or_insert(now);
            if !self.sync_expired && now.saturating_duration_since(started) >= SYNC_TIMEOUT {
                self.sync_expired = true;
            }
            if !self.sync_expired {
                return;
            }
        } else {
            self.sync_started_at = None;
            self.sync_expired = false;
        }

        if self.search_stale && !self.pty_pending && self.search.active {
            self.refresh_search();
        }

        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            if self.exit_requested {
                event_loop.exit();
            }
            return;
        }
        self.resize(size);
        // Output and scrolling move the cells under a stationary pointer.
        self.update_hover();

        self.update_cursor_trail();
        self.settling
            .retain(|settling| settling.start.elapsed() < SETTLE_DURATION);
        self.dust
            .retain(|dust| dust.start.elapsed() < dust.total_duration());
        if self
            .copy_flash
            .is_some_and(|f| f.start.elapsed() >= COPY_FLASH_DURATION)
        {
            self.copy_flash = None;
        }

        // Smooth scroll: convert user-initiated scroll jumps into a decaying
        // pixel offset. When output pushes new lines while scrolled up,
        // `scroll_offset` grows alongside `scrollback.len()` so `visible_start`
        // does not move; checking both avoids spurious jiggle.
        let cur_scroll = self.term.state().scroll_offset;
        let cur_visible_start = self.term.state().visible_start();
        if !self.config.smooth_scroll || self.term.state().alt_active {
            self.scroll_offset_px = 0.0;
            self.last_scroll_offset = cur_scroll;
            self.last_visible_start = cur_visible_start;
        } else {
            let cell_h = self.fonts.metrics().height.max(1.0);
            if cur_scroll != self.last_scroll_offset && cur_visible_start != self.last_visible_start
            {
                let delta = cur_scroll as isize - self.last_scroll_offset as isize;
                let max_px = cell_h * 4.0;
                self.scroll_offset_px =
                    (self.scroll_offset_px - delta as f32 * cell_h).clamp(-max_px, max_px);
            }
            self.last_scroll_offset = cur_scroll;
            self.last_visible_start = cur_visible_start;
            let dt = now
                .saturating_duration_since(self.scroll_anim_at)
                .as_secs_f32()
                .min(0.05);
            self.scroll_anim_at = now;
            if self.scroll_offset_px != 0.0 {
                self.scroll_offset_px *= (-dt / 0.055).exp();
                if self.scroll_offset_px.abs() < 0.35 {
                    self.scroll_offset_px = 0.0;
                }
            }
        }

        let build_started = Instant::now();
        let frame = {
            let bar_text = self.search.active.then(|| self.search.bar_text());
            let titlebar_h = self.titlebar_height();
            let titlebar_bw = self.titlebar_button_width();
            let opts = FrameOptions {
                padding: [self.padding, self.padding + titlebar_h],
                cursor_visible: self.focused && self.blink_on,
                selection: self.selection,
                highlights: &self.search.matches,
                preedit: self.preedit.as_deref(),
                search: bar_text.as_deref().map(|text| SearchBar { text }),
                titlebar: (titlebar_h > 0.0).then_some(Titlebar {
                        title: self.title.as_str(),
                        height: titlebar_h,
                        button_width: titlebar_bw,
                        focused: self.focused,
                        hovered: self.hover_titlebar,
                    },
                ),
                settling: &self.settling,
                dust: &self.dust,
                copy_flash: self.copy_flash,
                cursor_trail: self.trail.rendering.then_some(CursorTrail {
                    corners: self.trail.corners,
                }),
                hover_link: self.hover_link,
                blink_on: self.blink_on,
                scroll_offset_px: self.scroll_offset_px,
            };
            self.frame_builder.build(
                &mut self.fonts,
                self.term.state(),
                size.width,
                size.height,
                &opts,
            )
        };
        let build_time = build_started.elapsed();

        let atlas_dirty = self.fonts.take_atlas_dirty();
        let render_started = Instant::now();
        let render_result = self
            .renderer
            .render(&frame, self.fonts.atlas(), atlas_dirty);
        let render_time = render_started.elapsed();

        let presented = Instant::now();
        self.perf.frame(presented, build_time, render_time);
        if let Some(sent) = self.key_sent_at {
            let latency = presented.saturating_duration_since(sent);
            if self.key_answered && latency <= ECHO_TIMEOUT {
                self.perf.input(latency);
                self.key_sent_at = None;
                self.key_answered = false;
            } else if latency > ECHO_TIMEOUT {
                // The shell did not answer within the echo window, so this
                // was not an interactive round trip.
                self.key_sent_at = None;
                self.key_answered = false;
            }
        }
        self.perf.report(presented);

        self.perf_frames += 1;
        self.perf_build += build_time;
        self.perf_render += render_time;
        if self.perf_frames >= 120 {
            debug!(
                frames = self.perf_frames,
                quads = frame.quads.len(),
                avg_build_us = self.perf_build.as_micros() / self.perf_frames as u128,
                avg_render_us = self.perf_render.as_micros() / self.perf_frames as u128,
                "frame stats"
            );
            self.perf_frames = 0;
            self.perf_build = Duration::ZERO;
            self.perf_render = Duration::ZERO;
        }

        if let Err(error) = render_result {
            warn!("{error:#}; switching to software rendering");
            match CpuRenderer::new(self.window.clone()) {
                Ok(mut cpu) => match cpu.render(&frame, self.fonts.atlas()) {
                    Ok(()) => self.renderer = Renderer::Cpu(cpu),
                    Err(error) => {
                        error!("software rendering failed: {error}; keeping the GPU renderer")
                    }
                },
                Err(error) => error!("failed to create the software renderer: {error}"),
            }
        }

        self.update_ime_cursor();

        if self.exit_requested {
            event_loop.exit();
        }
    }

    fn update_ime_cursor(&mut self) {
        let Some((col, row)) = self.term.state().cursor_position() else {
            return;
        };
        let metrics = self.fonts.metrics();
        let area = (
            (self.padding + col as f32 * metrics.width) as f64,
            (self.padding + self.titlebar_height() + row as f32 * metrics.height) as f64,
            metrics.width.max(1.0) as u32,
            metrics.height.max(1.0) as u32,
        );
        // Avoid a compositor round trip on every frame; some compositors
        // answer an unchanged cursor rectangle with an IME event, which
        // would otherwise turn redraws into a busy loop.
        if self.ime_area == Some(area) {
            return;
        }
        self.ime_area = Some(area);
        self.window.set_ime_cursor_area(
            PhysicalPosition::new(area.0, area.1),
            PhysicalSize::new(area.2, area.3),
        );
    }

    fn write_pty(&mut self, bytes: &[u8]) {
        if let Some(pty) = &mut self.pty
            && let Err(error) = pty.write(bytes)
        {
            warn!("failed to write to pty: {error}");
        }
    }

    fn set_clipboard(&mut self, text: String) {
        if let Some(clipboard) = self.clipboard.as_mut()
            && let Err(error) = clipboard.set_text(text)
        {
            warn!("failed to set clipboard: {error}");
        }
    }

    fn paste(&mut self) {
        let Some(clipboard) = self.clipboard.as_mut() else {
            warn!("paste requested but the clipboard is unavailable");
            return;
        };
        // Only text travels through the PTY. Images stay on the clipboard for
        // the child to read itself: TUIs such as opencode read image/png from
        // the Wayland clipboard when they see Ctrl+V (0x16).
        let text = clipboard.get_text().unwrap_or_default();
        if text.is_empty() {
            debug!("clipboard has no text; leaving images to the child");
            return;
        }
        debug!(chars = text.chars().count(), "clipboard text read");
        self.paste_text(&text);
    }

    /// Send text to the child the same way a paste does, honouring bracketed
    /// paste mode. Dropped file paths go through this path too.
    fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = self.term.state().modes.bracketed_paste;
        let mut data = Vec::with_capacity(normalized.len() + 12);
        if bracketed {
            data.extend_from_slice(b"\x1b[200~");
        }
        data.extend_from_slice(normalized.as_bytes());
        if bracketed {
            data.extend_from_slice(b"\x1b[201~");
        }
        self.term.state_mut().reset_scroll();
        self.write_pty(&data);
        self.window.request_redraw();
    }

    /// Insert dropped paths as shell-escaped arguments, followed by a space.
    fn drop_paths(&mut self, paths: &[PathBuf]) {
        let mut text = String::new();
        for path in paths {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&shell_quote(&path.to_string_lossy()));
        }
        if text.is_empty() {
            return;
        }
        text.push(' ');
        self.paste_text(&text);
    }

    fn copy_selection(&mut self) {
        let Some(selection) = self.selection else {
            return;
        };
        let text = selection_text(self.term.state(), selection);
        if !text.is_empty() {
            if self.config.copy_bloom {
                self.copy_flash = Some(CopyFlash {
                    selection,
                    start: Instant::now(),
                });
                self.window.request_redraw();
            }
            debug!(chars = text.chars().count(), "copying selection");
            self.set_clipboard(text);
        }
    }

    fn zoom(&mut self, delta: f32) {
        let next = (self.config.font.size + delta).clamp(6.0, 72.0);
        if (next - self.config.font.size).abs() < f32::EPSILON {
            return;
        }
        self.config.font.size = next;
        self.rebuild_fonts();
    }

    fn scroll_view(&mut self, lines: isize) {
        let state = self.term.state_mut();
        if lines > 0 {
            state.scroll_up_view(lines as usize);
        } else {
            state.scroll_down_view((-lines) as usize);
        }
        self.window.request_redraw();
    }

    /// Scroll so the previous or next OSC 133 prompt is at the top.
    fn jump_prompt(&mut self, direction: isize) {
        let state = self.term.state();
        let history = state.history_len();
        let anchor = if state.scroll_offset == 0 {
            (history + state.active_grid().cursor.y) as i64
        } else {
            state.visible_start() as i64
        };
        let target = if direction < 0 {
            state
                .prompt_marks()
                .iter()
                .rev()
                .find(|mark| !mark.command && mark.row < anchor)
                .map(|mark| mark.row)
        } else {
            state
                .prompt_marks()
                .iter()
                .find(|mark| !mark.command && mark.row > anchor)
                .map(|mark| mark.row)
        };
        let Some(row) = target else {
            return;
        };
        let offset = if row >= history as i64 {
            0
        } else {
            (history as i64 - row) as usize
        };
        self.term.state_mut().scroll_offset = offset.min(history);
        self.window.request_redraw();
    }

    fn refresh_search(&mut self) {
        self.last_search_refresh = Some(Instant::now());
        self.search_stale = false;
        self.search.update(self.term.state());
        if !self.search.matches.is_empty() {
            let term = self.term.state_mut();
            self.search.scroll_to_current(term);
        }
    }

    /// Refresh at most every 120 ms while output is flooding in; the trailing
    /// update happens in `redraw` once the PTY queue drains.
    fn refresh_search_throttled(&mut self) {
        if self
            .last_search_refresh
            .is_some_and(|last| last.elapsed() < Duration::from_millis(120))
        {
            self.search_stale = true;
            return;
        }
        self.refresh_search();
    }

    fn handle_key(&mut self, event: KeyEvent) {
        let modifiers = self.modifiers;
        let ctrl = modifiers.control_key();
        let shift = modifiers.shift_key();
        let released = event.state == ElementState::Released;

        if ctrl && shift {
            debug!(
                physical = ?event.physical_key,
                logical = ?event.logical_key,
                repeat = event.repeat,
                "ctrl+shift key"
            );
        }

        if !released && self.search.active {
            self.handle_search_key(&event, shift);
            return;
        }

        // Match shortcuts against the physical key. On a Russian layout the
        // logical key for Ctrl+Shift+C is `С`, so matching the produced
        // character used to fall through and type it into the shell instead.
        if !released && let Some(shortcut) = shortcut(event.physical_key, modifiers) {
            // Copy/paste/search must not fire on every auto-repeat tick;
            // zooming intentionally repeats while the key is held.
            if event.repeat && !matches!(shortcut, Shortcut::ZoomIn | Shortcut::ZoomOut) {
                return;
            }
            match shortcut {
                Shortcut::Copy => self.copy_selection(),
                Shortcut::Paste => self.paste(),
                Shortcut::Search => {
                    self.search.begin();
                    self.window.request_redraw();
                }
                Shortcut::ZoomIn => self.zoom(1.0),
                Shortcut::ZoomOut => self.zoom(-1.0),
                Shortcut::ZoomReset => {
                    self.config.font.size = self.base_font_size;
                    self.rebuild_fonts();
                }
                Shortcut::PreviousPrompt => self.jump_prompt(-1),
                Shortcut::NextPrompt => self.jump_prompt(1),
            }
            return;
        }

        if shift && !released {
            match event.logical_key {
                Key::Named(NamedKey::PageUp) => {
                    let rows = self.rows();
                    self.scroll_view(rows as isize);
                    return;
                }
                Key::Named(NamedKey::PageDown) => {
                    let rows = self.rows();
                    self.scroll_view(-(rows as isize));
                    return;
                }
                Key::Named(NamedKey::Insert) => {
                    self.paste();
                    return;
                }
                _ => {}
            }
        }

        if ctrl && shift && !released {
            match event.logical_key {
                Key::Named(NamedKey::Home) => {
                    let history = self.term.state().history_len();
                    self.term.state_mut().scroll_offset = history;
                    self.window.request_redraw();
                    return;
                }
                Key::Named(NamedKey::End) => {
                    self.term.state_mut().reset_scroll();
                    self.window.request_redraw();
                    return;
                }
                _ => {}
            }
        }

        let state = self.term.state();
        let application_cursor = state.modes.application_cursor;
        let flags = state.keyboard_flags();
        let key_state = if released {
            KeyState::Release
        } else if event.repeat {
            KeyState::Repeat
        } else {
            KeyState::Press
        };
        if let Some(bytes) = encode_key(&event, modifiers, application_cursor, flags, key_state) {
            self.term.state_mut().reset_scroll();
            if !released {
                // Only keys the user pressed settle: the shell echoes the
                // character (or caret notation for a control key) at the
                // cursor, and those glyphs animate once they land there.
                self.pending_echo = self.echo_for(&event, modifiers);
                self.pending_erase = self.erase_for(&event, modifiers);
                self.key_sent_at = self.pending_echo.map(|pending| pending.at);
                self.key_answered = false;
            }
            self.write_pty(&bytes);
            self.window.request_redraw();
        }
    }

    fn handle_search_key(&mut self, event: &KeyEvent, shift: bool) {
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.search.close();
                self.term.state_mut().reset_scroll();
            }
            Key::Named(NamedKey::Enter) => {
                if shift {
                    self.search.previous(self.term.state_mut());
                } else {
                    self.search.next(self.term.state_mut());
                }
            }
            Key::Named(NamedKey::ArrowUp) => self.search.previous(self.term.state_mut()),
            Key::Named(NamedKey::ArrowDown) => self.search.next(self.term.state_mut()),
            Key::Named(NamedKey::Backspace) => {
                self.search.query.pop();
                self.refresh_search();
            }
            Key::Character(text) if !self.modifiers.control_key() && !self.modifiers.alt_key() => {
                self.search.query.push_str(text);
                self.refresh_search();
            }
            _ => {}
        }
        self.window.request_redraw();
    }

    fn ime_commit(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if self.search.active {
            self.search.query.push_str(&text);
            self.refresh_search();
        } else {
            self.term.state_mut().reset_scroll();
            self.write_pty(text.as_bytes());
        }
        self.window.request_redraw();
    }

    fn titlebar_height(&self) -> f32 {
        if self.config.window.decorations && self.window.fullscreen().is_none() {
            TITLEBAR_HEIGHT_LOGICAL * self.window.scale_factor() as f32
        } else {
            0.0
        }
    }

    fn titlebar_button_width(&self) -> f32 {
        TITLEBAR_BUTTON_WIDTH_LOGICAL * self.window.scale_factor() as f32
    }

    fn titlebar_button_at(&self, position: PhysicalPosition<f64>) -> Option<TitlebarButton> {
        let h = self.titlebar_height() as f64;
        if h <= 0.0 || position.y < 0.0 || position.y >= h {
            return None;
        }
        let w = self.window.inner_size().width as f64;
        let bw = self.titlebar_button_width() as f64;
        if position.x >= w - bw && position.x <= w {
            Some(TitlebarButton::Close)
        } else if position.x >= w - bw * 2.0 && position.x < w - bw {
            Some(TitlebarButton::Maximize)
        } else if position.x >= w - bw * 3.0 && position.x < w - bw * 2.0 {
            Some(TitlebarButton::Minimize)
        } else {
            None
        }
    }

    fn resize_direction_at(&self, position: PhysicalPosition<f64>) -> Option<ResizeDirection> {
        if !self.config.window.decorations
            || self.window.is_maximized()
            || self.window.fullscreen().is_some()
        {
            return None;
        }
        let border = (RESIZE_BORDER_LOGICAL * self.window.scale_factor() as f32) as f64;
        let size = self.window.inner_size();
        let w = size.width as f64;
        let h = size.height as f64;
        let left = position.x < border;
        let right = position.x >= w - border;
        let top = position.y < border;
        let bottom = position.y >= h - border;
        match (left, right, top, bottom) {
            (true, _, true, _) => Some(ResizeDirection::NorthWest),
            (_, true, true, _) => Some(ResizeDirection::NorthEast),
            (true, _, _, true) => Some(ResizeDirection::SouthWest),
            (_, true, _, true) => Some(ResizeDirection::SouthEast),
            (true, _, _, _) => Some(ResizeDirection::West),
            (_, true, _, _) => Some(ResizeDirection::East),
            (_, _, true, _) => Some(ResizeDirection::North),
            (_, _, _, true) => Some(ResizeDirection::South),
            _ => None,
        }
    }

    fn screen_cell(&self, position: PhysicalPosition<f64>) -> (usize, usize) {
        let metrics = self.fonts.metrics();
        let col = ((position.x as f32 - self.padding) / metrics.width).floor();
        let row =
            ((position.y as f32 - self.padding - self.titlebar_height()) / metrics.height).floor();
        let col = (col.max(0.0) as usize).min(self.cols().saturating_sub(1));
        let row = (row.max(0.0) as usize).min(self.rows().saturating_sub(1));
        (col, row)
    }

    fn history_cell(&self, position: PhysicalPosition<f64>) -> (usize, usize) {
        let (col, row) = self.screen_cell(position);
        (self.term.state().visible_start() + row, col)
    }

    /// Update the selection while dragging, extending it by characters,
    /// words or whole lines depending on how the drag started.
    fn drag_select(&mut self, position: PhysicalPosition<f64>) {
        let height = self.window.inner_size().height as f32;
        let top = self.padding + self.titlebar_height();
        let bottom = (height - self.padding).max(top + 1.0);
        self.drag_scroll = if position.y < top as f64 {
            1
        } else if position.y > bottom as f64 {
            -1
        } else {
            0
        };
        let cell = self.history_cell(position);
        self.update_selection(cell);
    }

    fn update_selection(&mut self, cell: (usize, usize)) {
        let selection = match self.select_mode {
            SelectMode::Char => Selection {
                start: self.select_anchor,
                end: cell,
            },
            SelectMode::Word => {
                let anchor = self.word_range(self.select_anchor.0, self.select_anchor.1);
                let current = self.word_range(cell.0, cell.1);
                if anchor.start <= current.start {
                    Selection {
                        start: anchor.start,
                        end: current.end,
                    }
                } else {
                    Selection {
                        start: current.start,
                        end: anchor.end,
                    }
                }
            }
            SelectMode::Line => {
                let (first, last) = if self.select_anchor.0 <= cell.0 {
                    (self.select_anchor.0, cell.0)
                } else {
                    (cell.0, self.select_anchor.0)
                };
                let start = (first, self.line_range(first).start.1);
                let end = (last, self.line_range(last).end.1);
                Selection { start, end }
            }
        };
        if self.selection != Some(selection) {
            self.selection = Some(selection);
            self.window.request_redraw();
        }
    }

    /// Scroll one line while the pointer is held past the top or bottom edge.
    fn drag_scroll_step(&mut self) {
        if !self.selecting || self.drag_scroll == 0 {
            return;
        }
        self.scroll_view(self.drag_scroll as isize);
        let cell = self.history_cell(self.mouse_pos);
        self.update_selection(cell);
    }

    /// The word under a cell, using kitty's word characters.
    fn word_range(&self, row: usize, col: usize) -> Selection {
        match self.term.state().history_row(row) {
            Some(line) => word_selection(line, row, col, self.cols()),
            None => Selection {
                start: (row, col),
                end: (row, col),
            },
        }
    }

    /// The text range of a line, trimmed like kitty's triple click.
    fn line_range(&self, row: usize) -> Selection {
        match self.term.state().history_row(row) {
            Some(line) => line_selection(line, row, self.cols()),
            None => Selection {
                start: (row, 0),
                end: (row, 0),
            },
        }
    }

    fn set_cursor_icon(&mut self, icon: CursorIcon) {
        if self.last_cursor != icon {
            self.last_cursor = icon;
            self.window.set_cursor(icon);
        }
    }

    fn cursor_moved(&mut self, position: PhysicalPosition<f64>) {
        debug!(x = position.x, y = position.y, "cursor moved");
        let resize_dir = self.resize_direction_at(position);
        let prev_tb = self.hover_titlebar;
        self.hover_titlebar = if resize_dir.is_some() {
            None
        } else {
            self.titlebar_button_at(position)
        };
        if self.hover_titlebar != prev_tb {
            self.window.request_redraw();
        }
        if !self.selecting {
            if let Some(dir) = resize_dir {
                let icon = match dir {
                    ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
                    ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
                    ResizeDirection::NorthEast | ResizeDirection::SouthWest => {
                        CursorIcon::NeswResize
                    }
                    ResizeDirection::NorthWest | ResizeDirection::SouthEast => {
                        CursorIcon::NwseResize
                    }
                };
                self.set_cursor_icon(icon);
            } else if position.y < self.titlebar_height() as f64 {
                self.set_cursor_icon(if self.hover_titlebar.is_some() {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Default
                });
            } else {
                self.set_cursor_icon(if self.hover_link != 0 {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Text
                });
            }
        }
        self.mouse_pos = position;
        self.update_hover();

        if self.selecting {
            self.drag_select(position);
            return;
        }

        if position.y < self.titlebar_height() as f64 {
            return;
        }

        let mode = self.term.state().modes.mouse_mode;
        if let Some(button) = motion_report(mode, self.mouse_button_down)
            && !self.modifiers.shift_key()
        {
            self.report_mouse(button, true, true);
        }
    }

    /// Highlight the OSC 8 link under the pointer while Ctrl is held.
    fn update_hover(&mut self) {
        let in_chrome = self.mouse_pos.y < self.titlebar_height() as f64
            || self.resize_direction_at(self.mouse_pos).is_some();
        let link = if !in_chrome && self.focused && self.modifiers.control_key() {
            let (col, row) = self.screen_cell(self.mouse_pos);
            self.term.state().visible_row(row).get(col).link
        } else {
            0
        };
        if link == self.hover_link {
            return;
        }
        self.hover_link = link;
        if !in_chrome {
            self.set_cursor_icon(if link == 0 {
                CursorIcon::Text
            } else {
                CursorIcon::Pointer
            });
        }
        self.window.request_redraw();
    }

    fn link_under_pointer(&self) -> Option<String> {
        let (col, row) = self.screen_cell(self.mouse_pos);
        let state = self.term.state();
        let id = state.visible_row(row).get(col).link;
        state.hyperlink(id).map(str::to_owned)
    }

    /// Open a link from the program's output. A URI that starts with `-`
    /// would reach the opener as an option, so it is rejected.
    fn open_link(&self, uri: &str) {
        if uri.is_empty() || uri.starts_with('-') || uri.chars().any(char::is_control) {
            return;
        }
        match std::process::Command::new("xdg-open").arg(uri).spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(error) => warn!("cannot open {uri}: {error}"),
        }
    }

    fn cursor_left(&mut self) {
        let changed = self.hover_titlebar.take().is_some() || self.hover_link != 0;
        self.hover_link = 0;
        self.set_cursor_icon(CursorIcon::Text);
        if changed {
            self.window.request_redraw();
        }
    }

    fn mouse_button(&mut self, element: ElementState, button: MouseButton) {
        debug!(?element, ?button, "mouse button");
        let pressed = element == ElementState::Pressed;
        let code = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };

        let in_titlebar = self.mouse_pos.y < self.titlebar_height() as f64;
        if pressed && button == MouseButton::Right && in_titlebar {
            self.window.show_window_menu(self.mouse_pos);
            return;
        }

        if pressed && button == MouseButton::Left {
            if let Some(dir) = self.resize_direction_at(self.mouse_pos) {
                let _ = self.window.drag_resize_window(dir);
                return;
            }
            if in_titlebar {
                match self.titlebar_button_at(self.mouse_pos) {
                    Some(TitlebarButton::Minimize) => self.window.set_minimized(true),
                    Some(TitlebarButton::Maximize) => {
                        self.window.set_maximized(!self.window.is_maximized());
                    }
                    Some(TitlebarButton::Close) => {
                        self.exit_requested = true;
                        self.window.request_redraw();
                    }
                    None => {
                        let now = Instant::now();
                        if self
                            .last_titlebar_click
                            .is_some_and(|t| now.saturating_duration_since(t) <= TITLEBAR_DBLCLICK)
                        {
                            self.last_titlebar_click = None;
                            self.window.set_maximized(!self.window.is_maximized());
                        } else {
                            self.last_titlebar_click = Some(now);
                            let _ = self.window.drag_window();
                        }
                    }
                }
                return;
            }
        }

        if !pressed && in_titlebar && self.mouse_button_down.is_none() {
            return;
        }

        self.mouse_button_down = if pressed { Some(code) } else { None };

        // Ctrl+click opens a link even when the program tracks the mouse.
        if pressed
            && button == MouseButton::Left
            && self.modifiers.control_key()
            && let Some(uri) = self.link_under_pointer()
        {
            self.open_link(&uri);
            return;
        }

        let mode = self.term.state().modes.mouse_mode;
        let shift = self.modifiers.shift_key();
        if mode != MouseMode::Off && !shift {
            self.report_mouse(code, pressed, false);
            return;
        }

        match (button, pressed) {
            (MouseButton::Left, true) => {
                let now = Instant::now();
                let repeated = self.last_click.is_some_and(|(at, position)| {
                    now.saturating_duration_since(at) <= MULTI_CLICK_INTERVAL
                        && (self.mouse_pos.x - position.x).abs() <= MULTI_CLICK_DISTANCE
                        && (self.mouse_pos.y - position.y).abs() <= MULTI_CLICK_DISTANCE
                });
                self.click_count = if repeated {
                    self.click_count % 3 + 1
                } else {
                    1
                };
                self.last_click = Some((now, self.mouse_pos));
                self.select_mode = match self.click_count {
                    2 => SelectMode::Word,
                    3 => SelectMode::Line,
                    _ => SelectMode::Char,
                };
                let cell = self.history_cell(self.mouse_pos);
                self.select_anchor = cell;
                let selection = match self.select_mode {
                    SelectMode::Char => Selection {
                        start: cell,
                        end: cell,
                    },
                    SelectMode::Word => self.word_range(cell.0, cell.1),
                    SelectMode::Line => self.line_range(cell.0),
                };
                self.selection = Some(selection);
                self.selecting = true;
                self.drag_scroll = 0;
                self.next_drag_scroll = now;
                self.window.request_redraw();
            }
            (MouseButton::Left, false) => {
                if self.selecting {
                    self.selecting = false;
                    self.drag_scroll = 0;
                    if let Some(selection) = self.selection {
                        // A single click on one cell is not a selection; a
                        // double click on a one-character word is.
                        if self.select_mode == SelectMode::Char && selection.start == selection.end
                        {
                            self.selection = None;
                        } else if self.config.copy_on_select {
                            self.copy_selection();
                        }
                    }
                    self.window.request_redraw();
                }
            }
            (MouseButton::Middle, true) => self.paste(),
            _ => {}
        }
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => (y * 3.0).round() as i32,
            MouseScrollDelta::PixelDelta(position) => {
                (position.y / self.fonts.metrics().height.max(1.0) as f64).round() as i32
            }
        };
        if lines == 0 {
            return;
        }

        let mode = self.term.state().modes.mouse_mode;
        let shift = self.modifiers.shift_key();
        if mode == MouseMode::Off && !shift {
            let state = self.term.state();
            if state.alt_active && state.modes.alternate_scroll {
                // Pagers and editors that do not track the mouse still read
                // the wheel as arrow keys, as xterm and foot do.
                let key = if lines > 0 { b'A' } else { b'B' };
                let sequence: &[u8] = if state.modes.application_cursor {
                    &[0x1b, b'O', key]
                } else {
                    &[0x1b, b'[', key]
                };
                for _ in 0..lines.unsigned_abs().min(10) {
                    self.write_pty(sequence);
                }
                return;
            }
        }
        if mode == MouseMode::Off || shift {
            self.scroll_view(lines as isize);
        } else {
            let button = if lines > 0 { 64 } else { 65 };
            for _ in 0..lines.abs().min(10) {
                self.report_mouse(button, true, false);
            }
        }
    }

    fn report_mouse(&mut self, button: u8, pressed: bool, motion: bool) {
        let (col, row) = self.screen_cell(self.mouse_pos);
        let x = col as u32 + 1;
        let y = row as u32 + 1;

        let mut code = button;
        if motion {
            code |= 32;
        }
        if self.modifiers.shift_key() {
            code |= 4;
        }
        if self.modifiers.alt_key() {
            code |= 8;
        }
        if self.modifiers.control_key() {
            code |= 16;
        }

        let encoding = self.term.state().modes.mouse_encoding;
        let sequence = match encoding {
            MouseEncoding::Sgr => {
                let terminator = if pressed { 'M' } else { 'm' };
                format!("\x1b[<{code};{x};{y}{terminator}").into_bytes()
            }
            MouseEncoding::X10 => {
                if !pressed {
                    code = 3;
                }
                vec![
                    0x1b,
                    b'[',
                    b'M',
                    32u8.saturating_add(code.min(95)),
                    32u8.saturating_add(x.min(223) as u8),
                    32u8.saturating_add(y.min(223) as u8),
                ]
            }
        };
        self.write_pty(&sequence);
    }
}

fn collect_erased_cells(
    direction: EraseDirection,
    before_row: usize,
    before_col: usize,
    after_row: usize,
    after_col: usize,
    before: &[EraseCell],
    after: &[char],
) -> Vec<(usize, [u8; 3])> {
    let is_blank = |ch: char| ch == ' ' || ch == '\0';
    match direction {
        EraseDirection::Backward => {
            if after_row == before_row && after_col < before_col {
                // Only characters between the new and old cursor positions were
                // erased. Anything to the right of `before_col` (such as shell
                // autosuggestions) is ignored, and a new autosuggestion painted
                // at `after_col..before_col` does not hide the erased text.
                let end = before_col.min(before.len());
                (after_col.min(end)..end)
                    .filter_map(|col| {
                        let cell = before[col];
                        (!is_blank(cell.ch)).then_some((col, cell.color))
                    })
                    .collect()
            } else if after_row < before_row {
                // Wrapped command line stepped back onto the previous row.
                let end = before_col.min(before.len()).min(after.len());
                (0..end)
                    .filter_map(|col| {
                        let cell = before[col];
                        (!is_blank(cell.ch) && is_blank(after[col])).then_some((col, cell.color))
                    })
                    .collect()
            } else {
                Vec::new()
            }
        }
        EraseDirection::ForwardChar => {
            let start = before_col.min(before.len()).min(after.len());
            let end = before.len().min(after.len());
            let erased: Vec<(usize, [u8; 3])> = (start..end)
                .filter_map(|col| {
                    let cell = before[col];
                    (!cell.dim && !is_blank(cell.ch) && is_blank(after[col]))
                        .then_some((col, cell.color))
                })
                .collect();
            // A single Delete removes at most one character; multiple cells
            // disappearing at once means the shell cleared an autosuggestion.
            if erased.len() == 1 {
                erased
            } else {
                Vec::new()
            }
        }
        EraseDirection::ForwardBulk => {
            let start = before_col.min(before.len()).min(after.len());
            let end = before.len().min(after.len());
            (start..end)
                .filter_map(|col| {
                    let cell = before[col];
                    (!cell.dim && !is_blank(cell.ch) && is_blank(after[col]))
                        .then_some((col, cell.color))
                })
                .collect()
        }
    }
}

fn resolve_reloaded_font_size(current_size: f32, old_base: f32, new_base: f32) -> f32 {
    if (new_base - old_base).abs() >= f32::EPSILON {
        new_base
    } else {
        current_size
    }
}

fn build_fonts(config: &Config, scale: f32) -> Result<FontSet> {
    FontSet::new(&FontConfig {
        family: config.font.family.clone(),
        size: config.font.size * scale,
        line_height: config.font.line_height,
        ligatures: config.font.ligatures,
    })
    .map_err(|error| anyhow!("failed to load fonts: {error}"))
}

fn compute_grid(
    size: PhysicalSize<u32>,
    fonts: &FontSet,
    padding: f32,
    top_inset: f32,
) -> (usize, usize) {
    let metrics = fonts.metrics();
    let width = (size.width as f32 - padding * 2.0).max(metrics.width.max(1.0));
    let height = (size.height as f32 - padding * 2.0 - top_inset).max(metrics.height.max(1.0));
    let cols = (width / metrics.width.max(1.0)).floor().max(1.0) as usize;
    let rows = (height / metrics.height.max(1.0)).floor().max(1.0) as usize;
    (cols, rows)
}

/// Remember which process group entered the alternate screen and report
/// whether that screen is now stale.
///
/// Returns `true` when a job owned the alternate screen and the shell has the
/// terminal back, meaning the job is gone (killed, crashed or suspended).
/// Without a recorded owner the screen was entered by a program running in the
/// shell's own process group, as with `witty -e htop`, and must be left alone.
#[cfg(unix)]
fn track_alt_owner(alt_active: bool, shell: u32, current: u32, owner: &mut Option<u32>) -> bool {
    if !alt_active {
        *owner = None;
        return false;
    }
    if current != shell {
        *owner = Some(current);
        return false;
    }
    owner.take().is_some()
}

/// The glyphs a key's echo landed on: the typed character itself, or the cells
/// of a control key's caret notation.
fn echoed_glyphs(pending: &PendingEcho, grid: &Grid) -> Vec<(usize, char)> {
    if pending.row >= grid.rows || pending.col >= grid.cols {
        return Vec::new();
    }
    match pending.ch {
        Some(ch) => (grid.cell(pending.col, pending.row).ch == ch)
            .then_some(vec![(pending.col, ch)])
            .unwrap_or_default(),
        None => pending
            .before
            .iter()
            .enumerate()
            .filter_map(|(offset, before)| {
                let col = pending.col + offset;
                let cell = grid.cell(col, pending.row);
                (col < grid.cols && !cell.ch.is_whitespace() && cell.ch != *before)
                    .then_some((col, cell.ch))
            })
            .collect(),
    }
}

/// The word under a cell, using kitty's word characters.
fn word_selection(line: RowRef<'_>, row: usize, col: usize, cols: usize) -> Selection {
    if cols == 0 {
        return Selection {
            start: (row, col),
            end: (row, col),
        };
    }
    let mut col = col.min(cols - 1);
    // A double-width character is clicked through its second half.
    while col > 0 && line.get(col).continuation {
        col -= 1;
    }
    if !word_cell(line, col, cols) {
        return Selection {
            start: (row, col),
            end: (row, col),
        };
    }
    let mut start = col;
    while start > 0 && word_cell(line, start - 1, cols) {
        start -= 1;
    }
    // Start on the base cell of a wide character, never its second half.
    while start > 0 && line.get(start).continuation {
        start -= 1;
    }
    let mut end = col;
    while end + 1 < cols && word_cell(line, end + 1, cols) {
        end += 1;
    }
    if end + 1 < cols && line.get(end + 1).continuation {
        end += 1;
    }
    Selection {
        start: (row, start),
        end: (row, end),
    }
}

/// The text range of a line, trimmed like kitty's triple click.
fn line_selection(line: RowRef<'_>, row: usize, cols: usize) -> Selection {
    if cols == 0 {
        return Selection {
            start: (row, 0),
            end: (row, 0),
        };
    }
    let blank = |x: usize| {
        let cell = line.get(x);
        cell.ch.is_whitespace() || cell.ch == '\0'
    };
    let mut start = 0;
    while start < cols && blank(start) {
        start += 1;
    }
    if start == cols {
        return Selection {
            start: (row, 0),
            end: (row, 0),
        };
    }
    let mut end = cols - 1;
    while end > start && blank(end) {
        end -= 1;
    }
    Selection {
        start: (row, start),
        end: (row, end),
    }
}

/// Whether a cell is part of a word for double-click selection. This is
/// kitty's default set of word characters, plus `:` before `//` so that URLs
/// stay whole.
fn word_cell(line: RowRef<'_>, x: usize, cols: usize) -> bool {
    let cell = line.get(x);
    if cell.continuation {
        return true;
    }
    let ch = cell.ch;
    if ch.is_alphanumeric() || "@-./_~?&=%+#".contains(ch) {
        return true;
    }
    ch == ':' && x + 2 < cols && line.get(x + 1).ch == '/' && line.get(x + 2).ch == '/'
}

/// Ease the trail's corners toward the cursor, as kitty does.
///
/// Every corner closes a fixed fraction of its distance per frame, so the
/// motion is an exponential ease-out. The decay time of each corner depends
/// on how much it leads the movement: the leading edge races ahead and the
/// trailing edge catches up, which is what stretches the shape into a trail.
/// The button code for a motion report, or `None` when the mode does not
/// report motion.
///
/// Button 3 means "no button held". While a button is down its own code is
/// reported instead, which is how applications tell a drag from a hover and
/// extend their own selection.
fn motion_report(mode: MouseMode, held: Option<u8>) -> Option<u8> {
    match mode {
        MouseMode::Off | MouseMode::Click => None,
        // 1002 reports motion only while a button is held.
        MouseMode::Drag => held,
        // 1003 reports all motion.
        MouseMode::Motion => Some(held.unwrap_or(3)),
    }
}

/// The cursor trail's state, advanced once per frame.
///
/// The trail is the cursor's own shape, stretched from where the cursor was
/// to where it is now and eased into place corner by corner. A trail starts
/// only after the client has left the cursor alone for `dwell`, so the
/// constant cursor hopping of a TUI repaint never smears. While that dwell
/// gate is closed the origin follows the cursor: otherwise it would stay at
/// the position where the client last stopped, and the next trail would fly
/// in from there instead of following the cursor.
struct TrailSettings {
    /// How long the client must leave the cursor alone before a trail starts.
    dwell: Duration,
    /// The smallest jump, in cells, that trails.
    threshold: usize,
    /// The fastest and slowest catch-up times.
    decay: [f32; 2],
}

struct TrailState {
    /// The four corners in cell units, in kitty's order: top-right,
    /// bottom-right, bottom-left, top-left.
    corners: [[f32; 2]; 4],
    /// Where the corners are easing toward.
    target: [[f32; 2]; 4],
    /// Whether the corners are far enough from the target to be drawn.
    rendering: bool,
    /// Where the cursor was when the last frame was built.
    last_cursor: Option<(usize, usize)>,
    /// The value of the terminal's placement counter last seen, so a new
    /// placement restarts the dwell gate.
    last_positioned: u64,
    /// When the client last placed the cursor; the dwell gate for starting
    /// a trail.
    settled_at: Instant,
    /// When the trail was last advanced.
    updated_at: Instant,
    /// Whether the target still has to follow the cursor once the dwell gate
    /// opens.
    target_due: bool,
    /// Whether the dwell gate was open on the previous frame.
    rested: bool,
    /// The position before the last small move, and when it happened. `clear`
    /// prints a newline and then homes the cursor, so the real jump started
    /// one line above where the trail would otherwise begin.
    before_small_move: [[f32; 2]; 4],
    small_move_at: Instant,
}

impl TrailState {
    fn new(now: Instant) -> Self {
        Self {
            corners: [[0.0; 2]; 4],
            target: [[0.0; 2]; 4],
            rendering: false,
            last_cursor: None,
            last_positioned: 0,
            settled_at: now,
            updated_at: now,
            target_due: false,
            rested: true,
            before_small_move: [[0.0; 2]; 4],
            small_move_at: now,
        }
    }

    fn reset(&mut self) {
        *self = Self::new(Instant::now());
    }

    fn snap(&mut self, target: [[f32; 2]; 4], now: Instant) {
        self.corners = target;
        self.target = target;
        self.rendering = false;
        self.target_due = false;
        self.settled_at = now;
        self.updated_at = now;
        self.before_small_move = target;
        self.small_move_at = now;
    }

    /// Advance one frame. `target` is the cursor's quad in cell units.
    fn update(
        &mut self,
        now: Instant,
        cursor: Option<(usize, usize)>,
        target: [[f32; 2]; 4],
        positioned: u64,
        settings: &TrailSettings,
    ) {
        let Some(cursor) = cursor else {
            self.rendering = false;
            self.last_cursor = None;
            self.target_due = false;
            return;
        };

        let first = self.last_cursor.is_none();
        self.last_cursor = Some(cursor);
        if first {
            // Nothing to animate from on the first sight of the cursor, but
            // remember where the client put it so the next frame does not
            // mistake that placement for a new one.
            self.last_positioned = positioned;
            self.snap(target, now);
            return;
        }

        if positioned != self.last_positioned {
            self.last_positioned = positioned;
            self.settled_at = now;
            self.target_due = true;
        }
        let rested = now.saturating_duration_since(self.settled_at) >= settings.dwell;

        if !self.rendering {
            if !rested {
                // The client is placing the cursor explicitly. The first
                // placement after a rest keeps the old position as the
                // origin, so a real jump still trails; the rest of a burst
                // follows the cursor, so a later trail cannot start from a
                // position the cursor left long ago.
                self.corners = if self.rested {
                    // A newline right before `clear` moved the cursor one
                    // line down. Start the real jump above that hop.
                    if now.saturating_duration_since(self.small_move_at) <= SMALL_MOVE_GRACE {
                        self.before_small_move
                    } else {
                        self.target
                    }
                } else {
                    target
                };
                self.target = target;
                self.rested = rested;
                self.updated_at = now;
                return;
            }
            self.target = target;
            let dx = (self.corners[0][0] - target[0][0]).abs().round();
            let dy = (self.corners[0][1] - target[0][1]).abs().round();
            if dx > settings.threshold as f32 || dy > settings.threshold as f32 {
                // Start at full stretch: this frame shows the whole distance
                // and the corners close on the next one.
                self.rendering = true;
                self.rested = rested;
                self.updated_at = now;
                return;
            }
            if self.corners != target {
                self.before_small_move = self.corners;
                self.small_move_at = now;
            }
            self.corners = target;
            self.rested = rested;
            self.updated_at = now;
            return;
        }

        // A running trail keeps following the cursor while it is free to
        // move. Once the client starts placing it again, the target stays
        // where it was and the trail finishes its course.
        if rested {
            self.target = target;
        }
        let dt = now.saturating_duration_since(self.updated_at).as_secs_f32();
        self.updated_at = now;
        ease_trail(
            &mut self.corners,
            &self.target,
            dt,
            settings.decay[0],
            settings.decay[1],
        );
        // Half a cell away is close enough: the cursor covers the rest.
        self.rendering = self
            .corners
            .iter()
            .zip(self.target)
            .any(|(corner, target)| {
                (corner[0] - target[0]).abs() >= 0.5 || (corner[1] - target[1]).abs() >= 0.5
            });
        if !self.rendering {
            // A finished trail must not leave its corners behind while the
            // cursor has already moved on, or the next trail would start
            // from there.
            self.corners = self.target;
        }
        self.rested = rested;
    }
}

fn ease_trail(corners: &mut [[f32; 2]; 4], target: &[[f32; 2]; 4], dt: f32, fast: f32, slow: f32) {
    let center = [
        (target[0][0] + target[2][0]) * 0.5,
        (target[0][1] + target[2][1]) * 0.5,
    ];
    let diagonal = ((target[0][0] - target[2][0]).powi(2) + (target[0][1] - target[2][1]).powi(2))
        .sqrt()
        * 0.5;
    if diagonal <= f32::EPSILON {
        *corners = *target;
        return;
    }

    let mut delta = [[0.0f32; 2]; 4];
    let mut dot = [0.0f32; 4];
    for i in 0..4 {
        delta[i] = [target[i][0] - corners[i][0], target[i][1] - corners[i][1]];
        let length = (delta[i][0].powi(2) + delta[i][1].powi(2)).sqrt();
        if length < 1e-6 {
            continue;
        }
        dot[i] = (delta[i][0] * (target[i][0] - center[0])
            + delta[i][1] * (target[i][1] - center[1]))
            / diagonal
            / length;
    }
    let min = dot.iter().copied().fold(f32::MAX, f32::min);
    let max = dot.iter().copied().fold(f32::MIN, f32::max);
    for i in 0..4 {
        if delta[i] == [0.0, 0.0] {
            continue;
        }
        let decay = if min == max {
            slow
        } else {
            slow + (fast - slow) * (dot[i] - min) / (max - min)
        };
        let step = 1.0 - (-10.0 * dt / decay).exp2();
        corners[i][0] += delta[i][0] * step;
        corners[i][1] += delta[i][1] * step;
    }
}

/// The single printable character a key event types into the terminal.
///
/// Shortcuts, Alt combinations and multi-character IME commits are not echoed
/// glyph by glyph, so they must not animate.
fn typed_char(text: Option<&str>, modifiers: ModifiersState) -> Option<char> {
    if modifiers.control_key() || modifiers.alt_key() || modifiers.super_key() {
        return None;
    }
    let mut chars = text?.chars();
    let ch = chars.next()?;
    (chars.next().is_none() && !ch.is_control()).then_some(ch)
}

/// Quote a path for the shell only when it contains characters the shell
/// would otherwise interpret. Non-ASCII characters are safe unquoted.
fn shell_quote(text: &str) -> String {
    let safe = text.chars().all(|c| {
        c.is_alphanumeric()
            || matches!(
                c,
                '/' | '.' | '_' | '-' | '@' | '%' | '+' | '=' | ':' | ',' | '^'
            )
    });
    if !text.is_empty() && safe {
        return text.to_owned();
    }
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        if c == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::track_alt_owner;
    use super::{
        PendingEcho, TrailSettings, TrailState, ease_trail, echoed_glyphs, line_selection,
        motion_report, percentiles, shell_quote, typed_char, word_selection,
    };
    use std::time::{Duration, Instant};
    use winit::keyboard::ModifiersState;
    use witty_core::term::Terminal;

    fn history_line(term: &Terminal, row: usize) -> witty_core::grid::RowRef<'_> {
        term.state().history_row(row).unwrap()
    }

    #[test]
    fn double_click_selects_the_word_under_the_pointer() {
        let mut term = Terminal::new(40, 2, 100);
        term.advance(b"echo https://example.com/a_b?x=1 now");
        let line = history_line(&term, 0);
        let selection = word_selection(line, 0, 9, 40);
        let word: String = (selection.start.1..=selection.end.1)
            .map(|x| line.get(x).ch)
            .collect();
        assert_eq!(word, "https://example.com/a_b?x=1");
    }

    #[test]
    fn double_click_on_a_space_selects_only_it() {
        let mut term = Terminal::new(40, 2, 100);
        term.advance(b"echo https://example.com now");
        let line = history_line(&term, 0);
        let selection = word_selection(line, 0, 4, 40);
        assert_eq!(selection.start, (0, 4));
        assert_eq!(selection.end, (0, 4));
    }

    #[test]
    fn double_click_keeps_a_wide_character_whole() {
        let mut term = Terminal::new(20, 2, 100);
        term.advance("你好 world".as_bytes());
        let line = history_line(&term, 0);
        // The second half of 好.
        let selection = word_selection(line, 0, 3, 20);
        assert_eq!(selection.start, (0, 0));
        assert_eq!(selection.end, (0, 3));
    }

    #[test]
    fn triple_click_trims_the_line() {
        let mut term = Terminal::new(30, 2, 100);
        term.advance(b"   indented text   ");
        let line = history_line(&term, 0);
        let selection = line_selection(line, 0, 30);
        assert_eq!(selection.start, (0, 3));
        assert_eq!(selection.end, (0, 15));
    }

    #[test]
    fn plain_paths_stay_unquoted() {
        assert_eq!(shell_quote("/tmp/foo.txt"), "/tmp/foo.txt");
        assert_eq!(shell_quote("/tmp/привет.txt"), "/tmp/привет.txt");
    }

    #[test]
    fn spaces_and_shell_characters_are_escaped() {
        assert_eq!(shell_quote("/tmp/two words.txt"), "'/tmp/two words.txt'");
        assert_eq!(shell_quote("/tmp/it's"), "'/tmp/it'\\''s'");
        assert_eq!(shell_quote("/tmp/a$b"), "'/tmp/a$b'");
        assert_eq!(shell_quote("/tmp/a;b"), "'/tmp/a;b'");
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_foreground_job_restores_the_main_screen() {
        let mut owner = None;
        // opencode takes the alternate screen in its own process group.
        assert!(!track_alt_owner(true, 10, 20, &mut owner));
        assert_eq!(owner, Some(20));
        // It was killed, so the shell owns the terminal again.
        assert!(track_alt_owner(true, 10, 10, &mut owner));
        assert_eq!(owner, None);
        // The recovery happens once.
        assert!(!track_alt_owner(true, 10, 10, &mut owner));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_in_the_shell_process_group_keeps_its_screen() {
        // `witty -e htop` runs htop in the shell's own process group, so the
        // foreground group never changes and the alternate screen is valid.
        let mut owner = None;
        assert!(!track_alt_owner(true, 10, 10, &mut owner));
        assert_eq!(owner, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_nested_pager_does_not_restore_the_main_screen() {
        let mut owner = None;
        assert!(!track_alt_owner(true, 10, 20, &mut owner));
        // vim runs inside tig in its own process group and keeps the screen.
        assert!(!track_alt_owner(true, 10, 30, &mut owner));
        assert_eq!(owner, Some(30));
        // Control returns to tig, not to the shell.
        assert!(!track_alt_owner(true, 10, 20, &mut owner));
        assert_eq!(owner, Some(20));
    }

    #[cfg(unix)]
    #[test]
    fn leaving_the_alternate_screen_forgets_the_owner() {
        let mut owner = Some(20);
        assert!(!track_alt_owner(false, 10, 10, &mut owner));
        assert_eq!(owner, None);
    }

    fn pending(ch: Option<char>, row: usize, col: usize, before: [char; 2]) -> PendingEcho {
        PendingEcho {
            at: Instant::now(),
            row,
            col,
            ch,
            before,
        }
    }

    #[test]
    fn an_echo_lands_in_the_cell_it_was_typed_at() {
        let mut term = Terminal::new(10, 3, 100);
        term.advance(b"hi");
        let typed = |ch| pending(Some(ch), 0, 0, ['\0'; 2]);
        assert_eq!(
            echoed_glyphs(&typed('h'), term.state().active_grid()),
            vec![(0, 'h')]
        );
        assert_eq!(
            echoed_glyphs(
                &pending(Some('i'), 0, 1, ['\0'; 2]),
                term.state().active_grid()
            ),
            vec![(1, 'i')]
        );
        // Another character in the same cell is not the echo.
        assert!(echoed_glyphs(&typed('x'), term.state().active_grid()).is_empty());
        // A stale row or column must not panic after a resize.
        assert!(
            echoed_glyphs(
                &pending(Some('h'), 9, 0, ['\0'; 2]),
                term.state().active_grid()
            )
            .is_empty()
        );
        assert!(
            echoed_glyphs(
                &pending(Some('h'), 0, 9, ['\0'; 2]),
                term.state().active_grid()
            )
            .is_empty()
        );
    }

    #[test]
    fn a_control_key_settles_its_caret_notation() {
        let mut term = Terminal::new(10, 3, 100);
        term.advance(b"$ ");
        // The cells at the cursor are blank before Ctrl+C.
        let ctrl_c = pending(None, 0, 2, [' ', ' ']);
        term.advance(b"^C");
        assert_eq!(
            echoed_glyphs(&ctrl_c, term.state().active_grid()),
            vec![(2, '^'), (3, 'C')]
        );

        // A prompt redrawn in the same cells leaves them unchanged.
        let mut term = Terminal::new(10, 3, 100);
        term.advance(b"$ ab");
        let ctrl_c = pending(None, 0, 2, ['a', 'b']);
        assert!(echoed_glyphs(&ctrl_c, term.state().active_grid()).is_empty());
    }

    fn rect(left: f32, top: f32) -> [[f32; 2]; 4] {
        [
            [left + 1.0, top],
            [left + 1.0, top + 1.0],
            [left, top + 1.0],
            [left, top],
        ]
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    const SETTINGS: TrailSettings = TrailSettings {
        dwell: Duration::from_millis(150),
        threshold: 2,
        decay: [0.1, 0.4],
    };

    #[test]
    fn a_drag_reports_the_held_button() {
        use witty_core::term::MouseMode::*;
        // 1003 reports all motion: a hover has no button, a drag has one.
        assert_eq!(motion_report(Motion, None), Some(3));
        assert_eq!(motion_report(Motion, Some(0)), Some(0));
        // 1002 reports motion only while a button is held.
        assert_eq!(motion_report(Drag, None), None);
        assert_eq!(motion_report(Drag, Some(0)), Some(0));
        // 1000 reports clicks only.
        assert_eq!(motion_report(Click, Some(0)), None);
        assert_eq!(motion_report(Off, Some(0)), None);
    }

    #[test]
    fn a_jump_after_a_rest_trails_from_the_old_position() {
        let start = Instant::now();
        let mut trail = TrailState::new(start);
        let old = rect(10.0, 5.0);
        let new = rect(40.0, 5.0);
        trail.update(start, Some((10, 5)), old, 1, &SETTINGS);
        trail.update(start + ms(200), Some((10, 5)), old, 1, &SETTINGS);

        // The client places the cursor at the new position.
        trail.update(start + ms(210), Some((40, 5)), new, 2, &SETTINGS);
        // The gate opens once the cursor has rested, and the trail starts
        // from where the cursor was, not from where it landed.
        trail.update(start + ms(400), Some((40, 5)), new, 2, &SETTINGS);
        assert!(trail.rendering);
        assert_eq!(trail.corners, old);
        assert_eq!(trail.target, new);
    }

    #[test]
    fn a_cursor_that_keeps_jumping_does_not_trail_across_the_screen() {
        // A TUI repaints by placing the cursor somewhere else every frame.
        // The dwell gate only opens once the repaints stop, and by then the
        // trail must start where the cursor is, not sweep in from the first
        // position of the burst.
        let start = Instant::now();
        let mut trail = TrailState::new(start);
        let positions = [(10, 5), (60, 20), (12, 30), (70, 2), (20, 18)];
        let mut now = start;
        for (i, &(col, row)) in positions.iter().enumerate() {
            let target = rect(col as f32, row as f32);
            trail.update(now, Some((col, row)), target, i as u64 + 1, &SETTINGS);
            now += ms(16);
        }

        let (col, row) = positions[positions.len() - 1];
        let target = rect(col as f32, row as f32);
        trail.update(
            now + ms(200),
            Some((col, row)),
            target,
            positions.len() as u64,
            &SETTINGS,
        );
        assert!(!trail.rendering);
        assert_eq!(trail.corners, target);
    }

    #[test]
    fn typing_does_not_start_a_trail() {
        // Printing moves the cursor without a placement, so the gate stays
        // open; a one-cell move is below the threshold and stays crisp.
        let start = Instant::now();
        let mut trail = TrailState::new(start);
        let mut now = start;
        for col in 0..10 {
            let target = rect(col as f32, 0.0);
            trail.update(now, Some((col, 0)), target, 1, &SETTINGS);
            now += ms(16);
        }
        assert!(!trail.rendering);
    }

    #[test]
    fn a_clear_after_a_newline_trails_from_before_the_newline() {
        let start = Instant::now();
        let mut trail = TrailState::new(start);
        let line4 = rect(0.0, 4.0);
        let line5 = rect(0.0, 5.0);
        let home = rect(0.0, 0.0);
        trail.update(start, Some((0, 4)), line4, 1, &SETTINGS);
        trail.update(start + ms(200), Some((0, 4)), line4, 1, &SETTINGS);
        // Enter echoes the newline: one row down, no explicit placement.
        trail.update(start + ms(210), Some((0, 5)), line5, 1, &SETTINGS);
        // `clear` homes the cursor 20 ms later.
        trail.update(start + ms(230), Some((0, 0)), home, 2, &SETTINGS);
        // Once the dwell passes, the jump starts above the newline.
        trail.update(start + ms(400), Some((0, 0)), home, 2, &SETTINGS);
        assert!(trail.rendering);
        assert_eq!(trail.corners, line4);
        assert_eq!(trail.target, home);
    }

    #[test]
    fn the_leading_edge_of_a_trail_moves_faster() {
        // A jump to the right: the right edge leads and the left one trails.
        let mut corners = rect(0.0, 0.0);
        let target = rect(10.0, 0.0);
        ease_trail(&mut corners, &target, 0.016, 0.1, 0.4);
        assert!(corners[0][0] > corners[3][0] + 2.0);
        assert!(corners[0][0] > 0.0 && corners[0][0] < 11.0);
        assert_eq!(corners[0][1], 0.0);
        assert_eq!(corners[2][1], 1.0);
    }

    #[test]
    fn a_corner_at_rest_does_not_move() {
        let mut corners = rect(0.0, 0.0);
        let target = rect(0.0, 0.0);
        ease_trail(&mut corners, &target, 0.016, 0.1, 0.4);
        assert_eq!(corners, rect(0.0, 0.0));
    }

    #[test]
    fn a_trail_keeps_closing_the_same_fraction() {
        // Corner 0 leads a rightward jump, so it takes the fast decay.
        let mut corners = rect(0.0, 0.0);
        let target = rect(10.0, 0.0);
        let step = 1.0 - (-10.0f32 * 0.016 / 0.1).exp2();
        ease_trail(&mut corners, &target, 0.016, 0.1, 0.4);
        let left = 11.0 - corners[0][0];
        ease_trail(&mut corners, &target, 0.016, 0.1, 0.4);
        assert!(((11.0 - corners[0][0]) - left * (1.0 - step)).abs() < 1e-3);
    }

    #[test]
    fn only_plain_typing_settles() {
        assert_eq!(typed_char(Some("a"), ModifiersState::empty()), Some('a'));
        // Uppercase and non-Latin layouts still type a single character.
        assert_eq!(typed_char(Some("П"), ModifiersState::SHIFT), Some('П'));
        // Shortcuts, Alt combinations and IME commits are not echoed glyph by
        // glyph.
        assert_eq!(typed_char(Some("a"), ModifiersState::CONTROL), None);
        assert_eq!(typed_char(Some("a"), ModifiersState::ALT), None);
        assert_eq!(typed_char(Some("ab"), ModifiersState::empty()), None);
        assert_eq!(typed_char(Some("\r"), ModifiersState::empty()), None);
        assert_eq!(typed_char(None, ModifiersState::empty()), None);
    }

    #[test]
    fn empty_is_quoted() {
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn percentiles_come_from_the_sorted_samples() {
        let samples = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(percentiles(samples), (51_000, 99_000));
        assert_eq!(percentiles(Vec::new()), (0, 0));
    }

    #[test]
    fn reload_preserves_manual_zoom_unless_config_size_changed() {
        // User zoomed from 14 to 18; config reload without font.size change keeps 18.
        assert_eq!(super::resolve_reloaded_font_size(18.0, 14.0, 14.0), 18.0);
        // Config font.size explicitly changed to 16; adopt the new size.
        assert_eq!(super::resolve_reloaded_font_size(18.0, 14.0, 16.0), 16.0);
    }

    #[test]
    fn backward_erase_ignores_shell_autosuggestion_to_the_right() {
        let make_cells = |s: &str| -> Vec<super::EraseCell> {
            s.chars()
                .map(|ch| super::EraseCell {
                    ch,
                    color: [200, 200, 200],
                    dim: false,
                })
                .collect()
        };

        // "$ cargo bu" + autosuggestion "ild --release" (cursor at col 10).
        let before = make_cells("$ cargo build --release");
        // Backspace deletes 'u' and shell clears the autosuggestion.
        let after: Vec<char> = "$ cargo b              ".chars().collect();
        let erased = super::collect_erased_cells(
            super::EraseDirection::Backward,
            0,
            10,
            0,
            9,
            &before,
            &after,
        );
        assert_eq!(erased.len(), 1);
        assert_eq!(erased[0].0, 9);

        // Ctrl+W deletes "bu" (cols 8..10) and shell immediately draws a new
        // autosuggestion right at col 8.
        let after_new_suggestion: Vec<char> = "$ cargo test --all     ".chars().collect();
        let erased = super::collect_erased_cells(
            super::EraseDirection::Backward,
            0,
            10,
            0,
            8,
            &before,
            &after_new_suggestion,
        );
        let cols: Vec<usize> = erased.into_iter().map(|(c, _)| c).collect();
        assert_eq!(cols, vec![8, 9]);
    }

    #[test]
    fn delete_key_does_not_dust_cleared_autosuggestion() {
        let before: Vec<super::EraseCell> = "$ git checkout -- main"
            .chars()
            .map(|ch| super::EraseCell {
                ch,
                color: [120, 120, 120],
                dim: false,
            })
            .collect();
        // Cursor at col 6, pressing Delete causes a multi-char suggestion to vanish.
        let after: Vec<char> = "$ git                 ".chars().collect();
        let erased = super::collect_erased_cells(
            super::EraseDirection::ForwardChar,
            0,
            6,
            0,
            6,
            &before,
            &after,
        );
        assert!(erased.is_empty());
    }
}
