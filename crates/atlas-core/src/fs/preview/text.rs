use std::path::Path;

use atlas_model::preview_cache::PreviewResult;
use atlas_model::previewer::Previewer;

use super::syntax::highlight_text;

pub(super) struct FallbackPreviewer;

impl Previewer for FallbackPreviewer {
    fn id(&self) -> &str {
        "fallback"
    }

    fn extensions(&self) -> &[&str] {
        &[]
    }

    fn preview(&self, path: &Path) -> PreviewResult {
        if crate::fs::archive::is_archive_path(path) {
            super::archive::preview_archive_listing(path)
        } else {
            preview_text(path, &super::syntax_key(path))
        }
    }

    fn preview_bytes(&self, bytes: &[u8], ext: &str) -> Option<PreviewResult> {
        Some(preview_text_bytes(bytes.to_vec(), ext))
    }
}

fn preview_text(path: &Path, ext: &str) -> PreviewResult {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return PreviewResult::Error(e.to_string()),
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let ft = meta.file_type();
        if ft.is_fifo() || ft.is_socket() || ft.is_char_device() || ft.is_block_device() {
            return PreviewResult::Error(
                "Archivos especiales (FIFO, socket, dispositivo) no están soportados para previsualización"
                    .to_string(),
            );
        }
    }

    if !meta.is_file() {
        return PreviewResult::Error("Not a regular file".to_string());
    }

    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => return PreviewResult::Error(e.to_string()),
    };

    let mut bytes = Vec::new();
    use std::io::Read;
    if let Err(e) = file
        .take(super::MAX_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
    {
        return PreviewResult::Error(e.to_string());
    }

    if bytes.len() > super::MAX_TEXT_BYTES {
        return PreviewResult::Binary { size: meta.len() };
    }
    if let Ok(text) = String::from_utf8(bytes) {
        let lines = highlight_text(&text, ext);
        PreviewResult::Text { lines, text }
    } else {
        PreviewResult::Binary { size: meta.len() }
    }
}

fn preview_text_bytes(bytes: Vec<u8>, ext: &str) -> PreviewResult {
    if bytes.len() > super::MAX_TEXT_BYTES {
        return PreviewResult::Binary {
            size: bytes.len() as u64,
        };
    }
    match String::from_utf8(bytes) {
        Ok(text) => {
            let lines = highlight_text(&text, ext);
            PreviewResult::Text { lines, text }
        }
        Err(e) => PreviewResult::Binary {
            size: e.into_bytes().len() as u64,
        },
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preview_text_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.txt");
        std::fs::write(&path, b"hello world").unwrap();

        let res = preview_text(&path, "txt");
        match res {
            PreviewResult::Text { text, .. } => assert_eq!(text, "hello world"),
            other => panic!("Expected text preview, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_preview_fifo_does_not_hang() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo_path = tmp.path().join("test_fifo");

        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status();
        if let Ok(st) = status {
            if st.success() {
                // Read on another thread, so a hang fails the test instead of stalling it
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(preview_text(&fifo_path, "txt"));
                });
                let preview_result = rx.recv_timeout(std::time::Duration::from_millis(500));

                assert!(
                    preview_result.is_ok(),
                    "preview_text se bloqueó indefinidamente al leer un FIFO"
                );
                assert!(
                    matches!(preview_result.unwrap(), PreviewResult::Error(_)),
                    "preview_text no debe aceptar FIFOs"
                );
            }
        }
    }
}
