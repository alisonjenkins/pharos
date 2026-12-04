//! Run the sound check (spec 050) on files and print what it finds, for
//! tuning its thresholds against real recordings.
//!
//! `cargo run -p pharos-transcode --example sound_check -- FILE...`
//!
//! Prints only the first 12 characters of each file name, so output pasted
//! into an issue or a PR does not carry a library's contents.

use pharos_transcode::sound_check::check_sound;
use std::path::Path;
use std::time::{Duration, Instant};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let ffmpeg = pharos_transcode::worker::exec::ffmpeg_bin();
    let mut clean = 0usize;
    for arg in std::env::args().skip(1) {
        let path = Path::new(&arg);
        let name: String = path
            .file_name()
            .map(|n| n.to_string_lossy().chars().take(12).collect())
            .unwrap_or_default();
        let started = Instant::now();
        match check_sound(&ffmpeg, path, Duration::from_secs(3600)).await {
            Ok(r) if r.label() == "clean" => {
                clean += 1;
                println!(
                    "{name}…  clean  {} s in {:.1} s",
                    r.decoded_ms / 1000,
                    started.elapsed().as_secs_f64()
                );
            }
            Ok(r) => {
                println!(
                    "{name}…  {}  {} s in {:.1} s: {}",
                    r.label(),
                    r.decoded_ms / 1000,
                    started.elapsed().as_secs_f64(),
                    r.summary()
                );
                for f in &r.findings {
                    let s = f.start_ms / 1000;
                    println!(
                        "    {} {}:{:02}.{:03} {}",
                        f.shape.label(),
                        s / 60,
                        s % 60,
                        f.start_ms % 1000,
                        f.detail
                    );
                }
            }
            Err(e) => println!("{name}…  no answer: {e}"),
        }
    }
    println!("clean files: {clean}");
}
