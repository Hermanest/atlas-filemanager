#![allow(clippy::disallowed_methods)]
// reason: pdftoppm invocation + temp file cleanup run on blocking workers.
//! First-page render through Poppler's `pdftoppm`.

use std::path::Path;
use std::process::Command;

use atlas_model::preview_cache::PreviewResult;

use super::super::MAX_PDF_PREVIEW_EDGE;

/// Render with `pdftoppm` from `PATH`.
pub(super) fn pdftoppm_preview(path: &Path) -> PreviewResult {
    let output_prefix =
        std::env::temp_dir().join(format!("atlas-pdf-preview-{}", uuid::Uuid::new_v4()));
    let png_path = output_prefix.with_extension("png");
    let mut cmd = Command::new("pdftoppm");
    cmd.args([
        "-f",
        "1",
        "-l",
        "1",
        "-scale-to",
        MAX_PDF_PREVIEW_EDGE,
        "-png",
        "-singlefile",
    ])
    .arg(path)
    .arg(&output_prefix);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = match cmd.output() {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return PreviewResult::Error("PDF preview unavailable: pdftoppm not found".to_string());
        }
        Err(e) => return PreviewResult::Error(format!("Could not start pdftoppm: {e}")),
    };
    if !output.status.success() {
        let _ = std::fs::remove_file(&png_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return PreviewResult::Error(format!("Could not render PDF: {}", stderr.trim()));
    }
    let img = match image::open(&png_path) {
        Ok(img) => img,
        Err(e) => {
            let _ = std::fs::remove_file(&png_path);
            return PreviewResult::Error(format!("Could not decode PDF preview: {e}"));
        }
    };
    let _ = std::fs::remove_file(&png_path);
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    PreviewResult::Pdf {
        rgba: rgba.into_raw(),
        width: width as usize,
        height: height as usize,
    }
}
