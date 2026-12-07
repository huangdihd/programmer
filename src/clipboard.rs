// Copyright (C) 2026 huangdihd
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.

use std::io::Write;

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

#[derive(Debug)]
pub struct ClipboardImage {
    /// Encoded image bytes: the original file for copied files, PNG otherwise.
    pub bytes: Vec<u8>,
    pub source_path: Option<std::path::PathBuf>,
    pub width: usize,
    pub height: usize,
}

/// Reads images from the system clipboard.
///
/// Copied image files win over pixel data: Finder (and other file managers)
/// put the file's *icon* on the clipboard next to its URL, so reading pixels
/// first would attach a generic "PNG" icon instead of the file. Raw pixel data
/// (screenshots, "Copy Image") is encoded as PNG.
///
/// An empty vector means the clipboard holds no image. Other clipboard or
/// image failures are returned so the TUI can surface them.
pub fn read_images() -> Result<Vec<ClipboardImage>, String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|error| format!("failed to open clipboard: {error}"))?;
    if let Ok(paths) = clipboard.get().file_list()
        && !paths.is_empty()
    {
        return read_image_files(&paths);
    }
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(arboard::Error::ContentNotAvailable) => return Ok(Vec::new()),
        Err(error) => return Err(format!("failed to read clipboard image: {error}")),
    };

    let png = encode_rgba(image.width, image.height, &image.bytes)?;

    Ok(vec![ClipboardImage {
        bytes: png,
        source_path: None,
        width: image.width,
        height: image.height,
    }])
}

/// Loads the image files among `paths` as-is (no re-encoding, so a JPEG stays
/// a compact JPEG). Non-image files are skipped; if none are images, that is
/// an error rather than a silent fallback to the clipboard's icon pixels.
fn read_image_files(paths: &[std::path::PathBuf]) -> Result<Vec<ClipboardImage>, String> {
    let mut images = Vec::new();
    for path in paths {
        let Ok(reader) =
            image::ImageReader::open(path).and_then(|reader| reader.with_guessed_format())
        else {
            continue;
        };
        if reader.format().is_none() {
            continue;
        }
        let Ok((width, height)) = reader.into_dimensions() else {
            continue;
        };
        let size = std::fs::metadata(path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?
            .len();
        if size > crate::commands::MAX_IMAGE_BYTES {
            return Err(format!(
                "{} is {size} bytes; limit is {}",
                path.display(),
                crate::commands::MAX_IMAGE_BYTES
            ));
        }
        let bytes = std::fs::read(path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        images.push(ClipboardImage {
            source_path: Some(
                std::fs::canonicalize(path)
                    .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?,
            ),
            bytes,
            width: width as usize,
            height: height as usize,
        });
    }
    if images.is_empty() {
        return Err("the copied files are not images".to_string());
    }
    Ok(images)
}

fn encode_rgba(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let encoded_width =
        u32::try_from(width).map_err(|_| "clipboard image width is too large".to_string())?;
    let encoded_height =
        u32::try_from(height).map_err(|_| "clipboard image height is too large".to_string())?;
    let expected_len = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "clipboard image dimensions are too large".to_string())?;
    if rgba.len() != expected_len {
        return Err(format!(
            "clipboard returned invalid RGBA data: expected {expected_len} bytes, got {}",
            rgba.len()
        ));
    }

    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(
            rgba,
            encoded_width,
            encoded_height,
            ExtendedColorType::Rgba8,
        )
        .map_err(|error| format!("failed to encode clipboard image: {error}"))?;
    Ok(png)
}

/// Copies text to the system clipboard. On Windows this writes UTF-16 straight
/// to the clipboard via the Win32 API; elsewhere it pipes to the platform's
/// clipboard command. If that fails, it falls back to the OSC 52 escape
/// sequence, which most modern terminals translate into a clipboard write.
/// Returns false when every method failed.
pub fn copy(text: &str) -> bool {
    #[cfg(windows)]
    {
        // The old path piped UTF-8 bytes to `clip`, which decodes stdin using
        // the console codepage (e.g. GBK/936 on Chinese Windows) — so any
        // non-ASCII text landed in the clipboard as mojibake. The Win32 API
        // takes UTF-16 directly and preserves it.
        if set_clipboard_windows(text) {
            return true;
        }
        osc52(text).is_ok()
    }
    #[cfg(not(windows))]
    {
        for (cmd, args) in commands() {
            if pipe_to(cmd, args, text) {
                return true;
            }
        }
        osc52(text).is_ok()
    }
}

#[cfg(not(windows))]
fn commands() -> &'static [(&'static str, &'static [&'static str])] {
    if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    }
}

#[cfg(not(windows))]
fn pipe_to(cmd: &str, args: &[&str], text: &str) -> bool {
    use std::process::{Command, Stdio};
    let child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return false };
    let written = child
        .stdin
        .take()
        .and_then(|mut stdin| stdin.write_all(text.as_bytes()).ok())
        .is_some();
    written && matches!(child.wait(), Ok(status) if status.success())
}

/// Write `text` to the Windows clipboard as `CF_UNICODETEXT` (UTF-16LE). Returns
/// false on any failure so the caller can fall back to OSC 52.
#[cfg(windows)]
fn set_clipboard_windows(text: &str) -> bool {
    use std::os::raw::c_void;

    const GMEM_MOVEABLE: u32 = 0x0002;
    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, mem: *mut c_void) -> *mut c_void;
        fn CloseClipboard() -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(mem: *mut c_void) -> i32;
        fn GlobalFree(mem: *mut c_void) -> *mut c_void;
    }

    // UTF-16LE with a terminating NUL, as CF_UNICODETEXT requires.
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        let mut ok = false;
        if EmptyClipboard() != 0 {
            let handle = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if !handle.is_null() {
                let dst = GlobalLock(handle);
                if !dst.is_null() {
                    std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst as *mut u16, utf16.len());
                    GlobalUnlock(handle);
                    // On success the system owns the memory; on failure free it.
                    if !SetClipboardData(CF_UNICODETEXT, handle).is_null() {
                        ok = true;
                    } else {
                        GlobalFree(handle);
                    }
                } else {
                    GlobalFree(handle);
                }
            }
        }
        CloseClipboard();
        ok
    }
}

fn osc52(text: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    write!(stdout, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
    stdout.flush()
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod image_tests {
    use super::encode_rgba;

    #[test]
    fn rgba_is_encoded_as_png() {
        let png = encode_rgba(1, 1, &[255, 0, 0, 255]).expect("valid RGBA");

        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn invalid_rgba_length_is_rejected() {
        let error = encode_rgba(2, 1, &[0; 4]).expect_err("one pixel is missing");

        assert!(error.contains("expected 8 bytes"));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::raw::c_void;

    /// Read `CF_UNICODETEXT` back off the clipboard, for verifying [`copy`].
    fn read_clipboard() -> Option<String> {
        const CF_UNICODETEXT: u32 = 13;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn OpenClipboard(hwnd: *mut c_void) -> i32;
            fn GetClipboardData(format: u32) -> *mut c_void;
            fn CloseClipboard() -> i32;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalLock(mem: *mut c_void) -> *mut c_void;
            fn GlobalUnlock(mem: *mut c_void) -> i32;
        }
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            let result = if handle.is_null() {
                None
            } else {
                let ptr = GlobalLock(handle) as *const u16;
                if ptr.is_null() {
                    None
                } else {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let s = String::from_utf16_lossy(slice);
                    GlobalUnlock(handle);
                    Some(s)
                }
            };
            CloseClipboard();
            result
        }
    }

    #[test]
    fn copy_roundtrips_unicode_without_mojibake() {
        // The exact failure the user hit: non-ASCII went through `clip` and came
        // back garbled. A native UTF-16 write must preserve it byte-for-byte.
        let text = "résumé unavailable — hello 🌍";
        assert!(
            set_clipboard_windows(text),
            "native clipboard write should succeed"
        );
        assert_eq!(read_clipboard().as_deref(), Some(text));
    }
}

#[cfg(test)]
mod image_file_tests {
    use super::*;

    #[test]
    fn copied_image_files_are_read_as_is_and_other_files_skipped() {
        let dir = std::env::temp_dir().join(format!("programmer-clipboard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png_path = dir.join("shot.png");
        let png = encode_rgba(3, 2, &[255; 3 * 2 * 4]).unwrap();
        std::fs::write(&png_path, &png).unwrap();
        let text_path = dir.join("notes.txt");
        std::fs::write(&text_path, "not an image").unwrap();

        let images = read_image_files(&[text_path.clone(), png_path]).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].bytes, png);
        assert_eq!((images[0].width, images[0].height), (3, 2));

        assert!(read_image_files(&[text_path]).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
