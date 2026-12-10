//! Live per-volume recursive folder-size ledger backed by NTFS MFT `$DATA`
//! records and incremental USN Journal deltas.
//!
//! All file/directory identities use the 48-bit NTFS MFT record number so
//! lookups via `GetFileInformationByHandle` match MFT records in O(1) without
//! storing any path strings in memory.

use std::collections::HashMap;
use std::path::Path;

pub const RECORD_MASK: u64 = (1 << 48) - 1;

#[inline]
pub fn record_num(file_ref: u64) -> u64 {
    file_ref & RECORD_MASK
}

/// Compact recursive byte-total ledger for one NTFS volume.
pub struct VolumeSizeLedger {
    pub root_id: u64,
    /// `dir_record_num -> parent_dir_record_num`
    dir_parent: HashMap<u64, u64>,
    /// `dir_record_num -> recursive byte total`
    dir_totals: HashMap<u64, u64>,
    /// `file_record_num -> (parent_dir_record_num, byte_size)`
    files: HashMap<u64, (u64, u64)>,
}

impl VolumeSizeLedger {
    /// Build a volume ledger from `(file_ref, parent_ref, is_dir, byte_size)` tuples
    /// streamed from NTFS `$MFT`.
    pub fn from_records(
        records: impl IntoIterator<Item = (u64, u64, bool, u64)>,
        root_id: u64,
    ) -> Self {
        let root_id = record_num(root_id);
        let mut dir_parent = HashMap::new();
        let mut dir_totals = HashMap::new();
        let mut files = HashMap::new();

        dir_totals.insert(root_id, 0);

        for (id, parent, is_dir, size) in records {
            let id = record_num(id);
            let parent = record_num(parent);
            if is_dir {
                if id != root_id {
                    dir_parent.insert(id, parent);
                }
                dir_totals.entry(id).or_insert(0);
            } else {
                files.insert(id, (parent, size));
            }
        }

        let mut ledger = Self {
            root_id,
            dir_parent,
            dir_totals,
            files,
        };

        // Roll up every non-empty file once along its ancestor directory chain.
        let file_entries: Vec<(u64, u64)> = ledger
            .files
            .values()
            .copied()
            .filter(|(_, size)| *size > 0)
            .collect();
        for (parent, size) in file_entries {
            ledger.add_to_ancestors(parent, size, None);
        }

        ledger
    }

    pub fn dir_count(&self) -> usize {
        self.dir_totals.len()
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Return the recursive byte total for a directory MFT reference.
    pub fn dir_size(&self, dir_ref: u64) -> Option<u64> {
        self.dir_totals.get(&record_num(dir_ref)).copied()
    }

    /// Apply a USN `FILE_DELETE` for either a file or a directory.
    pub fn apply_delete(&mut self, file_ref: u64) {
        let id = record_num(file_ref);
        if let Some((parent, old_size)) = self.files.remove(&id) {
            if old_size > 0 {
                self.sub_from_ancestors(parent, old_size, None);
            }
            return;
        }
        if let Some(old_parent) = self.dir_parent.remove(&id) {
            if let Some(old_total) = self.dir_totals.remove(&id) {
                if old_total > 0 {
                    self.sub_from_ancestors(old_parent, old_total, Some(id));
                }
            }
        }
    }

    /// Apply a USN file creation, modification, or move.
    pub fn apply_file_upsert(&mut self, file_ref: u64, parent_ref: u64, new_size: u64) {
        let id = record_num(file_ref);
        let parent = record_num(parent_ref);
        if let Some((old_parent, old_size)) = self.files.insert(id, (parent, new_size)) {
            if old_parent == parent {
                if new_size > old_size {
                    self.add_to_ancestors(parent, new_size - old_size, None);
                } else if old_size > new_size {
                    self.sub_from_ancestors(parent, old_size - new_size, None);
                }
            } else {
                if old_size > 0 {
                    self.sub_from_ancestors(old_parent, old_size, None);
                }
                if new_size > 0 {
                    self.add_to_ancestors(parent, new_size, None);
                }
            }
        } else if new_size > 0 {
            self.add_to_ancestors(parent, new_size, None);
        }
    }

    /// Apply a USN directory creation or move (transferring its subtree total).
    pub fn apply_dir_upsert(&mut self, dir_ref: u64, parent_ref: u64) {
        let id = record_num(dir_ref);
        let parent = record_num(parent_ref);
        if id == self.root_id || id == parent {
            return;
        }
        let subtree_bytes = *self.dir_totals.entry(id).or_insert(0);
        if let Some(old_parent) = self.dir_parent.insert(id, parent) {
            if old_parent != parent && subtree_bytes > 0 {
                self.sub_from_ancestors(old_parent, subtree_bytes, Some(id));
                self.add_to_ancestors(parent, subtree_bytes, Some(id));
            }
        }
    }

    fn add_to_ancestors(&mut self, start_dir: u64, delta: u64, stop_id: Option<u64>) {
        if delta == 0 {
            return;
        }
        let mut cur = start_dir;
        for _ in 0..128 {
            if stop_id == Some(cur) {
                break;
            }
            if let Some(total) = self.dir_totals.get_mut(&cur) {
                *total = total.saturating_add(delta);
            }
            if cur == self.root_id {
                break;
            }
            let Some(&next) = self.dir_parent.get(&cur) else {
                break;
            };
            if next == cur {
                break;
            }
            cur = next;
        }
    }

    fn sub_from_ancestors(&mut self, start_dir: u64, delta: u64, stop_id: Option<u64>) {
        if delta == 0 {
            return;
        }
        let mut cur = start_dir;
        for _ in 0..128 {
            if stop_id == Some(cur) {
                break;
            }
            if let Some(total) = self.dir_totals.get_mut(&cur) {
                *total = total.saturating_sub(delta);
            }
            if cur == self.root_id {
                break;
            }
            let Some(&next) = self.dir_parent.get(&cur) else {
                break;
            };
            if next == cur {
                break;
            }
            cur = next;
        }
    }
}

/// Look up the volume serial number and 64-bit NTFS file reference number for
/// an existing directory or file path without requesting read access or
/// resolving reparse points. File IDs are only meaningful together with
/// their volume identity: a path below a volume mounted inside another
/// volume (e.g. `C:\Mount`) carries the mounted volume's record numbers, so
/// callers must compare the serial against the ledger's volume before
/// trusting the record number.
#[cfg(windows)]
pub fn path_volume_and_file_id(path: &Path) -> Option<(u32, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) } != 0;
    unsafe { CloseHandle(handle) };
    ok.then_some((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// Open a lightweight handle to an NTFS volume root (`C:\`) suitable for `OpenFileById`.
#[cfg(windows)]
pub struct VolumeRootHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl VolumeRootHandle {
    pub fn open(letter: char) -> Option<Self> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };

        let root = format!("{}:\\", letter.to_ascii_uppercase());
        let wide: Vec<u16> = OsStr::new(&root).encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    /// Query a file's logical byte size directly by its 64-bit NTFS file reference
    /// number using `FILE_READ_ATTRIBUTES` (never opens data streams or hydrates cloud files).
    pub fn file_size_by_id(&self, file_ref: u64) -> Option<u64> {
        use std::mem::size_of;
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            FileIdType, GetFileSizeEx, OpenFileById, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let desc = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 {
                FileId: file_ref as i64,
            },
        };
        let handle = unsafe {
            OpenFileById(
                self.0,
                &desc,
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null_mut(),
                FILE_FLAG_OPEN_REPARSE_POINT,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }
        let mut size: i64 = 0;
        let ok = unsafe { GetFileSizeEx(handle, &mut size) } != 0;
        unsafe { CloseHandle(handle) };
        (ok && size >= 0).then_some(size as u64)
    }
}

#[cfg(windows)]
impl Drop for VolumeRootHandle {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seq(num: u64, generation: u64) -> u64 {
        num | (generation << 48)
    }

    #[test]
    fn rolls_up_nested_mft_records_and_tracks_live_usn_deltas() {
        let root = seq(5, 1);
        let dir_a = seq(10, 2);
        let dir_b = seq(11, 1);
        let dir_sub = seq(12, 3);
        let file1 = seq(100, 1);
        let file2 = seq(101, 4);

        let mut ledger = VolumeSizeLedger::from_records(
            [
                (root, root, true, 0),
                (dir_a, root, true, 0),
                (dir_b, root, true, 0),
                (dir_sub, dir_a, true, 0),
                (file1, dir_sub, false, 1_000),
                (file2, dir_a, false, 500),
            ],
            root,
        );

        assert_eq!(ledger.dir_size(dir_sub), Some(1_000));
        assert_eq!(ledger.dir_size(dir_a), Some(1_500));
        assert_eq!(ledger.dir_size(dir_b), Some(0));
        assert_eq!(ledger.dir_size(root), Some(1_500));
        // Lookup with different upper sequence bits still matches 48-bit record number.
        assert_eq!(ledger.dir_size(12), Some(1_000));

        // Grow file1 from 1_000 -> 2_500
        ledger.apply_file_upsert(file1, dir_sub, 2_500);
        assert_eq!(ledger.dir_size(dir_sub), Some(2_500));
        assert_eq!(ledger.dir_size(dir_a), Some(3_000));
        assert_eq!(ledger.dir_size(root), Some(3_000));

        // Move entire directory dir_sub from dir_a to dir_b
        ledger.apply_dir_upsert(dir_sub, dir_b);
        assert_eq!(ledger.dir_size(dir_a), Some(500));
        assert_eq!(ledger.dir_size(dir_b), Some(2_500));
        assert_eq!(ledger.dir_size(root), Some(3_000));

        // Move file2 from dir_a to dir_b and shrink it to 200
        ledger.apply_file_upsert(file2, dir_b, 200);
        assert_eq!(ledger.dir_size(dir_a), Some(0));
        assert_eq!(ledger.dir_size(dir_b), Some(2_700));
        assert_eq!(ledger.dir_size(root), Some(2_700));

        // Delete file1
        ledger.apply_delete(file1);
        assert_eq!(ledger.dir_size(dir_sub), Some(0));
        assert_eq!(ledger.dir_size(dir_b), Some(200));
        assert_eq!(ledger.dir_size(root), Some(200));
    }
}
