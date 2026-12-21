//! Export the unbadged window and tray artwork for Explorer and the web app.

use image::{
    ExtendedColorType::Rgba8,
    ImageEncoder,
    codecs::{
        ico::{IcoEncoder, IcoFrame},
        png::PngEncoder,
    },
};
use std::{fs, path::Path};
use vilicus_helper::icon::rgba;

fn main() -> image::ImageResult<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/icons");
    fs::create_dir_all(&dir)?;
    let frames = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]
        .into_iter()
        .map(|size| IcoFrame::as_png(&rgba(size), size, size, Rgba8))
        .collect::<Result<Vec<_>, _>>()?;
    IcoEncoder::new(fs::File::create(dir.join("vilicus.ico"))?).encode_images(&frames)?;
    for size in [180, 192, 512] {
        let mut pixels = rgba(size);
        // iOS applies its own corner mask and expects an opaque image.
        if size == 180 {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        let file = fs::File::create(dir.join(format!("vilicus-{size}.png")))?;
        PngEncoder::new(file).write_image(&pixels, size, size, Rgba8)?;
    }
    Ok(())
}
