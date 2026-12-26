//! Regenerates assets/ from src/logo.rs (macOS only, uses iconutil): cargo run --example icons
#[path = "../src/logo.rs"]
#[allow(dead_code)]
mod logo;
use std::fs;

fn png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    let mut e = png::Encoder::new(&mut out, size, size);
    e.set_color(png::ColorType::Rgba);
    e.write_header().unwrap().write_image_data(rgba).unwrap();
    out
}

fn main() {
    let set = "target/KVM.iconset";
    fs::create_dir_all(set).unwrap();
    for s in [16, 32, 128, 256, 512] {
        // macOS icons keep a margin around the tile.
        fs::write(format!("{set}/icon_{s}x{s}.png"), png(s, &logo::tile(s, 2.3))).unwrap();
        fs::write(format!("{set}/icon_{s}x{s}@2x.png"), png(s * 2, &logo::tile(s * 2, 2.3))).unwrap();
    }
    let ok = std::process::Command::new("iconutil").args(["-c", "icns", set, "-o", "assets/kvm.icns"]).status().unwrap();
    assert!(ok.success());

    let images: Vec<(u32, Vec<u8>)> = [16, 20, 24, 32, 40, 48, 64, 256].into_iter().map(|s| (s, png(s, &logo::tile(s, 0.5)))).collect();
    let mut ico: Vec<u8> = [0u16, 1, images.len() as u16].iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut at = 6 + 16 * images.len() as u32;
    for (s, d) in &images {
        ico.extend([*s as u8, *s as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend((d.len() as u32).to_le_bytes());
        ico.extend(at.to_le_bytes());
        at += d.len() as u32;
    }
    images.iter().for_each(|(_, d)| ico.extend(d));
    fs::write("assets/kvm.ico", ico).unwrap();
    fs::write("assets/logo.png", png(512, &logo::tile(512, 0.5))).unwrap();
}
