# witty

A fast, native, GPU-based terminal emulator for Linux.

> Status: **0.1 / early**. Linux only. Wayland (KDE first) and X11 are the
> supported backends.

## Contents

- [Features](#features)
- [Building](#building)
- [Usage](#usage)
- [Configuration](#configuration)
- [Key bindings](#key-bindings)
- [Architecture](#architecture)
- [Performance](#performance)
- [Testing](#testing)
- [License](#license)

## Features

- Vulkan renderer with a glyph atlas and batched quad rendering
- Software fallback using `softbuffer` when Vulkan initialization fails
- Truecolor, the full 256-color palette and 16 configurable ANSI colors
- Scrollback with search (`Ctrl+Shift+F`), selection and clipboard
- Double-click selects a word, triple-click selects a line; dragging past the
  edge scrolls
- Ligatures, bold/italic/dim/underline/strikethrough, wide characters,
  color emoji and fallback fonts. Ligatures are only applied when they fill
  the cells they replace, so general-purpose fonts stay grid-aligned
- IME support through winit, including a preedit overlay
- Mouse reporting (X10 and SGR), bracketed paste, alternate-screen modes
- OSC 8 hyperlinks: Ctrl underlines the link under the pointer, Ctrl+click
  opens it
- Kitty keyboard protocol: disambiguated keys, release events and associated
  text
- Shell integration: OSC 133 prompt marks, `Ctrl+Shift+Up/Down` between
  prompts, and the OSC 7 directory in the title
- Curly, dotted and dashed underlines with their own colour, and blinking
  text
- Images from Sixel and the Kitty graphics protocol (PNG, RGB and RGBA
  payloads, chunked uploads), scrolled and clipped with the text
- Synchronized output (`CSI ? 2026`), so full-screen apps never show a
  half-drawn frame
- The wheel scrolls pagers and editors on the alternate screen (`CSI ? 1007`)
- A broad JSONC config, and `witty config` to edit it in a TUI
- Custom client-side titlebar (`window.decorations: true`) with bundled icons,
  drag/resize, double-click maximize and right-click window menu
- Optional visual effects (off by default): dust particles on bulk erase
  (`erase_dust`), per-glyph copy bloom (`copy_bloom`) and smooth scrolling
  (`smooth_scroll`)
- CPU-side text layout shared by both renderers, so the fallback looks
  the same as the GPU path

## Building

Requirements:

- Rust 1.88 or newer
- A Vulkan loader and driver for the GPU path (optional at runtime)
- `glslc` (shaderc) **or** `glslangValidator` at build time. The build script
  compiles `shaders/text.vert` and `shaders/text.frag`; no `shaderc` crate
  is vendored.

Install the shader compiler for your distribution:

```sh
# Arch
sudo pacman -S shaderc

# Debian / Ubuntu
sudo apt install glslc

# Fedora
sudo dnf install glslc
```

Then:

```sh
cargo build --release
./target/release/witty
```

If the window stays black, force the software renderer:

```sh
WITTY_RENDERER=cpu ./target/release/witty
```

To install the binary somewhere on `PATH`:

```sh
install -Dm755 target/release/witty ~/.local/bin/witty
```

## Usage

```sh
witty                          # start the configured shell
witty -e htop                  # run a command instead of the shell
witty -e sh -c 'echo hello'    # ...with arguments
witty config                   # edit settings in a TUI
witty --perf                   # print latency and frame-time samples
witty --help
witty --version
```

`--perf` writes p50 and p99 of frame build, render and interval times, plus
key-to-first-response latency, to stderr every two seconds. Frame intervals
longer than 250 ms count as idle.

### Environment variables

| Variable | Meaning |
| --- | --- |
| `WITTY_RENDERER` | Override the configured renderer: `auto`, `gpu` or `cpu` |
| `RUST_LOG` | Log filter, e.g. `warn,witty=debug` |
| `SHELL` | Shell used when `shell` is not set in the config |

## Configuration

The config is JSONC (comments and trailing commas are accepted) and lives at:

```
$XDG_CONFIG_HOME/witty/config.jsonc
```

or `~/.config/witty/config.jsonc` when `XDG_CONFIG_HOME` is unset. The file is
created by `witty config`; every field is optional.

```jsonc
{
  "font": {
    "family": null,        // null = preferred installed monospace (Hack, DejaVu, …)
    "size": 14.0,
    "line_height": 1.0,    // multiplier on the cell height
    "ligatures": true
  },

  "window": {
    "width": 1000,
    "height": 640,
    "padding": 4,          // logical pixels
    "decorations": true    // custom client-side titlebar; false = borderless
  },

  "colors": {
    "foreground": "#d4d4d4",
    "background": "#1e1e1e",
    "cursor": "#aeafad",
    "selection": "#264f78",
    "palette": [
      "#000000", "#cd3131", "#0dbc79", "#e5e510",
      "#2472c8", "#bc3fbc", "#11a8cd", "#e5e5e5",
      "#666666", "#f14c4c", "#23d18b", "#f5f543",
      "#3b8eea", "#d670d6", "#29b8db", "#ffffff"
    ]
  },

  "scrollback": 10000,     // rows, up to 1,000,000
  "shell": null,           // null = $SHELL, then /bin/sh
  "cursor_blink": true,
  "cursor_trail": 150,             // ms the cursor must rest before a jump trails; 0 = off
  "cursor_trail_decay": [0.1, 0.4], // fastest and slowest catch-up, seconds
  "cursor_trail_start_threshold": 2, // cells; smaller jumps stay crisp
  "copy_on_select": false,
  "erase_dust": false,     // dust particles when erasing multiple characters
  "copy_bloom": false,     // soft per-glyph bloom on copy
  "smooth_scroll": false,  // subpixel smooth scrolling in scrollback
  "renderer": "auto"       // "auto" | "gpu" | "cpu"
}
```

Colors accept `#rgb`, `#rrggbb`, `#rrrrggggbbbb` and `rgb:r/g/b` forms.

With `family: null` witty tries a short list of well-known terminal fonts
(JetBrains Mono, Fira Code, Cascadia Code, Source Code Pro, Hack, DejaVu Sans
Mono, Liberation Mono, Noto Sans Mono, …) and only then falls back to the
fontconfig `monospace` alias. This avoids ending up with a Courier clone just
because that is what the alias points to.

### Key bindings

| Keys | Action |
| --- | --- |
| `Ctrl+Shift+C` | Copy the selection |
| `Ctrl+Shift+V`, `Shift+Insert` | Paste |
| `Ctrl+Shift+F` | Search the scrollback |
| `Ctrl+Shift++` / `Ctrl+Shift+-` | Increase / decrease font size |
| `Ctrl+Shift+0` | Reset the font size |
| `Shift+PageUp` / `Shift+PageDown` | Scroll the view |
| `Ctrl+Shift+Home` / `Ctrl+Shift+End` | Jump to the top / bottom |
| `Ctrl+Shift+Up` / `Ctrl+Shift+Down` | Jump to the previous / next prompt |
| Mouse drag | Select text (hold `Shift` when the application tracks the mouse) |
| Double / triple click | Select the word / line |
| Mouse wheel | Scroll, report to the application in mouse mode, or send arrow keys to an alternate-screen app |

Inside search: type to filter, `Enter` / `Shift+Enter` (or the arrow keys)
to move between matches, `Esc` to close.

Prompt jumps need the shell to emit OSC 133; witty does not install shell
hooks yet.

## Architecture

The workspace is split into four crates:

| Crate | Responsibility |
| --- | --- |
| `witty-core` | PTY, `vte` parser, terminal state, grid, scrollback, colors |
| `witty-font` | Font discovery, shaping, rasterization and the glyph atlas |
| `witty-render` | Frame layout plus the Vulkan and `softbuffer` backends |
| `witty-app` | winit application, input, clipboard, search, config and CLI |

The renderer turns the visible terminal state into a flat list of textured or
solid quads each frame. The GPU path uploads glyphs into a 2048×2048 RGBA
atlas and draws everything in one pass; the CPU path blends the same quads
into the window buffer. Glyph UVs are versioned so stale atlas entries are
never reused after an overflow reset. Atlas updates copy only the dirty
rectangle, and vertex data is suballocated from a reusable arena.

PTY output is read on a separate thread through a bounded channel and parsed
as soon as the reader wakes up, so throughput does not follow the compositor's
frame rate. A redraw then parses for at most 16 ms before presenting, while
backpressure keeps memory bounded. Rows are stored individually so scrolling
moves pointers instead of copying the screen, and scrolled-out rows are
recycled.

## Performance

Measured on KDE Wayland, NVIDIA GTX 1660 SUPER, 1920×1080 at 180 Hz, release
build, with [vtebench](https://github.com/alacritty/vtebench) 0.3.1
(`--max-secs 2 --min-bytes 262144`). Higher is better. Terminal versions:
witty 0.1.0, foot 1.28.0, kitty 0.51.1, Konsole 26.08.3, alacritty 0.17.0,
kwi 0.1.0.

| Benchmark | witty | foot | kitty | Konsole | alacritty | kwi |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `unicode` | 102.8 | 43.0 | 12.7 | 69.1 | 132.6 | 23.9 |
| `cursor_motion` | 44.2 | 38.8 | 41.3 | 11.7 | 30.3 | 32.5 |
| `dense_cells` | 12.5 | 11.2 | 16.2 | 3.6 | 9.7 | 10.2 |
| `light_cells` | 187.2 | 247.2 | 483.4 | 17.7 | 131.6 | 233.7 |
| `medium_cells` | 105.5 | 39.0 | 81.8 | 11.3 | 87.4 | 84.7 |
| `sync_medium_cells` | 99.8 | 38.4 | 45.7 | 3.1 | 84.7 | 1.6 |
| `scrolling_fullscreen` | 220.8 | 227.2 | 254.2 | 43.5 | 129.0 | 63.5 |
| `scrolling` | 6.7 | 7.0 | 6.9 | 5.8 | 7.1 | 5.4 |
| `scrolling_top_region` | 6.8 | 7.0 | 7.0 | 6.8 | 7.1 | 6.7 |
| `scrolling_top_small_region` | 6.8 | 7.0 | 7.0 | 6.8 | 7.1 | 6.8 |
| `scrolling_bottom_region` | 6.7 | 7.0 | 6.9 | 6.5 | 7.0 | 6.8 |
| `scrolling_bottom_small_region` | 6.8 | 7.0 | 6.9 | 6.7 | 7.0 | 6.7 |

MB/s, from the mean sample time. vtebench repeats each benchmark script until
its output reaches `--min-bytes`; when the script's own output is larger, the
sample is that output, and its size depends on the terminal's grid. The numbers
above use the actual sample size of each run.

`unicode` is the worst case for glyph lookup: 46,607 distinct characters, of
which the primary font covers 3%, so most cells go through fallback
resolution. `cursor_motion` moves the cursor before every character, which
makes escape-sequence dispatch, not the grid, the bottleneck.

The parser itself sustains about 150 MB/s on a 4 MB ASCII file in memory
(`parse_bench`), and about 300 MB/s on cursor-addressing-heavy output. These
are synthetic flood numbers, not a claim about everyday input latency.

## Testing

```sh
cargo test --workspace
```

The tests cover the VT state machine, scrollback, wide characters, modes,
OSC handling, color parsing, search, configuration, PTY wiring and atlas
packing. GUI and GPU paths are exercised manually; there is no headless
rendering test yet.

For a quick parser throughput check:

```sh
cargo run --release -p witty-core --example parse_bench -- /path/to/text
```

## License

witty is licensed under the Mozilla Public License 2.0. See [LICENSE](LICENSE).
