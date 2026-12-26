use std::{env, fmt::Write, fs, fs::File, io::BufReader, path::Path, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=splash.png");
    println!("cargo:rerun-if-changed=src/start.S");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("none") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let splash = encode_splash(&manifest_dir.join("splash.png"));
    fs::write(out_dir.join("splash.rs"), splash).unwrap();

    println!(
        "cargo:rustc-link-arg-bin=pocketsplash=-T{}",
        manifest_dir.join("linker.ld").display()
    );
}

/// Turns the image into (length, color) runs. A run never crosses a row.
fn encode_splash(path: &Path) -> String {
    let file = BufReader::new(File::open(path).unwrap());
    let mut reader = png::Decoder::new(file).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgb);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);

    let mut runs: Vec<(u16, [u8; 3])> = Vec::new();
    for row in pixels.chunks_exact(info.line_size) {
        let row_start = runs.len();
        for pixel in row.chunks_exact(3) {
            let color = [pixel[0], pixel[1], pixel[2]];
            match runs[row_start..].last_mut() {
                Some((count, last)) if *last == color => *count += 1,
                _ => runs.push((1, color)),
            }
        }
    }

    let mut source = String::new();
    writeln!(source, "pub const WIDTH: usize = {};", info.width).unwrap();
    writeln!(source, "pub const HEIGHT: usize = {};", info.height).unwrap();
    writeln!(
        source,
        "pub static RUNS: [(u16, [u8; 3]); {}] = {runs:?};",
        runs.len()
    )
    .unwrap();
    source
}
