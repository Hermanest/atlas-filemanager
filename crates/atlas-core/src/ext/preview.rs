#![allow(clippy::disallowed_methods)]
// reason: extension commands run on blocking workers and must touch files.
//! Extension preview and thumbnail commands as [`Previewer`]s. On every extension
//! (re)load, [`register_previewers`] layers an [`ExtensionPreviewer`] over the
//! built-in previewer of each file type an extension claims; `fs::preview` itself
//! knows nothing about extensions.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use atlas_model::ext_model::{CommandRef, ExtKind};
use atlas_model::preview_cache::{ImageData, PreviewResult, SlidePreview};
use atlas_model::previewer::Previewer;

use super::argv::{approved_program, build_thumb_argv};
use super::Registry;

/// Put this extension registry's preview and thumbnail commands in front of the
/// built-in previewers, replacing those of the previous load.
pub fn register_previewers(extensions: &Registry) {
    let claimed: BTreeSet<String> = extensions
        .extensions
        .iter()
        .filter(|e| e.enabled && e.manifest.kind != ExtKind::Builtin)
        .flat_map(|e| &e.manifest.commands)
        .filter(|cmd| cmd.preview || cmd.thumbnail)
        .inspect(|cmd| {
            if cmd.accepts.any {
                tracing::warn!(
                    "command `{}`: previews and thumbnails ignore `accepts.any`, list the extensions",
                    cmd.id
                );
            }
        })
        .flat_map(|cmd| &cmd.accepts.extensions)
        .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
        .collect();

    let mut registry = crate::fs::preview::registry_mut();
    registry.clear_overrides();
    // One adapter per provider: file types served by the same commands over the
    // same built-in previewer share it.
    let mut adapters: BTreeMap<(String, String, String), ExtensionPreviewer> = BTreeMap::new();

    for ext in claimed {
        let preview = extensions.previewer_for(&ext);
        let thumbnail = extensions.thumbnailer_for(&ext);

        if preview.is_none() && thumbnail.is_none() {
            continue; // required tools are missing
        }

        let base = registry.for_ext(&ext);
        let key = (
            command_key(&preview),
            command_key(&thumbnail),
            base.id().to_owned(),
        );

        adapters
            .entry(key)
            .or_insert_with(|| ExtensionPreviewer::new(preview, thumbnail, base))
            .push_ext(ext);
    }

    for adapter in adapters.into_values() {
        registry.register_override(Arc::new(adapter));
    }
}

fn command_key(cmd: &Option<CommandRef>) -> String {
    cmd.as_ref()
        .map(|cmd| format!("{}/{}", cmd.ext_id, cmd.command.id))
        .unwrap_or_default()
}

struct ExtensionPreviewer {
    id: String,
    exts: Vec<&'static str>,
    owned_exts: Vec<String>,
    preview: Option<CommandRef>,
    thumbnail: Option<CommandRef>,
    base: Arc<dyn Previewer>,
}

impl ExtensionPreviewer {
    fn new(
        preview: Option<CommandRef>,
        thumbnail: Option<CommandRef>,
        base: Arc<dyn Previewer>,
    ) -> Self {
        let mut providers: Vec<&str> = [&preview, &thumbnail]
            .into_iter()
            .flatten()
            .map(|cmd| cmd.ext_id.as_str())
            .collect();
        providers.dedup();

        Self {
            id: providers.join("+"),
            exts: Vec::new(),
            owned_exts: Vec::new(),
            preview,
            thumbnail,
            base,
        }
    }

    #[allow(unsafe_code)]
    // reason: `extensions()` must return `&[&str]` borrowed from owned strings.
    fn push_ext(&mut self, ext: String) {
        // SAFETY: the text lives in `ext`'s heap buffer, which doesn't move. Strings
        // in `owned_exts` are never removed or mutated, so the buffer lives as long as `self`.
        let borrowed: &'static str = unsafe { &*(ext.as_str() as *const str) };
        self.owned_exts.push(ext);
        self.exts.push(borrowed);
    }
}

impl Previewer for ExtensionPreviewer {
    fn id(&self) -> &str {
        &self.id
    }

    fn extensions(&self) -> &[&str] {
        &self.exts
    }

    fn preview(&self, path: &Path) -> PreviewResult {
        // Commands write temp files, so private files keep the built-in preview.
        let Some(cmd) = self
            .preview
            .clone()
            .filter(|_| !crate::vault::live::is_private(path))
        else {
            return self.base.preview(path);
        };

        command_preview(&cmd, path)
    }

    fn thumbnail(&self, path: &Path, max_edge: u32) -> Option<ImageData> {
        // Commands write temp files, so private files keep the built-in thumbnail.
        let Some(cmd) = self
            .thumbnail
            .as_ref()
            .filter(|_| !crate::vault::live::is_private(path))
        else {
            return self.base.thumbnail(path, max_edge);
        };

        let (rgba, width, height) = run_thumbnailer(path, &cmd.command.run, &cmd.tools, max_edge)?;

        Some(ImageData {
            rgba,
            width,
            height,
        })
    }

    fn preview_bytes(&self, bytes: &[u8], ext: &str) -> Option<PreviewResult> {
        self.base.preview_bytes(bytes, ext)
    }

    fn preview_max_bytes(&self, ext: &str) -> Option<usize> {
        self.base.preview_max_bytes(ext)
    }

    fn supports_static_preview(&self) -> bool {
        self.base.supports_static_preview()
    }

    fn supports_thumbnail(&self) -> bool {
        self.base.supports_thumbnail()
    }

    fn renders_via_temp_files(&self) -> bool {
        self.base.renders_via_temp_files()
    }

    fn renders_via_external_process(&self) -> bool {
        self.thumbnail.is_some() || self.base.renders_via_external_process()
    }
}

/// Run a thumbnailer command with `{output}` set to a temp PNG and downscale the
/// result. `None` on any failure.
fn run_thumbnailer(
    input: &Path,
    run_tmpl: &str,
    tools: &HashMap<String, PathBuf>,
    max_edge: u32,
) -> Option<(Vec<u8>, usize, usize)> {
    let output = std::env::temp_dir().join(format!("atlas-extthumb-{}.png", uuid::Uuid::new_v4()));
    let argv = build_thumb_argv(run_tmpl, input, &output);
    let (program, args) = argv.split_first()?;
    let program = approved_program(tools, program)?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let ran = cmd.output();
    let ok = matches!(&ran, Ok(out) if out.status.success());
    let decoded = if ok {
        ::image::open(&output).ok().map(|img| {
            let thumb = img.thumbnail(max_edge, max_edge).to_rgba8();
            let (w, h) = (thumb.width() as usize, thumb.height() as usize);
            (thumb.into_raw(), w, h)
        })
    } else {
        None
    };
    let _ = std::fs::remove_file(&output);
    decoded
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ExtPreview {
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        #[serde(default)]
        truncated: bool,
    },
    Document {
        #[serde(default)]
        title: String,
        blocks: Vec<String>,
        #[serde(default)]
        truncated: bool,
    },
    Presentation {
        slides: Vec<ExtSlide>,
        #[serde(default)]
        truncated: bool,
    },
    Error {
        message: String,
    },
}

#[derive(serde::Deserialize)]
struct ExtSlide {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Vec<String>,
}

fn command_preview(cmd: &CommandRef, input: &Path) -> PreviewResult {
    use atlas_model::ext_model::PreviewOutput;
    let ext = match cmd.command.output {
        PreviewOutput::Image => "png",
        _ => "json",
    };
    let output =
        std::env::temp_dir().join(format!("atlas-preview-{}.{}", uuid::Uuid::new_v4(), ext));
    let argv = build_thumb_argv(&cmd.command.run, input, &output);
    let Some((program, args)) = argv.split_first() else {
        return PreviewResult::Error("Preview extension has no command".into());
    };
    let Some(program) = approved_program(&cmd.tools, program) else {
        return PreviewResult::Error(format!("preview uses undeclared tool: {program}"));
    };
    let mut cmd_proc = std::process::Command::new(program);
    cmd_proc.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd_proc.creation_flags(0x0800_0000);
    }
    let ran = cmd_proc.output();
    let result = match ran {
        Ok(out) if out.status.success() => match cmd.command.output {
            PreviewOutput::Image => crate::fs::preview::document::image_file_to_preview(&output),
            _ => std::fs::read_to_string(&output)
                .map_err(|e| e.to_string())
                .and_then(|json| ext_preview_from_json(&json))
                .unwrap_or_else(PreviewResult::Error),
        },
        Ok(out) => PreviewResult::Error(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(e) => PreviewResult::Error(e.to_string()),
    };
    let _ = std::fs::remove_file(output);
    result
}

fn ext_preview_from_json(json: &str) -> Result<PreviewResult, String> {
    match serde_json::from_str::<ExtPreview>(json).map_err(|e| e.to_string())? {
        ExtPreview::Table {
            headers,
            rows,
            truncated,
        } => Ok(PreviewResult::Table {
            headers,
            rows,
            truncated,
        }),
        ExtPreview::Document {
            title,
            blocks,
            truncated,
        } => Ok(PreviewResult::Document {
            title,
            blocks,
            truncated,
        }),
        ExtPreview::Presentation { slides, truncated } => Ok(PreviewResult::Presentation {
            slides: slides
                .into_iter()
                .map(|s| SlidePreview {
                    title: s.title,
                    body: s.body,
                })
                .collect(),
            truncated,
        }),
        ExtPreview::Error { message } => Ok(PreviewResult::Error(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(id: &str) -> CommandRef {
        let manifest = atlas_model::ext_model::Manifest::parse(&format!(
            r#"
id = "ext"
name = "Ext"
[[commands]]
id = "{id}"
title = "Cmd"
run = "tool {{input}} {{output}}"
"#
        ))
        .unwrap();
        CommandRef {
            ext_id: "ext".into(),
            ext_dir: PathBuf::new(),
            kind: manifest.kind,
            sidecar: None,
            command: manifest.commands[0].clone(),
            tools: HashMap::new(),
        }
    }

    #[test]
    fn extensions_survive_growth_and_moves() {
        let mut adapter = ExtensionPreviewer::new(
            None,
            Some(command("t")),
            crate::fs::preview::registry().fallback(),
        );
        let exts: Vec<String> = (0..100).map(|i| format!("ext{i}")).collect();
        for ext in &exts {
            adapter.push_ext(ext.clone()); // forces `owned_exts` to reallocate
        }
        let adapter: Arc<dyn Previewer> = Arc::new(adapter); // moves the struct
        assert_eq!(
            adapter.extensions(),
            exts.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[test]
    fn adapter_keeps_the_replaced_previewer_for_everything_else() {
        let image = crate::fs::preview::registry().for_ext("png");
        let preview_only = ExtensionPreviewer::new(Some(command("p")), None, image.clone());
        assert_eq!(preview_only.id(), "ext");
        assert!(preview_only.supports_thumbnail());
        assert!(preview_only.supports_static_preview());
        assert!(!preview_only.renders_via_external_process());

        let thumb_only = ExtensionPreviewer::new(
            None,
            Some(command("t")),
            crate::fs::preview::registry().fallback(),
        );
        assert!(thumb_only.renders_via_external_process());
        assert!(!thumb_only.supports_thumbnail());
    }

    #[test]
    fn invalid_preview_json_becomes_error() {
        assert!(ext_preview_from_json("{ nope").is_err());
    }
}
