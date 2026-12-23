//! Validation and encoding of image attachments passed over the local socket.

use std::path::Path;

use base64::Engine as _;

pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_IMAGES_PER_PROMPT: usize = 4;

const IMAGE_TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("webp", "image/webp"),
    ("gif", "image/gif"),
    ("bmp", "image/bmp"),
];

fn image_mime(path: &Path) -> Option<&'static str> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)?;
    IMAGE_TYPES
        .iter()
        .find_map(|(ext, mime)| (*ext == extension).then_some(*mime))
}

/// Validate a client-provided image path and return its canonical path.
pub fn validate_image_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("image path must not be empty".to_string());
    }
    let path = Path::new(trimmed);
    let canonical = std::fs::canonicalize(path)
        .map_err(|error| format!("image path {trimmed} is not accessible: {error}"))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|error| format!("inspect image {}: {error}", canonical.display()))?;
    if !meta.is_file() {
        return Err(format!("image path is not a file: {}", canonical.display()));
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image is too large: {} ({} bytes, max {} bytes)",
            canonical.display(),
            meta.len(),
            MAX_IMAGE_BYTES
        ));
    }
    if image_mime(&canonical).is_none() {
        let extension = canonical
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        return Err(format!(
            "unsupported image extension for {}: {extension}",
            canonical.display()
        ));
    }
    Ok(canonical.to_string_lossy().into_owned())
}

pub fn validate_images(images: &[String]) -> Result<Vec<String>, String> {
    if images.len() > MAX_IMAGES_PER_PROMPT {
        return Err(format!(
            "too many images: {} (max {})",
            images.len(),
            MAX_IMAGES_PER_PROMPT
        ));
    }
    images
        .iter()
        .map(|path| validate_image_path(path))
        .collect()
}

/// Encode one validated image path as a provider data URL.
pub fn image_data_url(path: &str) -> Result<String, String> {
    if path.starts_with("data:") {
        return Ok(path.to_string());
    }
    let canonical = validate_image_path(path)?;
    let mime = image_mime(Path::new(&canonical))
        .ok_or_else(|| format!("unsupported image extension: {canonical}"))?;
    let bytes = std::fs::read(&canonical)
        .map_err(|error| format!("cannot read image {canonical}: {error}"))?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!("data:{mime};base64,{encoded}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsupported_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("note.txt");
        std::fs::write(&path, "not an image").unwrap();
        let err = validate_image_path(&path.to_string_lossy()).unwrap_err();
        assert!(err.contains("unsupported image extension"), "{err}");
    }
}
