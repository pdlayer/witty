//! Quick parse-throughput check: `cargo run --release -p witty-core --example parse_bench`.

use std::time::Instant;

use witty_core::term::Terminal;

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/opencode/bench_input.txt".into());
    let data = std::fs::read(&path).expect("read the input file");

    let mut best = f64::MAX;
    for _ in 0..5 {
        let mut term = Terminal::new(124, 45, 10_000);
        let start = Instant::now();
        for _ in 0..8 {
            term.advance(&data);
        }
        let elapsed = start.elapsed().as_secs_f64();
        let mb_s = data.len() as f64 * 8.0 / 1_000_000.0 / elapsed;
        println!("{mb_s:.1} MB/s ({:.1} ms)", elapsed * 1000.0);
        best = best.min(elapsed);
    }
    println!(
        "best: {:.1} MB/s",
        data.len() as f64 * 8.0 / 1_000_000.0 / best
    );
}
