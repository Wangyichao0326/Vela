//! Native clipboard reads and bounded image encoding, outside the state reducer.

use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::prelude::*;
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, codecs::png::PngEncoder};
use vela_protocol::ImageInput;

use super::{AppError, AppRunner, clipboard::use_native};
use crate::contracts::{ClipboardItem, ComposerEvent, InputEvent};
use crate::input::normalize::sanitize_paste;
use crate::state::{AppCommand, ClipboardResult, StateEvent};

const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_PIXELS: u64 = 32_000_000;

impl AppRunner {
    pub(super) async fn paste_clipboard(&mut self) -> Result<Vec<AppCommand>, AppError> {
        let store = self.state.store();
        let backend = store.config.tui_config.input.clipboard_backend;
        let result = if use_native(backend) {
            let root = store.effective_working_directory().to_owned();
            let budget = store.composer.buffer.remaining_image_budget();
            // Keep input order so a subsequent Enter cannot overtake the paste.
            let task = tokio::task::spawn_blocking(move || read_clipboard(&root, budget));
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(Err(ClipboardResult::PasteFailed))
        } else {
            Err(ClipboardResult::PasteFailed)
        };
        let event = match result {
            Ok(event) => StateEvent::Input(InputEvent::Composer(event)),
            Err(error) => StateEvent::Clipboard(error),
        };
        Ok(self.state.dispatch(event)?)
    }
}

fn read_clipboard(root: &Path, budget: usize) -> Result<ComposerEvent, ClipboardResult> {
    let mut clipboard = arboard::Clipboard::new().map_err(|_| ClipboardResult::PasteFailed)?;
    // File managers may also publish a thumbnail and text. Prefer the original selection.
    if let Ok(paths) = clipboard.get().file_list()
        && !paths.is_empty()
    {
        return file_items(paths, root, budget);
    }
    if let Ok(image) = clipboard.get_image() {
        let item = screenshot(&image, budget)?;
        return Ok(ComposerEvent::Attach(vec![item]));
    }
    clipboard
        .get_text()
        .ok()
        .and_then(|text| sanitize_paste(&text))
        .map(ComposerEvent::Paste)
        .ok_or(ClipboardResult::PasteFailed)
}

fn file_items(
    paths: Vec<PathBuf>,
    root: &Path,
    mut budget: usize,
) -> Result<ComposerEvent, ClipboardResult> {
    let mut items = Vec::with_capacity(paths.len());
    for path in paths {
        if !path.is_absolute() || !path.is_file() {
            return Err(ClipboardResult::InvalidFile);
        }
        if matches!(
            ImageFormat::from_path(&path),
            Ok(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif)
        ) {
            let image = image_file(&path, budget)?;
            budget -= image.data.len();
            items.push(ClipboardItem::Image(image));
        } else {
            let name = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_str()
                .filter(|name| !name.contains(char::is_control))
                .ok_or(ClipboardResult::InvalidFile)?;
            items.push(ClipboardItem::File(name.to_owned()));
        }
    }
    Ok(ComposerEvent::Attach(items))
}

fn image_file(path: &Path, budget: usize) -> Result<ImageInput, ClipboardResult> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| {
            file.take(MAX_IMAGE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| ClipboardResult::InvalidFile)?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ClipboardResult::ImageTooLarge);
    }
    let format = image::guess_format(&bytes).map_err(|_| ClipboardResult::InvalidFile)?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif
    ) {
        return Err(ClipboardResult::InvalidFile);
    }
    let (width, height) = ImageReader::with_format(Cursor::new(&bytes), format)
        .into_dimensions()
        .map_err(|_| ClipboardResult::InvalidFile)?;
    check_dimensions(width, height)?;
    encode_image(&bytes, format, width, height, budget)
}

fn check_dimensions(width: u32, height: u32) -> Result<(), ClipboardResult> {
    if width == 0 || height == 0 {
        return Err(ClipboardResult::InvalidFile);
    }
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(ClipboardResult::ImageTooLarge);
    }
    Ok(())
}

fn screenshot(
    image: &arboard::ImageData<'_>,
    budget: usize,
) -> Result<ClipboardItem, ClipboardResult> {
    let width = u32::try_from(image.width).map_err(|_| ClipboardResult::ImageTooLarge)?;
    let height = u32::try_from(image.height).map_err(|_| ClipboardResult::ImageTooLarge)?;
    check_dimensions(width, height)?;
    if image.bytes.len() != image.width * image.height * 4 {
        return Err(ClipboardResult::InvalidFile);
    }
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&image.bytes, width, height, ExtendedColorType::Rgba8)
        .map_err(|_| ClipboardResult::InvalidFile)?;
    encode_image(&png, ImageFormat::Png, width, height, budget).map(ClipboardItem::Image)
}

fn encode_image(
    bytes: &[u8],
    format: ImageFormat,
    width: u32,
    height: u32,
    budget: usize,
) -> Result<ImageInput, ClipboardResult> {
    if bytes.len() > MAX_IMAGE_BYTES || bytes.len().div_ceil(3) * 4 > budget {
        return Err(ClipboardResult::ImageTooLarge);
    }
    Ok(ImageInput {
        media_type: format.to_mime_type().to_owned(),
        data: BASE64_STANDARD.encode(bytes).into(),
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_rgba_and_preserves_mixed_file_order() -> Result<(), Box<dyn std::error::Error>> {
        let pixel = arboard::ImageData {
            width: 1,
            height: 1,
            bytes: [11, 22, 33, 255].as_slice().into(),
        };
        let Ok(ClipboardItem::Image(image)) = screenshot(&pixel, 1024) else {
            return Err("screenshot failed".into());
        };
        assert_eq!(image.media_type, "image/png");
        let png = BASE64_STANDARD.decode(&image.data[..])?;
        assert_eq!(
            image::load_from_memory(&png)?.into_rgba8().as_raw()[..],
            pixel.bytes[..]
        );
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("文 件.txt");
        let photo = dir.path().join("shot.PNG");
        std::fs::write(&file, "private file contents")?;
        std::fs::write(&photo, png)?;
        let paths = vec![file, photo.clone()];
        assert_eq!(
            file_items(paths.clone(), dir.path(), 1024),
            Ok(ComposerEvent::Attach(vec![
                ClipboardItem::File("文 件.txt".into()),
                ClipboardItem::Image(image),
            ]))
        );
        assert_eq!(
            file_items(paths.clone(), dir.path(), 1),
            Err(ClipboardResult::ImageTooLarge)
        );
        std::fs::write(photo, "not a PNG")?;
        assert_eq!(
            file_items(paths, dir.path(), 1024),
            Err(ClipboardResult::InvalidFile)
        );
        Ok(())
    }
}
