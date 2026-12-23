#![allow(dead_code)]
// reason: retained API surface not exercised by every GPUI flow yet
// reason: preview generation + temp-file cleanup run on background workers, never
// the gpui render thread; the sync-fs ban targets UI-foreground blocking.
#![allow(clippy::disallowed_methods)]

mod archive;
mod audio;
mod dir;
pub(crate) mod document;
mod image;
mod linux_thumb;
mod markdown;
pub mod metadata;
mod model3d;
pub mod syntax;
mod text;
mod video;

pub use archive::load_archive_preview;
pub use linux_thumb::freedesktop_thumbnail;

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Metadata-only guard for automatic reads. A failed attribute query is treated
/// conservatively: automatic previews must never hydrate an offline cloud file.
/// Metadata rows (resolution, duration, codec) for a video, via ffprobe.
pub fn video_exif(path: &std::path::Path) -> Vec<(String, String)> {
    video::video_exif(path)
}

pub fn is_cloud_placeholder(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        atlas_win_space::directory::is_cloud_placeholder(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

fn offline_preview() -> PreviewResult {
    PreviewResult::Error(
        "Archivo disponible solo en la nube. Descárgalo para previsualizarlo.".into(),
    )
}

use atlas_model::app_state::BgResult;
use atlas_model::pane::TabId;
use atlas_model::preview_cache::{ImageData, MultiPreviewKey, PreviewResult};
use atlas_model::previewer::{PreviewRegistry, Previewer};

use audio::AudioPreviewer;
use document::{DocumentPreviewer, PdfPreviewer};
use image::ImagePreviewer;
use markdown::MarkdownPreviewer;
use model3d::ModelPreviewer;
use text::FallbackPreviewer;
use video::VideoPreviewer;

pub(crate) const MAX_TEXT_BYTES: usize = 256 * 1024;
pub(crate) const MAX_IMAGE_PREVIEW_EDGE: u32 = 1600;
pub(crate) const MAX_MULTI_THUMBNAIL_EDGE: u32 = 384;
pub(crate) const MAX_PDF_PREVIEW_EDGE: &str = "1024";

static REGISTRY: LazyLock<RwLock<PreviewRegistry>> = LazyLock::new(|| {
    let mut registry = PreviewRegistry::new(Arc::new(FallbackPreviewer));

    let builtins: [Arc<dyn Previewer>; 7] = [
        Arc::new(ImagePreviewer),
        Arc::new(VideoPreviewer),
        Arc::new(AudioPreviewer),
        Arc::new(PdfPreviewer),
        Arc::new(ModelPreviewer),
        Arc::new(DocumentPreviewer),
        Arc::new(MarkdownPreviewer),
    ];

    for previewer in builtins {
        registry
            .register(previewer)
            .expect("built-in previewers share an extension");
    }

    RwLock::new(registry)
});

pub fn registry() -> RwLockReadGuard<'static, PreviewRegistry> {
    REGISTRY.read().unwrap_or_else(PoisonError::into_inner)
}

pub fn registry_mut() -> RwLockWriteGuard<'static, PreviewRegistry> {
    REGISTRY.write().unwrap_or_else(PoisonError::into_inner)
}

pub async fn load_preview(tab: TabId, path: PathBuf, tx: flume::Sender<BgResult>) {
    let result = if crate::vault::is_private_path(&path) {
        PreviewResult::Binary { size: 0 }
    } else if is_cloud_placeholder(&path) {
        offline_preview()
    } else if path.is_dir() {
        dir::preview_dir(&path).await
    } else {
        let previewer = registry().for_ext(&syntax_key(&path));

        if previewer.renders_via_temp_files() && crate::vault::live::is_private(&path) {
            PreviewResult::Binary {
                size: std::fs::metadata(&path).map_or(0, |m| m.len()),
            }
        } else {
            let path = path.clone();
            tokio::task::spawn_blocking(move || previewer.preview(&path))
                .await
                .unwrap_or_else(|e| PreviewResult::Error(e.to_string()))
        }
    };

    let _ = tx.send(BgResult::PreviewReady { tab, path, result });
}

pub fn load_thumbnail(path: &std::path::Path, max_edge: u32) -> Option<ImageData> {
    if is_cloud_placeholder(path) || std::fs::metadata(path).is_ok_and(|m| m.len() == 0) {
        return None;
    }

    let previewer = registry().for_path(path);

    let cached = || {
        let (rgba, width, height) = freedesktop_thumbnail(path, max_edge)?;

        Some(ImageData {
            rgba,
            width,
            height,
        })
    };

    // The desktop's cache is cheaper than starting a process
    if previewer.renders_via_external_process() {
        return cached().or_else(|| previewer.thumbnail(path, max_edge));
    }

    let decoded = if previewer.supports_thumbnail() {
        previewer.thumbnail(path, max_edge)
    } else {
        // Also tried for other types: the decoder sniffs mislabeled images
        ImagePreviewer.thumbnail(path, max_edge)
    };

    decoded.or_else(cached)
}

pub async fn load_multi_thumbnail(
    tab: TabId,
    key: MultiPreviewKey,
    path: PathBuf,
    tx: flume::Sender<BgResult>,
) {
    let thumbnail_path = path.clone();
    let decoded =
        tokio::task::spawn_blocking(move || load_thumbnail(&thumbnail_path, MAX_MULTI_THUMBNAIL_EDGE))
            .await
            .ok()
            .flatten();

    let Some(ImageData {
        rgba,
        width,
        height,
    }) = decoded
    else {
        return;
    };

    let _ = tx.send(BgResult::MultiPreviewThumbnailReady {
        tab,
        key,
        path,
        rgba,
        width,
        height,
    });
}

fn syntax_key(path: &std::path::Path) -> String {
    // Extensionless files like `Makefile` and `Dockerfile` use their name for syntax.
    path.extension()
        .or_else(|| path.file_name())
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{load_thumbnail, registry, registry_mut};
    use atlas_model::preview_cache::{ImageData, PreviewResult};
    use atlas_model::previewer::Previewer;
    use std::path::Path;
    use std::sync::Arc;

    /// Like an extension thumbnailer over a type with no built-in thumbnail.
    struct ExternalThumbnailer;

    impl Previewer for ExternalThumbnailer {
        fn id(&self) -> &'static str {
            "external"
        }

        fn extensions(&self) -> &'static [&'static str] {
            &["atlas-external-thumb"]
        }

        fn preview(&self, _path: &Path) -> PreviewResult {
            PreviewResult::Binary { size: 0 }
        }

        fn thumbnail(&self, _path: &Path, max_edge: u32) -> Option<ImageData> {
            Some(ImageData {
                rgba: vec![0; 4],
                width: max_edge as usize,
                height: 1,
            })
        }

        fn renders_via_external_process(&self) -> bool {
            true
        }
    }

    #[test]
    fn external_thumbnailers_run_without_a_built_in_thumbnail() {
        registry_mut().register_override(Arc::new(ExternalThumbnailer));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.atlas-external-thumb");
        std::fs::write(&path, b"x").unwrap();

        assert_eq!(load_thumbnail(&path, 64).unwrap().width, 64);
    }

    fn preview_bytes(bytes: &[u8], ext: &str) -> PreviewResult {
        let registry = registry();
        registry
            .for_ext(ext)
            .preview_bytes(bytes, ext)
            .or_else(|| registry.fallback().preview_bytes(bytes, ext))
            .unwrap()
    }

    #[test]
    fn archive_bytes_route_like_before() {
        assert!(matches!(
            preview_bytes(b"a,b\n1,2", "csv"),
            PreviewResult::Table { .. }
        ));
        assert!(matches!(
            preview_bytes(b"# Hi", "md"),
            PreviewResult::Markdown { .. }
        ));
        assert!(matches!(
            preview_bytes(b"v 0 0 0", "obj"),
            PreviewResult::Text { .. }
        ));
        assert!(matches!(
            preview_bytes(b"x", "pdf"),
            PreviewResult::Binary { size: 1 }
        ));
        assert!(matches!(
            preview_bytes(&[0xff, 0xfe], "xlsx"),
            PreviewResult::Binary { size: 2 }
        ));
    }

    #[test]
    fn builtins_register_without_conflicts() {
        for (ext, id) in [
            ("png", "image"),
            ("svg", "image"),
            ("mkv", "video"),
            ("flac", "audio"),
            ("pdf", "pdf"),
            ("stl", "model3d"),
            ("xlsx", "document"),
            ("psd", "document"),
            ("md", "markdown"),
            ("zip", "fallback"),
            ("rs", "fallback"),
            ("", "fallback"),
        ] {
            assert_eq!(registry().for_ext(ext).id(), id, "{ext}");
        }
    }
}
