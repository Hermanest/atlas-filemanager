//! Read-only Windows `ShellNew` template enumeration and file creation.
//!
//! Reads `HKEY_CLASSES_ROOT\.<ext>\ShellNew` (and `.<ext>\<ProgID>\ShellNew`),
//! matching Windows Explorer's "New" submenu so creating e.g. a Microsoft Excel
//! Worksheet or Word Document copies the real template or `Data` payload instead
//! of producing an invalid 0-byte file. Zero registry writes — safe for MSIX.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ,
    REG_BINARY, REG_EXPAND_SZ, REG_SZ,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellNewKind {
    NullFile,
    Data(Vec<u8>),
    TemplateFile(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellNewTemplate {
    /// Leading-dot lowercase extension (e.g. `".xlsx"`, `".docx"`, `".txt"`).
    pub ext: String,
    /// Human-readable display name (e.g. `"Microsoft Excel Worksheet"`).
    pub label: String,
    pub kind: ShellNewKind,
}

static CACHED_TEMPLATES: OnceLock<Vec<ShellNewTemplate>> = OnceLock::new();

/// Cached enumeration of Windows `ShellNew` templates. Safe to call off the UI
/// thread; subsequent calls return a clone of the cached snapshot immediately.
pub fn cached_templates() -> Vec<ShellNewTemplate> {
    CACHED_TEMPLATES.get_or_init(enumerate_templates).clone()
}

/// Enumerate installed `ShellNew` templates from `HKEY_CLASSES_ROOT` (read-only).
pub fn enumerate_templates() -> Vec<ShellNewTemplate> {
    let mut templates = Vec::new();
    let mut index = 0u32;
    let mut name_buf = [0u16; 256];

    loop {
        let mut name_len = name_buf.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                HKEY_CLASSES_ROOT,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        index += 1;
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS {
            continue;
        }
        let subkey = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if !subkey.starts_with('.') || subkey.len() < 2 || subkey.len() > 24 {
            continue;
        }
        let ext_lower = subkey.to_ascii_lowercase();
        // Skip shell-command pseudo-types that don't create normal document files.
        if matches!(
            ext_lower.as_str(),
            ".lnk" | ".library-ms" | ".contact" | ".searchconnector-ms" | ".jnt"
        ) {
            continue;
        }
        if let Some(template) = inspect_extension(&subkey, &ext_lower) {
            templates.push(template);
        }
    }

    // Windows 11 moves Notepad into an MSIX package and removes legacy
    // `HKCR\.txt\ShellNew`, while Explorer still always offers "Text Document".
    if !templates.iter().any(|t| t.ext == ".txt") {
        let label = resolve_txt_fallback_label().unwrap_or_else(|| "Text Document".to_string());
        templates.push(ShellNewTemplate {
            ext: ".txt".to_string(),
            label,
            kind: ShellNewKind::NullFile,
        });
    }

    templates.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.ext.cmp(&b.ext))
    });
    templates.dedup_by(|a, b| a.ext == b.ext);
    templates
}

/// Resolve the OS-localized "Text Document" label on Windows 11 via `.txt\OpenWithProgids`
/// (e.g. `Microsoft.WindowsNotepad`'s `AppX...` ProgID `FriendlyTypeName`).
fn resolve_txt_fallback_label() -> Option<String> {
    let owp = open_hkcr_subkey(r".txt\OpenWithProgids")?;
    let mut found = None;
    let mut index = 0u32;
    let mut name_buf = [0u16; 256];
    loop {
        let mut name_len = name_buf.len() as u32;
        let status = unsafe {
            windows_sys::Win32::System::Registry::RegEnumValueW(
                owp,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        index += 1;
        if status != ERROR_SUCCESS || name_len == 0 {
            continue;
        }
        let prog_id = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        if prog_id.starts_with("AppX") {
            if let Some(label) = resolve_prog_id_label(&prog_id) {
                found = Some(label);
                break;
            }
        }
    }
    unsafe { RegCloseKey(owp) };
    found
}

fn inspect_extension(raw_ext: &str, ext_lower: &str) -> Option<ShellNewTemplate> {
    let ext_key = open_hkcr_subkey(raw_ext)?;
    let prog_id = query_string_value(ext_key, "").filter(|s| !s.trim().is_empty());

    // Direct `.<ext>\ShellNew`, falling back to `.<ext>\<ProgID>\ShellNew` (Office 365+).
    let shell_new = open_subkey(ext_key, "ShellNew").or_else(|| {
        let pid = prog_id.as_deref()?;
        open_subkey(ext_key, &format!("{pid}\\ShellNew"))
    });
    unsafe { RegCloseKey(ext_key) };
    let shell_new = shell_new?;

    let result = parse_shell_new_key(shell_new, ext_lower, prog_id.as_deref());
    unsafe { RegCloseKey(shell_new) };
    result
}

fn parse_shell_new_key(
    key: HKEY,
    ext_lower: &str,
    prog_id: Option<&str>,
) -> Option<ShellNewTemplate> {
    // Check payload kind in Windows Explorer precedence: FileName > Data > NullFile.
    let kind =
        if let Some(file_name) = query_string_value(key, "FileName").filter(|s| !s.is_empty()) {
        let resolved = resolve_template_file(&file_name)?;
        ShellNewKind::TemplateFile(resolved)
    } else if let Some(bytes) = query_data_bytes(key, "Data") {
        ShellNewKind::Data(bytes)
    } else if value_exists(key, "NullFile") {
        ShellNewKind::NullFile
    } else {
        // Command-only or handler-only entries are skipped.
        return None;
    };

    // Resolve friendly display name: ShellNew\ItemName -> ProgID\FriendlyTypeName -> ProgID default.
    let label = query_string_value(key, "ItemName")
        .and_then(|s| expand_indirect_string(&s))
        .or_else(|| prog_id.and_then(resolve_prog_id_label))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{} File",
                ext_lower.trim_start_matches('.').to_ascii_uppercase()
            )
        });

    Some(ShellNewTemplate {
        ext: ext_lower.to_string(),
        label,
        kind,
    })
}

fn resolve_prog_id_label(prog_id: &str) -> Option<String> {
    let key = open_hkcr_subkey(prog_id)?;
    let label = query_string_value(key, "FriendlyTypeName")
        .and_then(|s| expand_indirect_string(&s))
        .or_else(|| query_string_value(key, ""))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    unsafe { RegCloseKey(key) };
    label
}

fn resolve_template_file(raw: &str) -> Option<PathBuf> {
    let expanded = expand_env_vars(raw.trim());
    let direct = PathBuf::from(&expanded);
    if direct.is_file() {
        return Some(direct);
    }

    let mut search_dirs = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        search_dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Templates"));
    }
    if let Some(progdata) = std::env::var_os("ProgramData") {
        search_dirs.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Templates"));
    }
    if let Some(windir) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        search_dirs.push(PathBuf::from(windir).join("ShellNew"));
    }
    for dir in search_dirs {
        let candidate = dir.join(&expanded);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty() {
                if let Ok(val) = std::env::var(var) {
                    out.push_str(&val);
                    rest = &after[end + 1..];
                    continue;
                }
            }
            out.push('%');
            out.push_str(var);
            out.push('%');
            rest = &after[end + 1..];
        } else {
            out.push('%');
            rest = after;
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Create a new file inside `dir` from `template` without ever overwriting an
/// existing file. Returns the created file path (ready for inline rename).
pub fn create_from_template(dir: &Path, template: &ShellNewTemplate) -> io::Result<PathBuf> {
    let base = sanitize_filename(&format!("New {}", template.label));
    let base = if base.is_empty() {
        "New File".to_string()
    } else {
        base
    };
    let ext = if template.ext.starts_with('.') {
        template.ext.as_str()
    } else {
        ""
    };

    let mut target = dir.join(format!("{base}{ext}"));
    let mut n = 2u32;
    loop {
        if !target.exists() {
            if let Err(err) = create_template_file(&target, template) {
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    // The destination appeared after the existence check; choose
                    // another name and retry (no-overwrite contract preserved).
                    n += 1;
                    target = dir.join(format!("{base} ({n}){ext}"));
                    continue;
                }
                return Err(err);
            }
            return Ok(target);
        }
        target = dir.join(format!("{base} ({n}){ext}"));
        n += 1;
    }
}

/// Create `template` at `target` exclusively (never truncating or overwriting an
/// existing file) and copy through the resulting file handle.
fn create_template_file(target: &Path, template: &ShellNewTemplate) -> io::Result<()> {
    match &template.kind {
        ShellNewKind::NullFile => {
            std::fs::File::create_new(target)?;
        }
        ShellNewKind::Data(bytes) => {
            use std::io::Write as _;
            let mut f = std::fs::File::create_new(target)?;
            f.write_all(bytes)?;
        }
        ShellNewKind::TemplateFile(src) => {
            use std::io::Write as _;
            let mut f = std::fs::File::create_new(target)?;
            let mut src_file = std::fs::File::open(src)?;
            std::io::copy(&mut src_file, &mut f)?;
        }
    }
    Ok(())
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    cleaned.trim().trim_end_matches('.').trim().to_string()
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn open_hkcr_subkey(subkey: &str) -> Option<HKEY> {
    open_subkey(HKEY_CLASSES_ROOT, subkey)
}

fn open_subkey(parent: HKEY, subkey: &str) -> Option<HKEY> {
    let w = wide(subkey);
    let mut out: HKEY = 0;
    let status = unsafe { RegOpenKeyExW(parent, w.as_ptr(), 0, KEY_READ, &mut out) };
    (status == ERROR_SUCCESS && out != 0).then_some(out)
}

fn value_exists(key: HKEY, name: &str) -> bool {
    let w = wide(name);
    let mut ty = 0u32;
    let mut size = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            key,
            w.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    status == ERROR_SUCCESS
}

fn query_string_value(key: HKEY, name: &str) -> Option<String> {
    let w = wide(name);
    let mut ty = 0u32;
    let mut size = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            key,
            w.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS || (ty != REG_SZ && ty != REG_EXPAND_SZ) || size == 0 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let status = unsafe {
        RegQueryValueExW(
            key,
            w.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn query_data_bytes(key: HKEY, name: &str) -> Option<Vec<u8>> {
    let w = wide(name);
    let mut ty = 0u32;
    let mut size = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            key,
            w.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    if size == 0 {
        return Some(Vec::new());
    }
    let mut buf = vec![0u8; size as usize];
    let status = unsafe {
        RegQueryValueExW(
            key,
            w.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(size as usize);
    if ty == REG_BINARY {
        Some(buf)
    } else if ty == REG_SZ || ty == REG_EXPAND_SZ {
        // String data payloads in ShellNew\Data (e.g. RTF headers) are UTF-16LE in registry.
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        Some(String::from_utf16_lossy(&units[..len]).into_bytes())
    } else {
        Some(buf)
    }
}

fn expand_indirect_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('@') {
        return Some(trimmed.to_string());
    }
    type ShLoadIndirectStringFn =
        unsafe extern "system" fn(*const u16, *mut u16, u32, *mut std::ffi::c_void) -> i32;
    static FN: OnceLock<Option<ShLoadIndirectStringFn>> = OnceLock::new();
    let func = *FN.get_or_init(|| unsafe {
        let lib = LoadLibraryW(wide("shlwapi.dll").as_ptr());
        if lib == 0 {
            return None;
        }
        let proc = GetProcAddress(lib, b"SHLoadIndirectString\0".as_ptr());
        proc.map(|p| std::mem::transmute::<_, ShLoadIndirectStringFn>(p))
    });
    let func = func?;
    let src = wide(trimmed);
    let mut out = [0u16; 512];
    let hr = unsafe {
        func(
            src.as_ptr(),
            out.as_mut_ptr(),
            out.len() as u32,
            std::ptr::null_mut(),
        )
    };
    if hr < 0 {
        return None;
    }
    let len = out.iter().position(|&c| c == 0).unwrap_or(out.len());
    let text = String::from_utf16_lossy(&out[..len]);
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_null_data_and_template_files_with_unique_names() {
        let root =
            std::env::temp_dir().join(format!("atlas-shell-new-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let null_tpl = ShellNewTemplate {
            ext: ".txt".into(),
            label: "Text Document".into(),
            kind: ShellNewKind::NullFile,
        };
        let p1 = create_from_template(&root, &null_tpl).unwrap();
        let p2 = create_from_template(&root, &null_tpl).unwrap();
        assert_eq!(p1.file_name().unwrap(), "New Text Document.txt");
        assert_eq!(p2.file_name().unwrap(), "New Text Document (2).txt");
        assert_eq!(std::fs::read(&p1).unwrap(), b"");

        let data_tpl = ShellNewTemplate {
            ext: ".rtf".into(),
            label: "Rich Text: Format".into(),
            kind: ShellNewKind::Data(b"{\\rtf1}".to_vec()),
        };
        let p3 = create_from_template(&root, &data_tpl).unwrap();
        assert_eq!(p3.file_name().unwrap(), "New Rich Text  Format.rtf");
        assert_eq!(std::fs::read(&p3).unwrap(), b"{\\rtf1}");

        let src_template = root.join("EXCEL12.XLSX");
        std::fs::write(&src_template, b"PK\x03\x04excel-template").unwrap();
        let file_tpl = ShellNewTemplate {
            ext: ".xlsx".into(),
            label: "Microsoft Excel Worksheet".into(),
            kind: ShellNewKind::TemplateFile(src_template),
        };
        let p4 = create_from_template(&root, &file_tpl).unwrap();
        assert_eq!(
            p4.file_name().unwrap(),
            "New Microsoft Excel Worksheet.xlsx"
        );
        assert_eq!(std::fs::read(&p4).unwrap(), b"PK\x03\x04excel-template");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enumerates_real_windows_shell_new_templates() {
        let templates = enumerate_templates();
        // Every Windows install ships at least .txt (Text Document) via ShellNew.
        assert!(
            templates.iter().any(|t| t.ext == ".txt"),
            "expected .txt in ShellNew templates, got: {:?}",
            templates
                .iter()
                .map(|t| (&t.ext, &t.label))
                .collect::<Vec<_>>()
        );
    }
}
