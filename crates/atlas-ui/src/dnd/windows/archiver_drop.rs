//! Drops from archivers. 7-Zip (`%TEMP%\7zE…`) and WinRAR (`%TEMP%\Rar$DRa…`)
//! extract the dragged items into a folder of their own under TEMP and delete
//! that folder as soon as `Drop` returns. Atlas transfers after `Drop` (from
//! the UI queue, possibly after a conflict prompt), so it found nothing left:
//! "No such file exists" (#86). Explorer works because it copies inside `Drop`.
//!
//! While the drop is still in progress, such items are held in Atlas's own
//! staging folder (`%TEMP%\atlas-dnd`) and the transfer reads them from there.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Staging folders older than this are left over from finished transfers.
const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) fn staging_root(temp: &Path) -> PathBuf {
    temp.join("atlas-dnd")
}

/// The items to transfer for a drop of `paths`. When every item comes from an
/// archiver's extraction folder under `temp`, they are held in a fresh
/// staging folder and the held copies are returned. Otherwise, or if holding
/// fails, `paths` comes back unchanged: a user's own files are never touched.
// reason: the archiver deletes its files when Drop returns, so they must be
// held synchronously inside Drop. Same-volume hard links make this instant.
#[allow(clippy::disallowed_methods)]
pub(crate) fn hold(paths: Vec<PathBuf>, temp: &Path) -> Vec<PathBuf> {
    if paths.is_empty() || !paths.iter().all(|path| from_archiver(path, temp)) {
        return paths;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let folder = staging_root(temp).join(format!("held-{stamp}"));
    let mut held = Vec::with_capacity(paths.len());
    for path in &paths {
        let Some(name) = path.file_name() else {
            let _ = std::fs::remove_dir_all(&folder);
            return paths;
        };
        let target = folder.join(name);
        if let Err(error) = keep(path, &target) {
            tracing::warn!(%error, path = %path.display(), "could not hold an archiver drop");
            let _ = std::fs::remove_dir_all(&folder);
            return paths;
        }
        held.push(target);
    }
    tracing::info!(items = held.len(), folder = %folder.display(), "held an archiver drop");
    held
}

/// Whether `path` sits in an archiver's extraction folder directly under
/// `temp`. TEMP may be spelled short (`C:\Users\ABCDEF~1\…`) by one side and
/// long by the other, so both spellings are compared.
fn from_archiver(path: &Path, temp: &Path) -> bool {
    let in_folder = |path: &Path, temp: &Path| {
        path.strip_prefix(temp)
            .ok()
            .and_then(|rest| rest.components().next())
            .is_some_and(|first| {
                let name = first.as_os_str().to_string_lossy().to_ascii_lowercase();
                name.starts_with("7z") || name.starts_with("rar$")
            })
    };
    in_folder(path, temp) || in_folder(&long_form(path), &long_form(temp))
}

fn long_form(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_path_buf(),
        |full| {
            let text = full.to_string_lossy();
            PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
        },
    )
}

/// Recreate `from` (a file or a folder tree) at `to`: files hard-linked so the
/// data outlives the archiver's names, or copied when linking is not possible.
#[allow(clippy::disallowed_methods)] // reason: see `hold`.
fn keep(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(from)?.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            keep(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::hard_link(from, to).or_else(|_| std::fs::copy(from, to).map(|_| ()))
}

/// Remove staging folders left by earlier drops, off the UI thread.
pub(crate) fn sweep_stale(temp: &Path) {
    let root = staging_root(temp);
    std::thread::spawn(move || {
        #[allow(clippy::disallowed_methods)] // reason: background thread.
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let stale = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE_AFTER));
            if stale {
                #[allow(clippy::disallowed_methods)] // reason: background thread.
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    });
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // reason: test fixtures on disk.
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("atlas-archiver-drop-{name}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn archiver_items_survive_the_archiver_deleting_its_folder() {
        let temp = scratch("held");
        let extracted = temp.join("7zE1234");
        std::fs::create_dir_all(extracted.join("photos")).unwrap();
        std::fs::write(extracted.join("notes.txt"), b"notes").unwrap();
        std::fs::write(extracted.join("photos").join("a.jpg"), b"jpg").unwrap();

        let held = hold(
            vec![extracted.join("notes.txt"), extracted.join("photos")],
            &temp,
        );
        // 7-Zip removes its folder as soon as the drop returns.
        std::fs::remove_dir_all(&extracted).unwrap();

        assert_eq!(held.len(), 2);
        assert!(held
            .iter()
            .all(|path| path.starts_with(staging_root(&temp))));
        assert_eq!(std::fs::read(&held[0]).unwrap(), b"notes");
        assert_eq!(std::fs::read(held[1].join("a.jpg")).unwrap(), b"jpg");
        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn other_drops_are_left_alone() {
        let temp = scratch("untouched");
        let own = temp.join("Documents").join("report.docx");
        let winrar = temp.join("Rar$DRa1.234").join("report.docx");
        for path in [&own, &winrar] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        // A user's own folder under TEMP, alone or mixed with an archiver drop.
        assert_eq!(hold(vec![own.clone()], &temp), vec![own.clone()]);
        assert_eq!(
            hold(vec![own.clone(), winrar.clone()], &temp),
            vec![own.clone(), winrar.clone()]
        );
        assert!(!staging_root(&temp).exists());
        // WinRAR alone is held.
        assert_ne!(hold(vec![winrar.clone()], &temp), vec![winrar]);
        std::fs::remove_dir_all(&temp).unwrap();
    }
}
