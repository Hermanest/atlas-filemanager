use std::path::PathBuf;

use atlas_model::app_state::BgResult;
use atlas_model::pane::TabId;
use atlas_model::preview_cache::{DirPreviewEntry, PreviewResult, DIR_PREVIEW_LIMIT};

use super::registry;
use super::MAX_TEXT_BYTES;

pub async fn load_archive_preview(
    tab: TabId,
    archive: PathBuf,
    inner: PathBuf,
    tx: flume::Sender<BgResult>,
) {
    let ext = inner
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let result = {
        let inner2 = inner.clone();
        tokio::task::spawn_blocking(move || -> PreviewResult {
            if super::is_cloud_placeholder(&archive) {
                return super::offline_preview();
            }
            let provider = match crate::fs::archive::open_with(&archive, None) {
                Some(p) => p,
                None => return PreviewResult::Error("Formato de archivo no soportado".into()),
            };
            let mut reader = match provider.read_bytes(&inner2) {
                Ok(r) => r,
                Err(e) => return PreviewResult::Error(e.to_string()),
            };

            let previewer = registry().for_ext(&ext);
            let cap = previewer.preview_max_bytes(&ext).unwrap_or(MAX_TEXT_BYTES);

            let mut buf = Vec::with_capacity(cap.min(1024 * 1024));
            let mut tmp = [0u8; 65536];
            loop {
                use std::io::Read as _;
                match reader.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.len() >= cap {
                            break;
                        }
                    }
                    Err(e) => return PreviewResult::Error(e.to_string()),
                }
            }

            previewer
                .preview_bytes(&buf, &ext)
                .or_else(|| registry().fallback().preview_bytes(&buf, &ext))
                .unwrap_or(PreviewResult::Binary {
                    size: buf.len() as u64,
                })
        })
        .await
        .unwrap_or_else(|e| PreviewResult::Error(e.to_string()))
    };

    let _ = tx.send(BgResult::PreviewReady {
        tab,
        path: inner,
        result,
    });
}

/// Listing preview for an archive file: root entries (dirs first) plus totals
/// over the whole tree, walked breadth-first with an entry budget.
pub(super) fn preview_archive_listing(archive: &std::path::Path) -> PreviewResult {
    const WALK_BUDGET: usize = 20_000;
    if super::is_cloud_placeholder(archive) {
        return super::offline_preview();
    }
    let Some(provider) = crate::fs::archive::open(archive) else {
        return PreviewResult::Error("Unsupported archive format".into());
    };
    let root = match provider.list(std::path::Path::new("")) {
        Ok(entries) => entries,
        Err(e) => return PreviewResult::Error(e.to_string()),
    };
    let (mut total_count, mut total_size) = (0usize, 0u64);
    let mut queue: std::collections::VecDeque<PathBuf> = std::collections::VecDeque::new();
    for entry in &root {
        total_count += 1;
        total_size += entry.size().unwrap_or(0);
        if entry.kind() == atlas_model::file_entry::FileKind::Dir {
            queue.push_back(entry.path());
        }
    }
    while let Some(dir) = queue.pop_front() {
        if total_count >= WALK_BUDGET {
            break;
        }
        for entry in provider.list(&dir).unwrap_or_default() {
            total_count += 1;
            total_size += entry.size().unwrap_or(0);
            if entry.kind() == atlas_model::file_entry::FileKind::Dir {
                queue.push_back(entry.path());
            }
        }
    }
    let mut entries: Vec<DirPreviewEntry> = root
        .iter()
        .map(|entry| DirPreviewEntry {
            name: entry.name.to_string(),
            path: archive.join(entry.path()),
            is_dir: entry.kind() == atlas_model::file_entry::FileKind::Dir,
            size: entry.size(),
            extension: entry.extension().map(|e| e.to_lowercase().to_string()),
        })
        .collect();
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries.truncate(DIR_PREVIEW_LIMIT);
    PreviewResult::Dir {
        entries,
        total_count,
        total_size,
    }
}
