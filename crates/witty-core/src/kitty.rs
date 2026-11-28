//! The Kitty graphics protocol.
//!
//! The parser hands over the payload of an APC string (`ESC _ G ... ESC \`);
//! this module decodes it, stores the image and tells the terminal how far to
//! move the cursor. Placement geometry is kept in cell units and resolved
//! against the font's cell size by the renderer.

use std::io::Cursor;

use base64::Engine as _;

use crate::image::{Graphics, MAX_IMAGE_SIDE, Placement, RgbaImage, Screen};

/// What the terminal state looks like while a command is handled.
pub struct Context<'a> {
    pub graphics: &'a mut Graphics,
    pub responses: &'a mut Vec<Vec<u8>>,
    pub screen: Screen,
    /// Cursor cell.
    pub cursor: (usize, usize),
    /// The cursor's row as an absolute history row.
    pub absolute_row: usize,
    pub cell: (u32, u32),
    pub grid: (usize, usize),
}

/// How the cursor moves after an image is placed.
pub struct Outcome {
    pub cols: usize,
    pub rows: usize,
    pub move_cursor: bool,
}

/// Handle one APC payload (without the leading `ESC _`).
pub fn handle(payload: &[u8], ctx: &mut Context<'_>) -> Option<Outcome> {
    let payload = payload.strip_prefix(b"G")?;
    let (control, data) = match payload.iter().position(|&b| b == b';') {
        Some(index) => (&payload[..index], &payload[index + 1..]),
        None => (payload, &b""[..]),
    };
    let keys = Keys::parse(control);

    // A large upload arrives as several APC strings. The first one carries the
    // control keys, the rest only `m`.
    if keys.more {
        let upload = ctx.graphics.upload.get_or_insert_with(Default::default);
        if !upload.started {
            upload.control = String::from_utf8_lossy(control).into_owned();
            upload.started = true;
        }
        upload.data.push_str(&String::from_utf8_lossy(data));
        return None;
    }

    let (keys, data) = match ctx.graphics.upload.take() {
        Some(upload) => {
            let mut payload = upload.data;
            payload.push_str(&String::from_utf8_lossy(data));
            (Keys::parse(upload.control.as_bytes()), payload)
        }
        None => (keys, String::from_utf8_lossy(data).into_owned()),
    };

    match keys.action {
        None | Some('t') => transmit(&keys, &data, ctx, false),
        Some('T') => transmit(&keys, &data, ctx, true),
        Some('q') if keys.feature.is_some() => feature_query(&keys, ctx),
        Some('q') => query(&keys, &data, ctx),
        Some('p') => put(&keys, ctx),
        Some('d') => {
            delete(&keys, ctx);
            None
        }
        _ => {
            respond(ctx, &keys, None, Err("EINVAL:unsupported action"));
            None
        }
    }
}

fn transmit(keys: &Keys, data: &str, ctx: &mut Context<'_>, display: bool) -> Option<Outcome> {
    let image = match decode(keys, data) {
        Ok(image) => image,
        Err(message) => {
            respond(ctx, keys, None, Err(message));
            return None;
        }
    };
    let id = keys.id.unwrap_or_else(|| ctx.graphics.new_id());
    if let Some(number) = keys.number {
        ctx.graphics.set_number(number, id);
    }
    ctx.graphics.insert_image(id, image);
    let placement = display.then(|| place(keys, id, ctx)).flatten();
    let placement_id = placement.as_ref().map(|(id, _)| *id);
    respond(ctx, keys, Some((id, placement_id)), Ok(()));
    placement.map(|(_, outcome)| outcome)
}

fn query(keys: &Keys, data: &str, ctx: &mut Context<'_>) -> Option<Outcome> {
    match decode(keys, data) {
        Ok(_) => {
            respond(ctx, keys, Some((keys.id.unwrap_or(0), None)), Ok(()));
            None
        }
        Err(message) => {
            respond(ctx, keys, None, Err(message));
            None
        }
    }
}

fn feature_query(keys: &Keys, ctx: &mut Context<'_>) -> Option<Outcome> {
    let feature = keys.feature.unwrap_or('T');
    let extra = match feature {
        't' | 'T' | 'p' | 'd' => format!(",e={feature},C=1"),
        _ => {
            respond(ctx, keys, None, Err("ENOTSUP:unsupported feature"));
            return None;
        }
    };
    let id = keys.id.unwrap_or(0);
    respond_with(ctx, keys, Some((id, None)), &extra, Ok(()));
    None
}

fn put(keys: &Keys, ctx: &mut Context<'_>) -> Option<Outcome> {
    let Some(id) = keys.id.or_else(|| {
        keys.number
            .and_then(|number| ctx.graphics.number_id(number))
    }) else {
        respond(ctx, keys, None, Err("EINVAL:missing image id"));
        return None;
    };
    if ctx.graphics.image(id).is_none() {
        respond(ctx, keys, None, Err("ENOENT:no such image"));
        return None;
    }
    let (placement, outcome) = place(keys, id, ctx)?;
    respond(ctx, keys, Some((id, Some(placement))), Ok(()));
    Some(outcome)
}

/// Place an existing image at the cursor. Returns the placement id and the
/// cursor movement it asks for.
fn place(keys: &Keys, id: u64, ctx: &mut Context<'_>) -> Option<(u64, Outcome)> {
    let image = ctx.graphics.image(id)?;
    let (cell_w, cell_h) = (ctx.cell.0.max(1), ctx.cell.1.max(1));
    let source = [
        keys.src_x.min(image.width.saturating_sub(1)),
        keys.src_y.min(image.height.saturating_sub(1)),
        if keys.src_w == 0 {
            image.width
        } else {
            keys.src_w.min(image.width)
        },
        if keys.src_h == 0 {
            image.height
        } else {
            keys.src_h.min(image.height)
        },
    ];
    let source_w = source[2].max(1) as f32;
    let source_h = source[3].max(1) as f32;

    // Mirror kitty: whichever cell count the client left out is derived from
    // the image's aspect ratio.
    let mut cols = keys.cols as usize;
    let mut rows = keys.rows as usize;
    if cols == 0 && rows == 0 {
        cols = (image.width + keys.x_offset).div_ceil(cell_w) as usize;
        rows = (image.height + keys.y_offset).div_ceil(cell_h) as usize;
    } else if cols == 0 {
        let height = cell_h as f32 * rows as f32 + keys.y_offset as f32;
        let width = height * source_w / source_h;
        cols = (width / cell_w as f32).ceil() as usize;
    } else if rows == 0 {
        let width = cell_w as f32 * cols as f32 + keys.x_offset as f32;
        let height = width * source_h / source_w;
        rows = (height / cell_h as f32).ceil() as usize;
    }
    cols = cols.max(1);
    rows = rows.max(1);

    let placement = Placement {
        image: id,
        placement: keys.placement.unwrap_or(0),
        screen: ctx.screen,
        row: ctx.absolute_row,
        col: ctx.cursor.0,
        cols,
        rows,
        x_offset: keys.x_offset,
        y_offset: keys.y_offset,
        z: keys.z,
        source,
        exact: false,
        attached: false,
    };
    let placement_id = ctx.graphics.add_placement(placement);
    Some((
        placement_id,
        Outcome {
            cols,
            rows,
            move_cursor: !keys.no_cursor_move,
        },
    ))
}

fn delete(keys: &Keys, ctx: &mut Context<'_>) {
    let kind = keys.delete.unwrap_or('a');
    let x = keys.src_x.max(1) as usize - 1;
    let y = keys.src_y.max(1) as usize - 1;
    let graphics = &mut *ctx.graphics;
    match kind {
        'a' | 'A' => {
            graphics.placements.clear();
            if kind == 'A' {
                graphics.clear();
            }
        }
        'i' | 'I' => {
            let Some(id) = keys
                .id
                .or_else(|| keys.number.and_then(|n| graphics.number_id(n)))
            else {
                return;
            };
            if kind == 'I' {
                graphics.remove_image(id);
            } else if let Some(placement) = keys.placement {
                graphics
                    .placements
                    .retain(|p| !(p.image == id && p.placement == placement));
            } else {
                graphics.placements.retain(|p| p.image != id);
            }
        }
        'p' | 'P' => {
            graphics.placements.retain(|p| {
                !(p.col <= x && x < p.col + p.cols && p.row <= y && y < p.row + p.rows)
            });
        }
        'c' | 'C' => {
            let (col, row) = ctx.cursor;
            graphics.placements.retain(|p| {
                !(p.col <= col && col < p.col + p.cols && p.row <= row && row < p.row + p.rows)
            });
        }
        'x' | 'X' => graphics
            .placements
            .retain(|p| !(p.col <= x && x < p.col + p.cols)),
        'y' | 'Y' => graphics
            .placements
            .retain(|p| !(p.row <= y && y < p.row + p.rows)),
        'z' | 'Z' => graphics.placements.retain(|p| p.z != keys.z),
        _ => {}
    }
}

fn decode(keys: &Keys, data: &str) -> Result<RgbaImage, &'static str> {
    let transmission = keys.transmission.unwrap_or('d');
    if transmission != 'd' {
        return Err("ENOTSUP:only direct transmission is supported");
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|_| "EINVAL:invalid base64")?;
    match keys.format {
        100 => decode_png(&bytes),
        24 => {
            let (width, height) = (keys.width, keys.height);
            if width == 0 || height == 0 {
                return Err("EINVAL:missing image dimensions");
            }
            if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
                return Err("ENOSPC:image too large");
            }
            let expected = width as usize * height as usize * 3;
            if bytes.len() < expected {
                return Err("EINVAL:truncated pixel data");
            }
            let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
            let (pixels_rgb, _) = bytes[..expected].as_chunks::<3>();
            for chunk in pixels_rgb {
                pixels.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            RgbaImage::new(width, height, pixels).ok_or("ENOSPC:image too large")
        }
        _ => {
            let (width, height) = (keys.width, keys.height);
            if width == 0 || height == 0 {
                return Err("EINVAL:missing image dimensions");
            }
            if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
                return Err("ENOSPC:image too large");
            }
            let expected = width as usize * height as usize * 4;
            if bytes.len() < expected {
                return Err("EINVAL:truncated pixel data");
            }
            RgbaImage::new(width, height, bytes[..expected].to_vec())
                .ok_or("ENOSPC:image too large")
        }
    }
}

fn decode_png(data: &[u8]) -> Result<RgbaImage, &'static str> {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|_| "EINVAL:invalid PNG header")?;
    let size = reader
        .output_buffer_size()
        .ok_or("ENOSPC:image too large")?;
    let mut buffer = vec![0; size];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|_| "EINVAL:invalid PNG data")?;
    let width = info.width;
    let height = info.height;
    if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        return Err("ENOSPC:image too large");
    }
    let pixels = &buffer[..info.buffer_size()];
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return Err("EINVAL:unexpanded PNG palette"),
    };
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in pixels.chunks_exact(channels) {
        match channels {
            4 => rgba.extend_from_slice(pixel),
            3 => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
            2 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]),
            _ => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255]),
        }
    }
    RgbaImage::new(width, height, rgba).ok_or("ENOSPC:image too large")
}

fn respond(
    ctx: &mut Context<'_>,
    keys: &Keys,
    id: Option<(u64, Option<u64>)>,
    result: Result<(), &'static str>,
) {
    respond_with(ctx, keys, id, "", result)
}

fn respond_with(
    ctx: &mut Context<'_>,
    keys: &Keys,
    id: Option<(u64, Option<u64>)>,
    extra: &str,
    result: Result<(), &'static str>,
) {
    // `q=1` silences successes and `q=2` silences everything, as in kitty.
    let ok = result.is_ok();
    if keys.quiet >= 2 || (ok && keys.quiet == 1) {
        return;
    }
    // Without a client id there is nothing to reply to.
    let Some((id, placement)) = id.or_else(|| keys.id.map(|id| (id, None))) else {
        return;
    };
    if id == 0 && keys.number.is_none() {
        return;
    }
    let mut response = String::from("\x1b_G");
    if id != 0 {
        response.push_str(&format!("i={id}"));
    }
    if let Some(number) = keys.number
        && id != 0
    {
        response.push_str(&format!(",I={number}"));
    }
    if let Some(placement) = placement {
        response.push_str(&format!(",p={placement}"));
    }
    response.push_str(extra);
    match result {
        Ok(()) => response.push_str(";OK"),
        Err(message) => {
            response.push(';');
            response.push_str(message);
        }
    }
    response.push_str("\x1b\\");
    ctx.responses.push(response.into_bytes());
}

/// The control keys of one command.
#[derive(Default)]
struct Keys {
    action: Option<char>,
    format: u32,
    transmission: Option<char>,
    width: u32,
    height: u32,
    id: Option<u64>,
    number: Option<u64>,
    placement: Option<u64>,
    cols: u32,
    rows: u32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
    x_offset: u32,
    y_offset: u32,
    z: i32,
    no_cursor_move: bool,
    more: bool,
    quiet: u32,
    delete: Option<char>,
    feature: Option<char>,
}

impl Keys {
    fn parse(control: &[u8]) -> Self {
        let mut keys = Self::default();
        let control = String::from_utf8_lossy(control);
        for pair in control.split(',') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let number = || value.parse::<u32>().unwrap_or(0);
            match name {
                "a" => keys.action = value.chars().next(),
                "f" => keys.format = number(),
                "t" => keys.transmission = value.chars().next(),
                "s" => keys.width = number(),
                "v" => keys.height = number(),
                "i" => keys.id = value.parse().ok(),
                "I" => keys.number = value.parse().ok(),
                "p" => keys.placement = value.parse().ok(),
                "c" => keys.cols = number(),
                "r" => keys.rows = number(),
                "x" => keys.src_x = number(),
                "y" => keys.src_y = number(),
                "w" => keys.src_w = number(),
                "h" => keys.src_h = number(),
                "X" => keys.x_offset = number(),
                "Y" => keys.y_offset = number(),
                "z" => keys.z = value.parse().unwrap_or(0),
                "C" => keys.no_cursor_move = value == "1",
                "m" => keys.more = value == "1",
                "q" => keys.quiet = number(),
                "d" => keys.delete = value.chars().next(),
                "e" => keys.feature = value.chars().next(),
                _ => {}
            }
        }
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        graphics: &mut Graphics,
        responses: &mut Vec<Vec<u8>>,
        payload: &[u8],
    ) -> Option<Outcome> {
        let mut ctx = Context {
            graphics,
            responses,
            screen: Screen::Main,
            cursor: (0, 0),
            absolute_row: 0,
            cell: (10, 20),
            grid: (80, 24),
        };
        handle(payload, &mut ctx)
    }

    fn rgba(control: &str, width: u32, height: u32) -> Vec<u8> {
        let pixels = vec![0xffu8; (width * height * 4) as usize];
        format!(
            "G{control},s={width},v={height};{}",
            base64::engine::general_purpose::STANDARD.encode(pixels)
        )
        .into_bytes()
    }

    #[test]
    fn transmits_and_displays_an_image() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        let payload = rgba("a=T,f=32,s=20,v=10,i=7,c=2,r=1", 20, 10);
        let outcome = run(&mut graphics, &mut responses, &payload).expect("displayed");
        assert_eq!(outcome.cols, 2);
        assert_eq!(outcome.rows, 1);
        assert!(outcome.move_cursor);
        assert_eq!(graphics.placement_count(), 1);
        assert_eq!(graphics.placements[0].image, 7);
        let response = String::from_utf8(responses[0].clone()).unwrap();
        assert!(response.ends_with(";OK\x1b\\"), "{response:?}");
        assert!(response.contains("i=7"));
    }

    #[test]
    fn a_transmit_without_display_stores_only_the_image() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, &rgba("a=t,i=3", 2, 2));
        assert_eq!(graphics.image_count(), 1);
        assert_eq!(graphics.placement_count(), 0);
    }

    #[test]
    fn chunked_uploads_are_joined() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        let pixels = vec![0x40u8; 8 * 8 * 4];
        let encoded = base64::engine::general_purpose::STANDARD.encode(pixels);
        let (first, second) = encoded.split_at(64);
        let head = format!("Ga=t,f=32,s=8,v=8,i=5,m=1;{first}");
        run(&mut graphics, &mut responses, head.as_bytes());
        assert_eq!(graphics.image_count(), 0);
        let tail = format!("Gm=0;{second}");
        run(&mut graphics, &mut responses, tail.as_bytes());
        assert_eq!(graphics.image_count(), 1);
    }

    #[test]
    fn missing_dimensions_are_an_error() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, b"Ga=t,f=32,i=9;AAAA");
        let response = String::from_utf8(responses[0].clone()).unwrap();
        assert!(response.contains("EINVAL"), "{response:?}");
    }

    #[test]
    fn delete_all_drops_placements() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, &rgba("a=T,i=1", 2, 2));
        assert_eq!(graphics.placement_count(), 1);
        run(&mut graphics, &mut responses, b"Ga=d,i=1");
        assert_eq!(graphics.placement_count(), 0);
        // The data stays until the capital form is used.
        assert_eq!(graphics.image_count(), 1);
        run(&mut graphics, &mut responses, b"Ga=d,d=I,i=1");
        assert_eq!(graphics.image_count(), 0);
    }

    #[test]
    fn quiet_two_sends_nothing() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(
            &mut graphics,
            &mut responses,
            b"Ga=t,f=32,s=1,v=1,i=1,q=2;AAAA",
        );
        assert!(responses.is_empty());
    }

    #[test]
    fn feature_queries_report_support() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, b"Ga=q,i=31,e=T,U=1");
        let response = String::from_utf8(responses[0].clone()).unwrap();
        assert!(response.contains("e=T"), "{response:?}");
        assert!(response.contains("C=1"), "{response:?}");
        assert!(!response.contains("U=1"), "{response:?}");
    }

    #[test]
    fn an_unknown_image_is_not_placed() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        assert!(run(&mut graphics, &mut responses, b"Ga=p,i=42").is_none());
        let response = String::from_utf8(responses[0].clone()).unwrap();
        assert!(response.contains("ENOENT"), "{response:?}");
    }
}
