//! File backing for user image attachments; API images retain their original data URL.
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_openai::types::responses::{InputContent, InputImageContent};
use base64::Engine;

static TEMPORARY_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::temp_dir().join(format!(
        "programmer-images-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ))
});

/// Owned by main, not a static (statics are not dropped on process exit).
pub(crate) struct TemporaryImagesCleanup;
impl Drop for TemporaryImagesCleanup {
    fn drop(&mut self) {
        if let Some(directory) = LazyLock::get(&TEMPORARY_DIRECTORY) {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

pub(crate) fn save(
    image: &InputImageContent,
    source: Option<&Path>,
    directory: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(source) = source {
        return std::path::absolute(source).map_err(|error| error.to_string());
    }
    let directory = directory.unwrap_or_else(|| &TEMPORARY_DIRECTORY);
    let encoded = image
        .image_url
        .as_deref()
        .and_then(|url| url.strip_prefix("data:"))
        .and_then(|url| url.split_once(";base64,"))
        .ok_or("image has no encoded data")?
        .1;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| error.to_string())?;
    let kind = crate::commands::detect_image(&bytes).ok_or("unsupported image encoding")?;
    std::fs::create_dir_all(directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    let directory = std::fs::canonicalize(directory).map_err(|error| error.to_string())?;
    let mut next = 1u64;
    for entry in std::fs::read_dir(&directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        if let Some(number) = entry
            .path()
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<u64>().ok())
        {
            next = next.max(number.checked_add(1).ok_or("image sequence exhausted")?);
        }
    }
    let path = directory.join(format!("{next}.{}", kind.extension()));
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    file.write_all(&bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(path)
}

pub(crate) fn annotation(number: usize, path: &Path) -> InputContent {
    InputContent::InputText(format!("[Image #{number}: {}]", path.display()).into())
}

pub(crate) fn is_annotation(text: &str) -> bool {
    text.strip_prefix("[Image #")
        .and_then(|text| text.split_once(": "))
        .is_some_and(|(number, path)| {
            !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && path.ends_with(']')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_bytes_sequence_sources_and_deletion() {
        let root =
            std::env::temp_dir().join(format!("programmer-image-test-{}", uuid::Uuid::new_v4()));
        let manager = crate::session::SessionManager::for_test(root.join("sessions"));
        let directory = manager.images_directory("test-session");
        let bytes = b"\x89PNG\r\n\x1a\noriginal bytes";
        let image = crate::commands::image_content_from_bytes(bytes).unwrap();
        let first = save(&image, None, Some(&directory)).unwrap();
        assert_eq!(first.file_name().unwrap(), "1.png");
        assert_eq!(std::fs::read(&first).unwrap(), bytes);
        let restored_manager = crate::session::SessionManager::for_test(root.join("sessions"));
        let second = save(
            &image,
            None,
            Some(&restored_manager.images_directory("test-session")),
        )
        .unwrap();
        assert_eq!(second.file_name().unwrap(), "2.png");
        let original = root.join("original.png");
        std::fs::write(&original, bytes).unwrap();
        assert_eq!(
            save(&image, Some(&original), Some(&directory)).unwrap(),
            original
        );
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);
        let blocked = root.join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();
        assert!(save(&image, None, Some(&blocked.join("images"))).is_err());
        manager.delete("test-session").unwrap();
        assert!(!directory.exists());
        assert!(original.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
