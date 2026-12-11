use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use crate::preview_cache::{ImageData, PreviewResult};

pub type PreviewFuture<'a> = Pin<Box<dyn Future<Output = PreviewResult> + Send + 'a>>;

/// A decoder for one family of files, registered under the extensions it handles.
pub trait Previewer: Send + Sync {
    /// Name shown in registration errors.
    fn id(&self) -> &str;

    /// Lowercase extensions without the leading dot.
    fn extensions(&self) -> &[&str];

    /// Full inspector preview.
    fn preview<'a>(&'a self, path: &'a Path) -> PreviewFuture<'a>;

    /// Thumbnail with its longest edge at most `max_edge`. Blocking.
    fn thumbnail(&self, _path: &Path, _max_edge: u32) -> Option<ImageData> {
        None
    }

    /// Preview from in-memory bytes (an archive entry). `None` hands them to the
    /// fallback.
    fn preview_bytes(&self, _bytes: &[u8], _ext: &str) -> Option<PreviewResult> {
        None
    }

    /// Most bytes [`Previewer::preview_bytes`] reads for `ext`; `None` uses the
    /// caller's default.
    fn preview_max_bytes(&self, _ext: &str) -> Option<usize> {
        None
    }

    /// The file itself is a picture (an image, a video frame, a 3D render).
    fn supports_static_preview(&self) -> bool {
        false
    }

    /// Whether [`Previewer::thumbnail`] is implemented.
    fn supports_thumbnail(&self) -> bool {
        false
    }

    /// Renders through temporary files or OS caches, so private files are not
    /// previewed automatically.
    fn renders_via_temp_files(&self) -> bool {
        false
    }

    /// Runs an external program, so callers should queue it with the
    /// other slow, process-bound thumbnails.
    fn renders_via_external_process(&self) -> bool {
        false
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegisterError {
    DuplicateExtension {
        ext: String,
        existing: String,
        rejected: String,
    },
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateExtension {
                ext,
                existing,
                rejected,
            } => write!(
                f,
                "extension `{ext}` of previewer `{rejected}` is already registered by `{existing}`"
            ),
        }
    }
}

impl std::error::Error for RegisterError {}

pub struct PreviewRegistry {
    previewers: Vec<Arc<dyn Previewer>>,
    by_ext: HashMap<String, usize>,
    by_ext_overrides: HashMap<String, Arc<dyn Previewer>>,
    fallback: Arc<dyn Previewer>,
}

impl PreviewRegistry {
    /// Creates an instance of PreviewRegistry. `fallback` handles extensionless files and unregistered extensions.
    pub fn new(fallback: Arc<dyn Previewer>) -> Self {
        Self {
            previewers: Vec::new(),
            by_ext: HashMap::new(),
            by_ext_overrides: HashMap::new(),
            fallback,
        }
    }

    /// Adds `previewer` under each of its extensions. Fails without registering
    /// anything if any of those extensions is already taken.
    pub fn register(&mut self, previewer: Arc<dyn Previewer>) -> Result<(), RegisterError> {
        let exts: Vec<String> = previewer
            .extensions()
            .iter()
            .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
            .collect();

        for (i, ext) in exts.iter().enumerate() {
            let existing = self
                .by_ext
                .get(ext)
                .map(|&index| self.previewers[index].id().to_owned())
                .or_else(|| exts[..i].contains(ext).then(|| previewer.id().to_owned()));

            if let Some(existing) = existing {
                let err = RegisterError::DuplicateExtension {
                    ext: ext.clone(),
                    existing,
                    rejected: previewer.id().to_owned(),
                };

                tracing::error!("{err}");
                return Err(err);
            }
        }

        let index = self.previewers.len();
        self.previewers.push(previewer);
        self.by_ext.extend(exts.into_iter().map(|ext| (ext, index)));

        Ok(())
    }

    /// Acts like `register`, but the previewer's extensions take over
    /// from whatever previewers already handle them instead of being rejected.
    pub fn register_override(&mut self, previewer: Arc<dyn Previewer>) {
        for ext in previewer.extensions() {
            let ext = ext.trim_start_matches('.').to_ascii_lowercase();
            self.by_ext_overrides.insert(ext, previewer.clone());
        }
    }

    /// Drop every `register_override`, so `register`ed previewers apply again.
    pub fn clear_overrides(&mut self) {
        self.by_ext_overrides.clear();
    }

    pub fn fallback(&self) -> Arc<dyn Previewer> {
        self.fallback.clone()
    }

    /// Previewer for the extension of `path`, or the fallback.
    pub fn for_path(&self, path: impl AsRef<Path>) -> Arc<dyn Previewer> {
        let ext = path
            .as_ref()
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        self.for_ext_ignore_case(ext)
    }

    /// `PreviewRegistry::for_ext` for an extension in any case.
    pub fn for_ext_ignore_case(&self, ext: &str) -> Arc<dyn Previewer> {
        if ext.bytes().any(|b| b.is_ascii_uppercase()) {
            self.for_ext(&ext.to_ascii_lowercase())
        } else {
            self.for_ext(ext)
        }
    }

    /// Previewer for a lowercase extension, or the fallback.
    pub fn for_ext(&self, ext: &str) -> Arc<dyn Previewer> {
        if let Some(previewer) = self.by_ext_overrides.get(ext) {
            return previewer.clone();
        }
        
        self.by_ext.get(ext).map_or_else(
            || self.fallback.clone(),
            |&index| self.previewers[index].clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(&'static str, &'static [&'static str]);

    impl Previewer for Fake {
        fn id(&self) -> &str {
            self.0
        }

        fn extensions(&self) -> &[&str] {
            self.1
        }

        fn preview<'a>(&'a self, _path: &'a Path) -> PreviewFuture<'a> {
            Box::pin(async { PreviewResult::Binary { size: 0 } })
        }
    }

    fn registry() -> PreviewRegistry {
        PreviewRegistry::new(Arc::new(Fake("fallback", &[])))
    }

    #[test]
    fn looks_up_by_extension_or_falls_back() {
        let mut registry = registry();
        registry
            .register(Arc::new(Fake("image", &["png", ".JPG"])))
            .unwrap();
        assert_eq!(registry.for_ext("png").id(), "image");
        assert_eq!(registry.for_ext("jpg").id(), "image");
        assert_eq!(registry.for_ext("rs").id(), "fallback");
        assert_eq!(registry.for_ext("").id(), "fallback");
        assert_eq!(registry.for_ext("PNG").id(), "fallback");
        assert_eq!(registry.for_ext_ignore_case("PNG").id(), "image");
        assert_eq!(registry.for_path("dir/photo.JPG").id(), "image");
    }

    #[test]
    fn duplicate_extension_rejects_the_whole_previewer() {
        let mut registry = registry();
        registry
            .register(Arc::new(Fake("image", &["png"])))
            .unwrap();
        let err = registry
            .register(Arc::new(Fake("other", &["psd", "png"])))
            .unwrap_err();
        assert_eq!(
            err,
            RegisterError::DuplicateExtension {
                ext: "png".into(),
                existing: "image".into(),
                rejected: "other".into(),
            }
        );
        assert_eq!(registry.for_ext("psd").id(), "fallback");
    }

    #[test]
    fn override_takes_only_its_own_extensions() {
        let mut registry = registry();
        registry
            .register(Arc::new(Fake("image", &["png", "jpg"])))
            .unwrap();
        registry.register_override(Arc::new(Fake("custom", &[".PNG"])));
        assert_eq!(registry.for_ext("png").id(), "custom");
        assert_eq!(registry.for_ext("jpg").id(), "image");

        registry.clear_overrides();
        assert_eq!(registry.for_ext("png").id(), "image");
    }

    #[test]
    fn duplicate_within_one_previewer_is_rejected() {
        let err = registry()
            .register(Arc::new(Fake("twice", &["md", "MD"])))
            .unwrap_err();
        assert_eq!(
            err,
            RegisterError::DuplicateExtension {
                ext: "md".into(),
                existing: "twice".into(),
                rejected: "twice".into(),
            }
        );
    }
}
