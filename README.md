# witty

witty gives Linux developers a native GPU terminal without pulling in a
desktop suite.

## Why

Most Linux terminals arrive with a desktop environment, or ask you to learn a
configuration language before the window feels like yours. If you spend the
day in a shell, that means a toolkit you did not choose or settings you cannot
explain to a colleague. witty is a terminal written in Rust on Vulkan and
winit: one binary, one JSONC file, truecolor, ligatures, IME and scrollback,
with a software renderer when Vulkan is unavailable.

> Status: **0.1 / early**. Linux only. Wayland (KDE first) and X11 are the
> supported backends. macOS is not supported and has no planned support.
> Windows is planned for later.

## What you get

- **Colors your tools expect.** Truecolor, the full 256-color palette and 16
  configurable ANSI colors, including palette changes sent by programs over
  OSC 4/10/11.
- **Find what scrolled past.** Scrollback with search (`Ctrl+Shift+F`),
  selection and clipboard; double-click selects a word, triple-click a line,
  and dragging past an edge keeps scrolling.
- **Programs get the terminal they expect.** Mouse reporting (X10 and SGR),
  bracketed paste, alternate-screen modes, synchronized output
  (`CSI ? 2026`) so a frame is never shown half-drawn, and wheel-to-arrow
  scrolling in pagers (`CSI ? 1007`).
- **Your fonts, not a fallback.** Ligatures, wide characters, color emoji and
  fallback fonts; ligatures only apply when they fill the cells they replace,
  so general-purpose fonts stay grid-aligned.
- **Type in your language.** IME with a preedit overlay, and shortcuts matched
  by physical key, so `Ctrl+Shift+C` still works on a Russian layout.
- **Tune it in one file.** A JSONC config for font, colors, padding, scrollback
  and cursor trail, plus `witty config` to edit it in a TUI.
- **It still opens without Vulkan.** The software renderer blends the same
  quads when the GPU path is unavailable.

## Quick start

You need Rust 1.88 or newer. A Vulkan loader and driver are optional at
runtime; the build needs `glslc` (shaderc) **or** `glslangValidator`, because
`shaders/text.vert` and `shaders/text.frag` are compiled by the build script
and no `shaderc` crate is vendored.

1. Install a shader compiler:

   ```sh
   # Arch
   sudo pacman -S shaderc

   # Debian / Ubuntu
   sudo apt install glslc

   # Fedora
   sudo dnf install glslc
   ```

2. Build and start it:

   ```sh
   cargo build --release
   ./target/release/witty
   ```

3. You should see a terminal window with your shell prompt. If the window
   stays black, force the software renderer:

   ```sh
   WITTY_RENDERER=cpu ./target/release/witty
   ```

To keep the binary on `PATH`:

```sh
install -Dm755 target/release/witty ~/.local/bin/witty
```

## Usage

```sh
witty                          # start the configured shell
witty -e htop                  # run a command instead of the shell
witty -e sh -c 'echo hello'    # ...with arguments
witty config                   # edit settings in a TUI
witty --help
witty --version
```

### Environment variables

| Variable | Meaning |
| --- | --- |
| `WITTY_RENDERER` | Override the configured renderer: `auto`, `gpu` or `cpu` |
| `RUST_LOG` | Log filter, e.g. `warn,witty=debug` |
| `SHELL` | Shell used when `shell` is not set in the config |

## Your data

Your settings live in `$XDG_CONFIG_HOME/witty/config.jsonc`, or
`~/.config/witty/config.jsonc` when `XDG_CONFIG_HOME` is unset. It is a plain
text file that `witty config` creates and edits; delete it and witty starts
with defaults.

Scrollback stays in memory and is not written to disk. Clipboard text goes
through the system clipboard. witty makes no network requests: there is no
telemetry, update check or account.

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
    "decorations": true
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
| Mouse drag | Select text |
| Double / triple click | Select the word / line |
| Mouse wheel | Scroll, report to the application in mouse mode, or send arrow keys to an alternate-screen app |

Inside search: type to filter, `Enter` / `Shift+Enter` (or the arrow keys)
to move between matches, `Esc` to close.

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

PTY output is read on a separate thread through a bounded channel. The UI
parses for at most 16 ms before presenting a frame, so a flood of output makes
progress without waiting for one vsync per read, while backpressure keeps
memory bounded. Rows are stored individually so scrolling moves pointers
instead of copying the screen, and scrolled-out rows are recycled.

## Performance

Measured on KDE Wayland, NVIDIA GTX 1660 SUPER, 1920×1080 at 180 Hz, release
build. Each run starts the terminal, and the shell measures the time from just
before `cat` until a DSR (`CSI 6n`) response comes back, so the number covers
PTY transfer, parsing and whatever painting happened along the way. Lower is
better; best of three runs.

| Input | witty | foot 1.28 | kitty 0.51 | Konsole |
| --- | ---: | ---: | ---: | ---: |
| 496 KB, cold start | 21 ms | 11 ms | 11 ms | 69 ms |
| 496 KB, warm | 18 ms | 5 ms | 11 ms | 18 ms |
| 3.97 MB, cold start | 66 ms | 35 ms | 39 ms | 211 ms |
| 3.97 MB, warm | 58 ms | 26 ms | 36 ms | 154 ms |

The parser itself sustains about 110 MB/s on a 4 MB ASCII file in memory
(`parse_bench`), so the remaining gap on the large flood is PTY transfer and
frame building. For interactive-sized output witty is in the same range as
Kitty and Konsole; foot remains the fastest on bulk output. These are
synthetic flood numbers, not a claim about everyday input latency.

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

## Roadmap

- Kitty graphics protocol
- Windows support
- Input-latency and sustained-frame-time measurements at high refresh rates

## License

witty is licensed under the Mozilla Public License 2.0. See [LICENSE](LICENSE).
