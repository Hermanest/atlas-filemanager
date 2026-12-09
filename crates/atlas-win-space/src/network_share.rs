//! Connect SMB shares through Windows' own redirector, like File Explorer's
//! "Map network drive": the session uses the account given, and the sign-in is
//! kept in Credential Manager so the share opens again after a restart.

use std::{io, path::Path, ptr};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_ACCOUNT_DISABLED, ERROR_ACCOUNT_LOCKED_OUT,
        ERROR_ACCOUNT_RESTRICTION, ERROR_BAD_NETPATH, ERROR_BAD_NET_NAME, ERROR_BAD_USERNAME,
        ERROR_HOST_UNREACHABLE, ERROR_INVALID_PASSWORD, ERROR_LOGON_FAILURE, ERROR_MORE_DATA,
        ERROR_NETNAME_DELETED, ERROR_NETWORK_UNREACHABLE, ERROR_NO_MORE_ITEMS, ERROR_NO_NETWORK,
        ERROR_NO_NET_OR_BAD_PATH, ERROR_PASSWORD_EXPIRED, ERROR_REM_NOT_LIST, ERROR_SEM_TIMEOUT,
        ERROR_SESSION_CREDENTIAL_CONFLICT, FILETIME, HANDLE, NO_ERROR,
    },
    NetworkManagement::WNet::{
        WNetAddConnection2W, WNetCancelConnection2W, WNetCloseEnum, WNetEnumResourceW,
        WNetGetProviderNameW, WNetOpenEnumW, NETRESOURCEW, RESOURCETYPE_DISK,
        RESOURCEUSAGE_CONTAINER, RESOURCE_GLOBALNET,
    },
    Security::Credentials::{
        CredDeleteW, CredWriteW, CREDENTIALW, CRED_PERSIST_ENTERPRISE, CRED_TYPE_DOMAIN_PASSWORD,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareErrorKind {
    /// Server name or address doesn't answer.
    Unreachable,
    /// The server answers but has no share with that name.
    NoSuchShare,
    SignIn,
    AccessDenied,
    /// Windows already holds a session to this server under another account.
    OtherAccount,
    NoNetwork,
    Other,
}

#[derive(Debug, Clone)]
pub struct ShareError {
    pub kind: ShareErrorKind,
    /// Windows' own (localized) description, for errors without a better one.
    pub message: String,
}

impl ShareError {
    fn from_code(code: u32) -> Self {
        let kind = match code {
            ERROR_BAD_NETPATH
            | ERROR_REM_NOT_LIST
            | ERROR_NO_NET_OR_BAD_PATH
            | ERROR_SEM_TIMEOUT
            | ERROR_NETNAME_DELETED
            | ERROR_NETWORK_UNREACHABLE
            | ERROR_HOST_UNREACHABLE => ShareErrorKind::Unreachable,
            ERROR_BAD_NET_NAME => ShareErrorKind::NoSuchShare,
            ERROR_LOGON_FAILURE
            | ERROR_INVALID_PASSWORD
            | ERROR_BAD_USERNAME
            | ERROR_ACCOUNT_RESTRICTION
            | ERROR_PASSWORD_EXPIRED
            | ERROR_ACCOUNT_DISABLED
            | ERROR_ACCOUNT_LOCKED_OUT => ShareErrorKind::SignIn,
            ERROR_ACCESS_DENIED => ShareErrorKind::AccessDenied,
            ERROR_SESSION_CREDENTIAL_CONFLICT => ShareErrorKind::OtherAccount,
            ERROR_NO_NETWORK => ShareErrorKind::NoNetwork,
            _ => ShareErrorKind::Other,
        };
        let message = io::Error::from_raw_os_error(code as i32).to_string();
        let message = message
            .rsplit_once(" (os error")
            .map_or(message.as_str(), |(text, _)| text)
            .trim()
            .to_string();
        Self { kind, message }
    }
}

pub struct Connected {
    pub saved_credential: bool,
}

/// Open `path` (`\\server\share`) with `user`/`password`, or with the current
/// Windows sign-in when `user` is empty. Blocks until Windows answers, which
/// can take tens of seconds for an unreachable server: call off the UI thread.
pub fn connect(
    path: &str,
    server: &str,
    user: &str,
    password: &str,
) -> Result<Connected, ShareError> {
    let mut remote = wide(path);
    let mut provider = smb_provider();
    let resource = NETRESOURCEW {
        dwScope: 0,
        dwType: RESOURCETYPE_DISK,
        dwDisplayType: 0,
        dwUsage: 0,
        lpLocalName: ptr::null_mut(),
        lpRemoteName: remote.as_mut_ptr(),
        lpComment: ptr::null_mut(),
        lpProvider: provider
            .as_mut()
            .map_or(ptr::null_mut(), |name| name.as_mut_ptr()),
    };
    let user_w = (!user.is_empty()).then(|| wide(user));
    let mut password_w = (!password.is_empty()).then(|| wide(password));
    let code = unsafe {
        WNetAddConnection2W(
            &resource,
            password_w.as_ref().map_or(ptr::null(), |p| p.as_ptr()),
            user_w.as_ref().map_or(ptr::null(), |u| u.as_ptr()),
            0,
        )
    };
    if let Some(password) = password_w.as_mut() {
        erase(password);
    }
    match code {
        NO_ERROR => {}
        // An existing session (e.g. a drive mapped in File Explorer) already
        // opens the share; the account typed here is simply not needed.
        ERROR_SESSION_CREDENTIAL_CONFLICT if Path::new(path).is_dir() => {
            return Ok(Connected {
                saved_credential: false,
            })
        }
        code => return Err(ShareError::from_code(code)),
    }
    let saved_credential = !user.is_empty() && save_credential(server, user, password).is_ok();
    Ok(Connected { saved_credential })
}

/// The SMB client's (localized) provider name. Naming it keeps the other
/// network providers (WSL, WinFsp, WebDAV, RDP) out of the call; when they all
/// fail together Windows reports a generic "path not found" instead of SMB's
/// precise "no such share" or "wrong password".
fn smb_provider() -> Option<Vec<u16>> {
    const WNNC_NET_LANMAN: u32 = 0x0002_0000;
    let mut name = vec![0u16; 256];
    let mut len = name.len() as u32;
    let code = unsafe { WNetGetProviderNameW(WNNC_NET_LANMAN, name.as_mut_ptr(), &mut len) };
    (code == NO_ERROR && name.contains(&0)).then_some(name)
}

/// Enumerate visible disk shares on `\\server` (e.g. `\\NAS\media`) using Windows'
/// WNet API with the current user's session. Returns UNC paths (`\\server\share`),
/// skipping administrative `$` shares. Blocks on network I/O: call off the UI thread.
pub fn list_server_shares(server: &str) -> Vec<String> {
    let trimmed = server.trim().trim_matches('\\').trim_matches('/');
    if trimmed.is_empty() {
        return Vec::new();
    }
    const RESOURCEDISPLAYTYPE_SERVER: u32 = 0x0000_0002;
    let mut remote = wide(&format!(r"\\{trimmed}"));
    let mut provider = smb_provider();
    let mut root = NETRESOURCEW {
        dwScope: RESOURCE_GLOBALNET,
        dwType: RESOURCETYPE_DISK,
        dwDisplayType: RESOURCEDISPLAYTYPE_SERVER,
        dwUsage: RESOURCEUSAGE_CONTAINER,
        lpLocalName: ptr::null_mut(),
        lpRemoteName: remote.as_mut_ptr(),
        lpComment: ptr::null_mut(),
        lpProvider: provider
            .as_mut()
            .map_or(ptr::null_mut(), |name| name.as_mut_ptr()),
    };
    let mut handle: HANDLE = 0;
    let code = unsafe {
        WNetOpenEnumW(
            RESOURCE_GLOBALNET,
            RESOURCETYPE_DISK,
            0,
            &mut root,
            &mut handle,
        )
    };
    if code != NO_ERROR || handle == 0 {
        return Vec::new();
    }

    let mut shares = Vec::new();
    let mut buf = vec![0u64; 16 * 1024 / 8];
    loop {
        let mut count = u32::MAX;
        let mut buf_size = (buf.len() * 8) as u32;
        let rc = unsafe {
            WNetEnumResourceW(handle, &mut count, buf.as_mut_ptr().cast(), &mut buf_size)
        };
        match rc {
            ERROR_NO_MORE_ITEMS => break,
            NO_ERROR => {
                // `count` is only valid on success; decode only a batch whose
                // count fits the buffer.
                let max_items = (buf.len() * 8) / std::mem::size_of::<NETRESOURCEW>();
                if count as usize > max_items {
                    break;
                }
                let items = unsafe {
                    std::slice::from_raw_parts(buf.as_ptr().cast::<NETRESOURCEW>(), count as usize)
                };
                for item in items {
                    if item.lpRemoteName.is_null() {
                        continue;
                    }
                    let mut len = 0usize;
                    while unsafe { *item.lpRemoteName.add(len) } != 0 {
                        len += 1;
                    }
                    let raw = unsafe { std::slice::from_raw_parts(item.lpRemoteName, len) };
                    let path = String::from_utf16_lossy(raw);
                    if !path.is_empty() && !path.ends_with('$') {
                        shares.push(path);
                    }
                }
            }
            ERROR_MORE_DATA => {
                // `count` is not valid on this error; `buf_size` reports the
                // required buffer size in bytes. Grow the buffer and retry.
                if buf_size as usize <= buf.len() * 8 {
                    // The buffer cannot grow; stop instead of looping forever.
                    break;
                }
                buf = vec![0u64; (buf_size as usize + 7) / 8];
                continue;
            }
            _ => break,
        }
    }
    unsafe { WNetCloseEnum(handle) };
    shares.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
    shares.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    shares
}

/// Close Atlas's session to the share. Open files keep it alive (no force).
pub fn disconnect(path: &str) {
    let path = wide(path);
    unsafe { WNetCancelConnection2W(path.as_ptr(), 0, 0) };
}

/// Forget the sign-in Atlas saved for `server`.
pub fn forget_credential(server: &str) {
    let target = wide(server);
    unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_DOMAIN_PASSWORD, 0) };
}

/// The same "domain password" entry File Explorer writes for "Remember my
/// credentials"; the SMB client looks it up by server name.
fn save_credential(server: &str, user: &str, password: &str) -> io::Result<()> {
    let mut target = wide(server);
    let mut user = wide(user);
    let mut blob: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let credential = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_DOMAIN_PASSWORD,
        TargetName: target.as_mut_ptr(),
        Comment: ptr::null_mut(),
        LastWritten: FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        },
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_ENTERPRISE,
        AttributeCount: 0,
        Attributes: ptr::null_mut(),
        TargetAlias: ptr::null_mut(),
        UserName: user.as_mut_ptr(),
    };
    let ok = unsafe { CredWriteW(&credential, 0) };
    let result = if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    erase(&mut blob);
    result
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn erase<T: Default + Copy>(buffer: &mut [T]) {
    for item in buffer.iter_mut() {
        unsafe { ptr::write_volatile(item, T::default()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_windows_errors() {
        assert_eq!(
            ShareError::from_code(ERROR_LOGON_FAILURE).kind,
            ShareErrorKind::SignIn
        );
        assert_eq!(
            ShareError::from_code(ERROR_BAD_NET_NAME).kind,
            ShareErrorKind::NoSuchShare
        );
        assert_eq!(
            ShareError::from_code(ERROR_BAD_NETPATH).kind,
            ShareErrorKind::Unreachable
        );
        let other = ShareError::from_code(ERROR_LOGON_FAILURE);
        assert!(!other.message.contains("os error"));
        assert!(!other.message.is_empty());
    }

    #[test]
    #[ignore = "talks to this PC's SMB server and DNS"]
    fn tells_a_missing_share_from_a_missing_server() {
        let error = connect(r"\\127.0.0.1\atlas-no-such-share", "127.0.0.1", "", "")
            .err()
            .expect("share must not exist");
        assert_eq!(error.kind, ShareErrorKind::NoSuchShare, "{}", error.message);
        let error = connect(
            r"\\atlas-no-such-host.invalid\media",
            "atlas-no-such-host.invalid",
            "",
            "",
        )
            .err()
            .expect("server must not exist");
        assert_eq!(error.kind, ShareErrorKind::Unreachable, "{}", error.message);
    }
}
