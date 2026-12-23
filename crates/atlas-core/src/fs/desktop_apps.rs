//! FreeDesktop .desktop application discovery and launching for Linux desktops.
//! Parses `/usr/share/applications/` and `~/.local/share/applications/`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A desktop application declared by an XDG `.desktop` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApp {
    /// File basename, e.g. `audacity.desktop` or `code.desktop`.
    pub id: String,
    /// Human-friendly display name.
    pub name: String,
    /// Exec template string (e.g. `audacity %F`).
    pub exec: String,
    /// Icon name or absolute path from the Icon= field.
    pub icon: Option<String>,
    /// Supported MIME types.
    pub mime_types: Vec<String>,
    /// Whether this app runs in a terminal window.
    pub terminal: bool,
    /// Whether this entry has `NoDisplay=true`.
    pub no_display: bool,
}

impl DesktopApp {
    /// Parses a FreeDesktop `.desktop` file format.
    pub fn parse_str(id: &str, content: &str) -> Option<Self> {
        let mut in_desktop_entry = false;
        let mut name: Option<String> = None;
        let mut localized_name: Option<String> = None;
        let mut exec: Option<String> = None;
        let mut icon: Option<String> = None;
        let mut mime_types = Vec::new();
        let mut terminal = false;
        let mut no_display = false;
        let mut is_application = false;

        let lang = std::env::var("LANG").unwrap_or_default();
        let is_spanish = lang.starts_with("es");

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                in_desktop_entry = line == "[Desktop Entry]";
                continue;
            }
            if !in_desktop_entry {
                continue;
            }

            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                match key {
                    "Type" => {
                        if val.eq_ignore_ascii_case("Application") {
                            is_application = true;
                        }
                    }
                    "Name" => {
                        if name.is_none() {
                            name = Some(val.to_string());
                        }
                    }
                    "Name[es]" if is_spanish => {
                        localized_name = Some(val.to_string());
                    }
                    "Exec" => {
                        exec = Some(val.to_string());
                    }
                    "Icon" => {
                        icon = Some(val.to_string());
                    }
                    "MimeType" => {
                        for mime in val.split(';') {
                            let mime = mime.trim();
                            if !mime.is_empty() {
                                mime_types.push(mime.to_lowercase());
                            }
                        }
                    }
                    "Terminal" => {
                        terminal = val.eq_ignore_ascii_case("true") || val == "1";
                    }
                    "NoDisplay" => {
                        no_display = val.eq_ignore_ascii_case("true") || val == "1";
                    }
                    _ => {}
                }
            }
        }

        if !is_application || no_display {
            return None;
        }

        let final_name = localized_name.or(name)?;
        let exec = exec?;

        Some(Self {
            id: id.to_string(),
            name: final_name,
            exec,
            icon,
            mime_types,
            terminal,
            no_display,
        })
    }

    /// Parse a single desktop file from disk.
    pub fn parse_file(path: &Path) -> Option<Self> {
        let id = path.file_name()?.to_string_lossy().to_string();
        let content = std::fs::read_to_string(path).ok()?;
        Self::parse_str(&id, &content)
    }
}

/// Standard XDG application directories to search.
pub fn xdg_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs
}

static APPS_CACHE: OnceLock<Arc<Mutex<Option<(Instant, Vec<DesktopApp>)>>>> = OnceLock::new();

fn apps_cache_holder() -> Arc<Mutex<Option<(Instant, Vec<DesktopApp>)>>> {
    APPS_CACHE
        .get_or_init(|| Arc::new(Mutex::new(None)))
        .clone()
}

/// Lists all installed system desktop applications, cached for 10 seconds.
pub fn list_system_apps() -> Vec<DesktopApp> {
    let holder = apps_cache_holder();
    let mut lock = holder.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, ref apps)) = *lock {
        if at.elapsed() < Duration::from_secs(10) {
            return apps.clone();
        }
    }

    let mut seen_ids = HashSet::new();
    let mut apps = Vec::new();

    for dir in xdg_application_dirs() {
        if !dir.is_dir() {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "desktop") {
                let id = p
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                if seen_ids.insert(id) {
                    if let Some(app) = DesktopApp::parse_file(&p) {
                        apps.push(app);
                    }
                }
            }
        }
    }

    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    *lock = Some((Instant::now(), apps.clone()));
    apps
}

/// Maps a file extension to standard MIME types.
pub fn ext_to_mime_types(ext: &str) -> &'static [&'static str] {
    match ext.to_ascii_lowercase().as_str() {
        // Images
        "png" => &["image/png"],
        "jpg" | "jpeg" => &["image/jpeg"],
        "webp" => &["image/webp"],
        "gif" => &["image/gif"],
        "svg" => &["image/svg+xml"],
        "bmp" => &["image/bmp", "image/x-ms-bmp"],
        "ico" => &["image/x-icon", "image/vnd.microsoft.icon"],
        "tiff" | "tif" => &["image/tiff"],
        // Audio
        "mp3" => &["audio/mpeg", "audio/mp3", "audio/x-mp3"],
        "flac" => &["audio/flac", "audio/x-flac"],
        "wav" => &["audio/wav", "audio/x-wav"],
        "ogg" | "oga" | "opus" => &["audio/ogg", "audio/opus"],
        "m4a" | "aac" => &["audio/mp4", "audio/aac"],
        // Video
        "mp4" | "m4v" => &["video/mp4"],
        "mkv" => &["video/x-matroska"],
        "webm" => &["video/webm"],
        "avi" => &["video/x-msvideo", "video/avi"],
        "mov" => &["video/quicktime"],
        // Documents
        "pdf" => &["application/pdf"],
        "epub" => &["application/epub+zip"],
        // Text / Code
        "txt" => &["text/plain"],
        "md" | "markdown" => &["text/markdown", "text/plain"],
        "rs" => &["text/rust", "text/x-rust", "text/plain"],
        "c" | "h" => &["text/x-c", "text/plain"],
        "cpp" | "hpp" | "cc" | "cxx" => &["text/x-c++", "text/plain"],
        "py" => &["text/x-python", "text/plain"],
        "js" | "mjs" | "cjs" | "jsx" => {
            &["text/javascript", "application/javascript", "text/plain"]
        }
        "ts" | "mts" | "cts" | "tsx" => {
            &["text/typescript", "application/typescript", "text/plain"]
        }
        "json" => &["application/json", "text/plain"],
        "toml" => &["application/toml", "text/plain"],
        "yaml" | "yml" => &[
            "application/x-yaml",
            "application/yaml",
            "text/yaml",
            "text/plain",
        ],
        "sh" | "bash" | "zsh" => &["application/x-shellscript", "text/plain"],
        "html" | "htm" => &["text/html"],
        "css" => &["text/css"],
        "xml" => &["application/xml", "text/xml"],
        // Archives
        "zip" => &["application/zip"],
        "tar" => &["application/x-tar"],
        "gz" => &["application/gzip"],
        "7z" => &["application/x-7z-compressed"],
        "rar" => &["application/vnd.rar", "application/x-rar"],
        _ => &[],
    }
}

/// Finds applications associated with the given file path based on its extension and MIME types.
pub fn apps_for_file(path: &Path) -> Vec<DesktopApp> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let file_mimes = ext_to_mime_types(ext);
    if file_mimes.is_empty() {
        return Vec::new();
    }

    let all_apps = list_system_apps();
    let mut matches = Vec::new();

    for app in all_apps {
        let is_match = app
            .mime_types
            .iter()
            .any(|app_mime| file_mimes.iter().any(|target_mime| app_mime == target_mime));
        if is_match {
            matches.push(app);
        }
    }

    matches
}

/// Formats and launches the given command template with the given file paths.
/// Replaces `%f`/`%u` with the first file, `%F`/`%U` with all files, and strips flags.
pub fn build_launch_command(exec_template: &str, files: &[PathBuf], terminal: bool) -> Command {
    let mut tokens: Vec<String> = Vec::new();
    let mut in_quotes = false;
    let mut quote_char = ' ';
    let mut current = String::new();

    for ch in exec_template.chars() {
        if in_quotes {
            if ch == quote_char {
                in_quotes = false;
            } else {
                current.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            in_quotes = true;
            quote_char = ch;
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    let mut args: Vec<String> = Vec::new();
    let mut substituted = false;

    let file_strs: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    let first_file = file_strs.first().cloned().unwrap_or_default();

    for token in tokens {
        match token.as_str() {
            "%f" | "%u" => {
                substituted = true;
                if !first_file.is_empty() {
                    args.push(first_file.clone());
                }
            }
            "%F" | "%U" => {
                substituted = true;
                for f in &file_strs {
                    args.push(f.clone());
                }
            }
            // Strip desktop exec flags
            "%i" | "%c" | "%k" | "%m" | "%v" => {}
            other => {
                if other.contains("%f") || other.contains("%u") {
                    substituted = true;
                    args.push(other.replace("%f", &first_file).replace("%u", &first_file));
                } else if other.contains("%F") || other.contains("%U") {
                    substituted = true;
                    let joined = file_strs.join(" ");
                    args.push(other.replace("%F", &joined).replace("%U", &joined));
                } else {
                    args.push(other.to_string());
                }
            }
        }
    }

    if !substituted {
        for f in file_strs {
            args.push(f);
        }
    }

    let program = if args.is_empty() {
        "sh".to_string()
    } else {
        args.remove(0)
    };

    if terminal {
        let term = std::env::var("TERMINAL").unwrap_or_else(|_| "x-terminal-emulator".to_string());
        let mut cmd = Command::new(term);
        cmd.arg("-e").arg(&program).args(args);
        cmd
    } else {
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    }
}

/// Spawns the desktop app detached in background.
pub fn launch_desktop_app(app: &DesktopApp, files: &[PathBuf]) -> std::io::Result<()> {
    let mut cmd = build_launch_command(&app.exec, files, app.terminal);
    cmd.spawn()?;
    Ok(())
}

/// Updates `[Default Applications]` in an XDG `mimeapps.list` body so that
/// every MIME type in `mimes` points to `desktop_id`.
fn update_mimeapps_default_applications(
    existing: &str,
    mimes: &[&str],
    desktop_id: &str,
) -> String {
    let mut lines: Vec<String> = existing.lines().map(ToOwned::to_owned).collect();
    let mut section_start: Option<usize> = None;
    let mut section_end: usize = lines.len();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == "[Default Applications]" {
            section_start = Some(idx);
        } else if section_start.is_some() && trimmed.starts_with('[') && trimmed.ends_with(']') {
            section_end = idx;
            break;
        }
    }

    if let Some(start) = section_start {
        let mut remaining: Vec<&str> = mimes.to_vec();
        for line in &mut lines[start + 1..section_end] {
            let trimmed = line.trim();
            if let Some((key, _)) = trimmed.split_once('=') {
                let key_trim = key.trim();
                if let Some(pos) = remaining.iter().position(|m| *m == key_trim) {
                    *line = format!("{key_trim}={desktop_id}");
                    remaining.remove(pos);
                }
            }
        }
        for mime in remaining {
            lines.insert(section_end, format!("{mime}={desktop_id}"));
            section_end += 1;
        }
    } else {
        if !lines.is_empty() && !lines.last().is_some_and(String::is_empty) {
            lines.push(String::new());
        }
        lines.push("[Default Applications]".to_string());
        for mime in mimes {
            lines.push(format!("{mime}={desktop_id}"));
        }
    }

    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Queries the system's XDG MIME database for the exact MIME type of `path`
/// (matching what `xdg-open` uses on double-click).
#[cfg(unix)]
fn query_file_mime_type(path: &Path) -> Option<String> {
    let output = Command::new("xdg-mime")
        .arg("query")
        .arg("filetype")
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mime = String::from_utf8_lossy(&output.stdout)
        .trim()
        .to_ascii_lowercase();
    if mime.is_empty() || mime == "application/octet-stream" {
        None
    } else {
        Some(mime)
    }
}

#[cfg(not(unix))]
fn query_file_mime_type(_path: &Path) -> Option<String> {
    None
}

/// Computes the exact list of MIME types to associate when setting a default
/// app for a file. Combines the OS-reported MIME type (if any) with the
/// extension's specific MIME types, avoiding hijacking generic `text/plain`
/// when more specific types exist (e.g. `.yaml`, `.md`, `.json`, `.rs`).
fn target_mimes_for_default(ext: &str, queried_mime: Option<&str>) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<String>, m: &str| {
        let m = m.trim().to_ascii_lowercase();
        if !m.is_empty() && !list.iter().any(|existing| existing == &m) {
            list.push(m);
        }
    };

    if let Some(q) = queried_mime {
        push_unique(&mut targets, q);
    }

    let ext_mimes = ext_to_mime_types(ext);
    let has_specific =
        targets.iter().any(|m| m != "text/plain") || ext_mimes.iter().any(|m| *m != "text/plain");
    for &mime in ext_mimes {
        if has_specific && mime == "text/plain" {
            continue;
        }
        push_unique(&mut targets, mime);
    }
    targets
}

/// Sets `app` as the default XDG application for the MIME type(s) of `path`
/// by updating `~/.config/mimeapps.list` (and any existing desktop-specific
/// `$desktop-mimeapps.list` files, plus `xdg-mime default` best-effort).
pub fn set_default_app_for_file(app: &DesktopApp, path: &Path) -> std::io::Result<()> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let queried = query_file_mime_type(path);
    let targets = target_mimes_for_default(ext, queried.as_deref());
    if targets.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Unknown file extension for default app association",
        ));
    }
    let target_refs: Vec<&str> = targets.iter().map(String::as_str).collect();
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "config directory not found")
        })?;
    std::fs::create_dir_all(&config_dir)?;

    let mimeapps = config_dir.join("mimeapps.list");
    let existing = std::fs::read_to_string(&mimeapps).unwrap_or_default();
    let updated = update_mimeapps_default_applications(&existing, &target_refs, &app.id);
    std::fs::write(&mimeapps, updated)?;

    // Desktop-specific `$desktop-mimeapps.list` files take precedence over
    // `mimeapps.list` in GNOME/KDE/XFCE/Cinnamon; update them if they exist.
    if let Ok(desktops) = std::env::var("XDG_CURRENT_DESKTOP") {
        for desktop in desktops.split(':').filter(|s| !s.is_empty()) {
            let de_file =
                config_dir.join(format!("{}-mimeapps.list", desktop.to_ascii_lowercase()));
            if de_file.is_file() {
                if let Ok(de_existing) = std::fs::read_to_string(&de_file) {
                    let de_updated =
                        update_mimeapps_default_applications(&de_existing, &target_refs, &app.id);
                    let _ = std::fs::write(&de_file, de_updated);
                }
            }
        }
    }

    // Best-effort `xdg-mime default` so desktop caches/portals pick up the change.
    #[cfg(unix)]
    {
        let mut cmd = Command::new("xdg-mime");
        cmd.arg("default").arg(&app.id);
        for mime in &target_refs {
            cmd.arg(mime);
        }
        let _ = cmd.status();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_mimes_for_yaml_includes_x_yaml_and_preserves_text_plain() {
        let targets = target_mimes_for_default("yaml", Some("application/x-yaml"));
        assert!(targets.iter().any(|m| m == "application/x-yaml"));
        assert!(targets.iter().any(|m| m == "application/yaml"));
        assert!(targets.iter().any(|m| m == "text/yaml"));
        assert!(!targets.iter().any(|m| m == "text/plain"));

        let txt_targets = target_mimes_for_default("txt", Some("text/plain"));
        assert_eq!(txt_targets, vec!["text/plain"]);
    }

    #[test]
    fn test_update_mimeapps_default_applications() {
        let initial = "[Added Associations]\napplication/pdf=firefox.desktop;\n\n[Default Applications]\napplication/pdf=firefox.desktop\ntext/plain=gedit.desktop\n";
        let updated = update_mimeapps_default_applications(
            initial,
            &["application/pdf"],
            "org.gnome.Evince.desktop",
        );
        assert!(updated.contains("application/pdf=org.gnome.Evince.desktop"));
        assert!(updated.contains("text/plain=gedit.desktop"));
        assert!(!updated.contains("application/pdf=firefox.desktop\n"));

        let created =
            update_mimeapps_default_applications("", &["image/png"], "org.gnome.Loupe.desktop");
        assert_eq!(
            created,
            "[Default Applications]\nimage/png=org.gnome.Loupe.desktop\n"
        );
    }

    #[test]
    fn test_parse_desktop_entry() {
        let sample = r#"
[Desktop Entry]
Type=Application
Name=Audacity Audio Editor
Name[es]=Editor de audio Audacity
Exec=audacity %F
Icon=audacity
MimeType=audio/mpeg;audio/flac;audio/x-wav;
Terminal=false
NoDisplay=false
"#;
        let app = DesktopApp::parse_str("audacity.desktop", sample).expect("failed to parse");
        assert_eq!(app.id, "audacity.desktop");
        assert!(app.name.contains("Audacity"));
        assert_eq!(app.exec, "audacity %F");
        assert_eq!(app.icon.as_deref(), Some("audacity"));
        assert!(app.mime_types.contains(&"audio/mpeg".to_string()));
        assert!(!app.terminal);
    }

    #[test]
    fn test_skip_non_application_or_hidden() {
        let sample_hidden = r#"
[Desktop Entry]
Type=Application
Name=Hidden App
Exec=hidden
NoDisplay=true
"#;
        assert!(DesktopApp::parse_str("hidden.desktop", sample_hidden).is_none());

        let sample_service = r#"
[Desktop Entry]
Type=Service
Name=Service
Exec=service
"#;
        assert!(DesktopApp::parse_str("service.desktop", sample_service).is_none());
    }

    #[test]
    fn test_build_launch_command() {
        let files = vec![
            PathBuf::from("/home/user/song.mp3"),
            PathBuf::from("/home/user/song2.mp3"),
        ];

        let cmd = build_launch_command("audacity %F", &files, false);
        let program = cmd.get_program().to_string_lossy().to_string();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();

        assert_eq!(program, "audacity");
        assert_eq!(args, vec!["/home/user/song.mp3", "/home/user/song2.mp3"]);
    }

    #[test]
    fn test_mime_lookup() {
        let mimes = ext_to_mime_types("png");
        assert!(mimes.contains(&"image/png"));

        let mimes_rs = ext_to_mime_types("rs");
        assert!(mimes_rs.contains(&"text/plain") || mimes_rs.contains(&"text/rust"));
    }
}
