//! The Kitty graphics protocol.
//!
//! The parser hands over the payload of an APC string (`ESC _ G ... ESC \`);
//! this module decodes it, stores the image and tells the terminal how far to
//! move the cursor. Placement geometry is kept in cell units and resolved
//! against the font's cell size by the renderer.

use std::io::Cursor;

use base64::Engine as _;

use crate::image::{Graphics, MAX_IMAGE_SIDE, Placement, RgbaImage, Screen};

/// Base64 accepted across all chunks of one upload. This is enough for the
/// largest image the store accepts, which needs about 90 MiB encoded.
const MAX_UPLOAD_BYTES: usize = 96 * 1024 * 1024;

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
    // control keys; later chunks repeat them or send only `m`.
    if keys.more {
        let upload = ctx.graphics.upload.get_or_insert_with(Default::default);
        if !upload.started {
            upload.control = String::from_utf8_lossy(control).into_owned();
            upload.started = true;
        }
        let too_large = upload.data.len() + data.len() > MAX_UPLOAD_BYTES;
        if too_large {
            ctx.graphics.upload = None;
            respond(ctx, &keys, None, Err("ENOSPC:upload too large"));
            return None;
        }
        upload.data.push_str(&String::from_utf8_lossy(data));
        return None;
    }

    // A complete APC while a chunked upload is pending either finishes it or
    // starts a different command. Only a chunk without an action of its own,
    // or one that repeats the upload's action, continues the upload; a
    // delete, a query or another transmit aborts it, as the protocol asks.
    let continues = match &ctx.graphics.upload {
        Some(upload) => {
            keys.action.is_none()
                || without_more(&upload.control) == without_more(&String::from_utf8_lossy(control))
        }
        None => false,
    };
    let pending = if continues {
        ctx.graphics.upload.take()
    } else {
        ctx.graphics.upload = None;
        None
    };
    let (keys, data) = match pending {
        Some(upload) => {
            if upload.data.len() + data.len() > MAX_UPLOAD_BYTES {
                respond(ctx, &keys, None, Err("ENOSPC:upload too large"));
                return None;
            }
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

/// The control keys of a chunk without `m`, so a client that repeats them on
/// the final chunk still matches its upload.
fn without_more(control: &str) -> String {
    control
        .split(',')
        .filter(|key| !key.starts_with("m="))
        .collect::<Vec<_>>()
        .join(",")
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
    // Replace the pixels first: that drops the id's old number mapping, which
    // would otherwise remove the number this command is about to register.
    ctx.graphics.insert_image(id, image);
    if let Some(number) = keys.number {
        ctx.graphics.set_number(number, id);
    }
    let outcome = display.then(|| place(keys, id, ctx)).flatten();
    // Report the client's placement id, and nothing when it did not name one.
    let placement = keys.placement.filter(|id| *id != 0);
    respond(ctx, keys, Some((id, placement)), Ok(()));
    outcome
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
    let outcome = place(keys, id, ctx)?;
    let placement = keys.placement.filter(|id| *id != 0);
    respond(ctx, keys, Some((id, placement)), Ok(()));
    Some(outcome)
}

/// Place an existing image at the cursor and return the cursor movement it
/// asks for.
fn place(keys: &Keys, id: u64, ctx: &mut Context<'_>) -> Option<Outcome> {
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
        row: ctx.absolute_row as i64,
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
    ctx.graphics.add_placement(placement);
    Some(Outcome {
        cols,
        rows,
        move_cursor: !keys.no_cursor_move,
    })
}

fn delete(keys: &Keys, ctx: &mut Context<'_>) {
    let kind = keys.delete.unwrap_or('a');
    let free = kind.is_ascii_uppercase();
    // Row and column forms take one-based cells. Placement rows on the main
    // screen are absolute, so a screen row has to move into history
    // coordinates before it can be compared.
    let base = ctx.absolute_row.saturating_sub(ctx.cursor.1) as i64;
    let col = keys.src_x.max(1) as i64 - 1;
    let row = base + keys.src_y.max(1) as i64 - 1;
    let cursor = (ctx.cursor.0 as i64, ctx.absolute_row as i64);
    let screen_rows = ctx.grid.1 as i64;
    let graphics = &mut *ctx.graphics;
    let mut ids = match kind.to_ascii_lowercase() {
        // Only the placements visible on this screen, not the scrollback or
        // the other screen.
        'a' => graphics.delete_placements(ctx.screen, |p| {
            p.row < base + screen_rows && p.row + p.rows.max(1) as i64 > base
        }),
        'i' => {
            let Some(id) = keys.id else {
                return;
            };
            let placement = keys.placement.filter(|id| *id != 0);
            graphics.delete_placements(ctx.screen, |p| {
                p.image == id && placement.is_none_or(|want| p.placement == want)
            })
        }
        'p' => graphics.delete_placements(ctx.screen, |p| overlaps(p, col, row)),
        'c' => graphics.delete_placements(ctx.screen, |p| overlaps(p, cursor.0, cursor.1)),
        'x' => graphics.delete_placements(ctx.screen, |p| {
            p.col as i64 <= col && col < p.col as i64 + p.cols.max(1) as i64
        }),
        'y' => graphics.delete_placements(ctx.screen, |p| {
            p.row <= row && row < p.row + p.rows.max(1) as i64
        }),
        'z' => graphics.delete_placements(ctx.screen, |p| p.z == keys.z),
        _ => return,
    };
    if free {
        // `d=I` frees the named image even when its last placement was
        // already deleted by an earlier command.
        if kind.eq_ignore_ascii_case(&'i')
            && let Some(id) = keys.id
        {
            ids.push(id);
        }
        // The capital forms free the data of images no placement refers to
        // any more, including references in the scrollback.
        for id in ids {
            if !ctx.graphics.has_placement(id) {
                ctx.graphics.remove_image(id);
            }
        }
    }
}

fn overlaps(placement: &Placement, col: i64, row: i64) -> bool {
    let width = placement.cols.max(1) as i64;
    let height = placement.rows.max(1) as i64;
    col >= placement.col as i64
        && col < placement.col as i64 + width
        && row >= placement.row
        && row < placement.row + height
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
        run_at(graphics, responses, payload, (0, 0), 0)
    }

    fn run_at(
        graphics: &mut Graphics,
        responses: &mut Vec<Vec<u8>>,
        payload: &[u8],
        cursor: (usize, usize),
        absolute_row: usize,
    ) -> Option<Outcome> {
        let mut ctx = Context {
            graphics,
            responses,
            screen: Screen::Main,
            cursor,
            absolute_row,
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

    #[test]
    fn a_client_placement_id_is_acknowledged() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, &rgba("a=T,i=9,p=5", 2, 2));
        let response = String::from_utf8(responses[0].clone()).unwrap();
        assert!(response.contains(",p=5"), "{response:?}");
        assert!(!response.contains(",p=0"), "{response:?}");
    }

    #[test]
    fn an_unnamed_placement_is_not_reported() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, &rgba("a=T,i=9", 2, 2));
        let response = String::from_utf8(responses[0].clone()).unwrap();
        assert!(!response.contains(",p="), "{response:?}");
    }

    #[test]
    fn the_same_placement_replaces_the_first() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(
            &mut graphics,
            &mut responses,
            &rgba("a=T,i=9,p=5,c=1,r=1", 2, 2),
        );
        run(
            &mut graphics,
            &mut responses,
            &rgba("a=p,i=9,p=5,c=3,r=2", 2, 2),
        );
        assert_eq!(graphics.placement_count(), 1);
        let placement = &graphics.placements[0];
        assert_eq!((placement.cols, placement.rows), (3, 2));
    }

    #[test]
    fn unnamed_placements_do_not_replace_each_other() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(
            &mut graphics,
            &mut responses,
            &rgba("a=T,i=9,c=1,r=1", 2, 2),
        );
        run(
            &mut graphics,
            &mut responses,
            &rgba("a=p,i=9,c=1,r=1", 2, 2),
        );
        assert_eq!(graphics.placement_count(), 2);
    }

    #[test]
    fn deleting_by_cursor_uses_the_absolute_row() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        // The image sits at absolute row 10; the cursor is on screen row 3.
        run_at(
            &mut graphics,
            &mut responses,
            &rgba("a=T,i=1,c=1,r=1", 2, 2),
            (0, 3),
            10,
        );
        assert_eq!(graphics.placement_count(), 1);
        run_at(&mut graphics, &mut responses, b"Ga=d,d=c", (0, 3), 10);
        assert_eq!(graphics.placement_count(), 0);
    }

    #[test]
    fn deleting_by_position_uses_the_absolute_row() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        // Six history rows above the screen, so `y=1` is absolute row 6.
        run_at(
            &mut graphics,
            &mut responses,
            &rgba("a=T,i=1,c=1,r=1", 2, 2),
            (0, 0),
            6,
        );
        run_at(
            &mut graphics,
            &mut responses,
            b"Ga=d,d=p,x=1,y=1",
            (0, 0),
            6,
        );
        assert_eq!(graphics.placement_count(), 0);
    }

    #[test]
    fn capital_deletes_free_the_image_data() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(
            &mut graphics,
            &mut responses,
            &rgba("a=T,i=1,c=1,r=1", 2, 2),
        );
        run(&mut graphics, &mut responses, b"Ga=d,d=x,x=1");
        assert_eq!(graphics.placement_count(), 0);
        assert_eq!(graphics.image_count(), 1);

        run(
            &mut graphics,
            &mut responses,
            &rgba("a=T,i=1,c=1,r=1", 2, 2),
        );
        run(&mut graphics, &mut responses, b"Ga=d,d=X,x=1");
        assert_eq!(graphics.image_count(), 0);
    }

    #[test]
    fn deleting_all_images_on_screen_frees_their_data() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(
            &mut graphics,
            &mut responses,
            &rgba("a=T,i=1,c=1,r=1", 2, 2),
        );
        run(&mut graphics, &mut responses, b"Ga=d,d=A");
        assert_eq!(graphics.placement_count(), 0);
        assert_eq!(graphics.image_count(), 0);
    }

    #[test]
    fn a_delete_aborts_an_incomplete_upload() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, b"Ga=t,i=5,m=1;AAAA");
        assert!(graphics.upload.is_some());
        run(&mut graphics, &mut responses, b"Ga=d,d=A");
        assert!(graphics.upload.is_none());
    }

    #[test]
    fn a_new_transmit_does_not_join_an_abandoned_upload() {
        let mut graphics = Graphics::default();
        let mut responses = Vec::new();
        run(&mut graphics, &mut responses, b"Ga=t,i=5,m=1;AAAA");
        run(&mut graphics, &mut responses, &rgba("a=t,i=6", 2, 2));
        assert!(graphics.image(6).is_some());
        assert!(graphics.image(5).is_none());
    }
}
