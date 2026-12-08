//! Recursive folder-size resolution for file listings.
//!
//! Tier 1 asks `atlas-search-service` (instant O(1) lookups backed by NTFS MFT
//! `$DATA` sizes + live USN Journal deltas when the elevated service is active).
//! Tier 2 computes any remaining directories on bounded background threads with
//! immediate cancellation and zero cloud-placeholder hydration.

use crate::search::service::WindowsServiceBackend;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Resolve recursive byte sizes for `dirs`, emitting batches progressively via
/// `emit`. Directories in `cached_skip` still check the live MFT/USN service
/// (so cached entries update instantly when files changed) but skip the slower
/// fallback disk walk.
pub fn resolve_folder_sizes(
    dirs: &[PathBuf],
    cached_skip: &HashSet<PathBuf>,
    cancel: &Arc<AtomicBool>,
    mut emit: impl FnMut(Vec<(PathBuf, u64)>),
) {
    if dirs.is_empty() || cancel.load(Ordering::Relaxed) {
        return;
    }

    // Tier 1: instant lookup against the live MFT/USN ledger in atlas-search-service.
    let mut unresolved = Vec::new();
    let mut service_hits = Vec::new();
    match WindowsServiceBackend::new().folder_sizes(dirs) {
        Ok(sizes) if sizes.len() == dirs.len() => {
            for (dir, size) in dirs.iter().zip(sizes) {
                match size {
                    Some(bytes) => service_hits.push((dir.clone(), bytes)),
                    None if !cached_skip.contains(dir) => unresolved.push(dir.clone()),
                    None => {}
                }
            }
        }
        _ => {
            for dir in dirs {
                if !cached_skip.contains(dir) {
                    unresolved.push(dir.clone());
                }
            }
        }
    }

    if !service_hits.is_empty() && !cancel.load(Ordering::Relaxed) {
        emit(service_hits);
    }

    if unresolved.is_empty() || cancel.load(Ordering::Relaxed) {
        return;
    }

    // Tier 2: bounded parallel directory walk for non-NTFS, removable, Linux,
    // or unelevated/MSIX sessions where the MFT ledger isn't active.
    let worker_count = std::thread::available_parallelism()
        .map_or(2, |n| n.get().clamp(2, 4))
        .min(unresolved.len());

    if worker_count <= 1 {
        let mut batch = Vec::new();
        let mut last_flush = Instant::now();
        for dir in &unresolved {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(bytes) = walk_dir_size(dir, cancel) {
                batch.push((dir.clone(), bytes));
                if last_flush.elapsed() >= Duration::from_millis(50) || batch.len() >= 16 {
                    emit(std::mem::take(&mut batch));
                    last_flush = Instant::now();
                }
            }
        }
        if !batch.is_empty() && !cancel.load(Ordering::Relaxed) {
            emit(batch);
        }
        return;
    }

    let queue = Arc::new(unresolved);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = flume::unbounded::<(PathBuf, u64)>();

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let queue = Arc::clone(&queue);
        let next_idx = Arc::clone(&next_idx);
        let cancel = Arc::clone(cancel);
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
            let Some(dir) = queue.get(idx) else {
                break;
            };
            if let Some(bytes) = walk_dir_size(dir, &cancel) {
                if tx.send((dir.clone(), bytes)).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);

    let mut batch = Vec::new();
    let mut last_flush = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(item) => {
                batch.push(item);
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                if last_flush.elapsed() >= Duration::from_millis(40) || batch.len() >= 16 {
                    emit(std::mem::take(&mut batch));
                    last_flush = Instant::now();
                }
            }
            Err(flume::RecvTimeoutError::Timeout) => {
                if !batch.is_empty() {
                    emit(std::mem::take(&mut batch));
                    last_flush = Instant::now();
                }
            }
            Err(flume::RecvTimeoutError::Disconnected) => break,
        }
    }
    if !batch.is_empty() && !cancel.load(Ordering::Relaxed) {
        emit(batch);
    }
    for handle in handles {
        let _ = handle.join();
    }
}

/// Iterative, symlink-safe recursive byte total for one directory.
/// Never opens file contents, so cloud placeholders (OneDrive/iCloud) are never hydrated.
pub fn walk_dir_size(root: &Path, cancel: &AtomicBool) -> Option<u64> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if let Ok(meta) = fs::symlink_metadata(root) {
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Some(0);
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(meta) = fs::symlink_metadata(root) {
            if meta.file_type().is_symlink() {
                return Some(0);
            }
        }
    }

    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    let mut visited: u32 = 0;

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited = visited.wrapping_add(1);
            if visited & 0x7f == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    continue;
                }
                if ft.is_dir() {
                    stack.push(entry.path());
                } else {
                    total = total.saturating_add(meta.len());
                }
            }
            #[cfg(not(windows))]
            {
                if ft.is_dir() {
                    stack.push(entry.path());
                } else if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }

    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_dir_size_sums_nested_files_and_honors_cancel() {
        let root = std::env::temp_dir().join(format!(
            "atlas-folder-size-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let nested = root.join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join("one.bin"), vec![0u8; 120]).unwrap();
        fs::write(nested.join("two.bin"), vec![1u8; 380]).unwrap();

        let cancel = AtomicBool::new(false);
        assert_eq!(walk_dir_size(&root, &cancel), Some(500));

        cancel.store(true, Ordering::Relaxed);
        assert_eq!(walk_dir_size(&root, &cancel), None);

        let _ = fs::remove_dir_all(&root);
    }
}
