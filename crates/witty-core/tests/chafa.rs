//! A real client must find the graphics support on its own.
//!
//! chafa picks Sixel only after probing the terminal, so this runs the real
//! binary against a pseudo terminal and checks what it decides to send.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::time::{Duration, Instant};

use witty_core::pty::{PtyEvent, PtySession};
use witty_core::term::Terminal;

fn write_png(path: &Path) {
    let file = File::create(path).expect("create the test image");
    let mut encoder = png::Encoder::new(BufWriter::new(file), 16, 16);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("write the png header");
    let pixels: Vec<u8> = (0..16 * 16).flat_map(|_| [255u8, 0, 0, 255]).collect();
    writer.write_image_data(&pixels).expect("write the pixels");
}

fn have_chafa() -> bool {
    std::process::Command::new("chafa")
        .arg("--version")
        .output()
        .is_ok()
}

#[test]
fn chafa_detects_sixel_and_sends_an_image() {
    if !have_chafa() {
        return;
    }
    let dir = std::env::temp_dir().join("witty-chafa-test");
    std::fs::create_dir_all(&dir).expect("create the temp dir");
    let image = dir.join("red.png");
    write_png(&image);

    let mut term = Terminal::new(80, 24, 1000);
    term.state_mut().set_cell_size(8, 16);
    let mut pty = PtySession::spawn(
        "chafa",
        &["--size".into(), "10x5".into(), image.display().to_string()],
        80,
        24,
        640,
        384,
        || {},
    )
    .expect("spawn chafa");

    // Answer the terminal's queries and watch what chafa does with the replies.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut exited = false;
    while Instant::now() < deadline && !exited {
        while let Some(event) = pty.try_recv() {
            match event {
                PtyEvent::Data(data) => term.advance(&data),
                PtyEvent::Exit => exited = true,
                _ => {}
            }
        }
        let responses = term.take_responses().concat();
        if !responses.is_empty() {
            pty.write(&responses).expect("answer the query");
        }
        if term.state().graphics.image_count() > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let graphics = &term.state().graphics;
    assert_eq!(
        graphics.image_count(),
        1,
        "chafa should have sent one sixel image"
    );
    let placement = &graphics.placements[0];
    let image = graphics
        .image(placement.image)
        .expect("the image is stored");
    assert!(
        image.width > 1 && image.height > 1,
        "the image is not empty"
    );
}
