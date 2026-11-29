//! PNG export helper for `Framebuffer`.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use crate::framebuffer::Framebuffer;

/// Save a `Framebuffer` as an RGB PNG file at `path`.
pub fn save_png(fb: &Framebuffer, path: impl AsRef<Path>) -> Result<(), String> {
    let path = path.as_ref();
    let file = File::create(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    let writer = BufWriter::new(file);

    let mut encoder = png::Encoder::new(writer, fb.width, fb.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);

    let mut png_writer = encoder
        .write_header()
        .map_err(|e| format!("failed to write PNG header: {e}"))?;

    let mut rgb = Vec::with_capacity(fb.pixels.len() * 3);
    for &px in &fb.pixels {
        rgb.push(((px >> 16) & 0xFF) as u8);
        rgb.push(((px >> 8) & 0xFF) as u8);
        rgb.push((px & 0xFF) as u8);
    }

    png_writer
        .write_image_data(&rgb)
        .map_err(|e| format!("failed to write PNG data: {e}"))?;

    Ok(())
}
