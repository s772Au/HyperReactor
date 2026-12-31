use std::{
    io,
    mem::{align_of, size_of},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut, read_unaligned},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, LUID},
    Security::{
        GetSidSubAuthority, GetTokenInformation, LookupPrivilegeNameW, PSID, SE_PRIVILEGE_ENABLED,
        TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TokenAppContainerSid, TokenCapabilities,
        SID_AND_ATTRIBUTES, TokenElevation, TokenGroups, TokenIntegrityLevel, TokenIsAppContainer,
        TokenPrivileges,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

use super::{PrivilegeFact, ok, sid_string};

/// What the worker's primary token actually looks like after launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenFacts {
    /// Mandatory integrity level as a RID: 4096 is low.
    pub integrity: u32,
    pub app_container: bool,
    pub app_container_sid: Option<String>,
    pub elevated: bool,
    /// Group SIDs that are enabled and therefore grant access.
    pub groups: Vec<String>,
    /// Group SIDs that are present but not enabled (deny-only or disabled).
    /// They never grant access.
    pub inactive_groups: Vec<String>,
    /// Number of privileges in the token, enabled and disabled together.
    pub privileges: u32,
    /// Every privilege with its resolved name and enabled state. The launch
    /// verifier rejects a token whose reported count and resolved names do not
    /// agree instead of guessing which privileges are present.
    pub privilege_details: Vec<PrivilegeFact>,
    /// Every SID returned by `TokenCapabilities`. A capability-less
    /// AppContainer launch must observe an empty list.
    pub capabilities: Vec<String>,
}

fn token_bytes(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u8>> {
    let mut len = 0u32;
    // SAFETY: the first call only asks for the required size.
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut len) };
    // Some classes, TokenElevation among them, reject a buffer that is larger
    // than the structure, so the exact size is tried first.
    for extra in [0u32, 64, 256] {
        let mut buf = vec![0u8; len as usize + extra as usize];
        let mut returned = 0u32;
        // SAFETY: the buffer is large enough for the class and outlives the call.
        if unsafe {
            GetTokenInformation(
                token,
                class,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut returned,
            )
        } != 0
        {
            buf.truncate(returned as usize);
            return Ok(buf);
        }
    }
    Err(io::Error::last_os_error())
}

fn token_groups(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
) -> io::Result<(Vec<String>, Vec<String>)> {
    let buf = token_bytes(token, class)?;
    if buf.len() < size_of::<u32>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short TOKEN_GROUPS buffer",
        ));
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    // TOKEN_GROUPS is { DWORD GroupCount; SID_AND_ATTRIBUTES Groups[] }.
    // The first entry is aligned for a pointer, and SID_AND_ATTRIBUTES has a
    // different size on x86 and x64. The bytes came from a Vec<u8>, so the
    // pointer member must be read as unaligned even when its offset is native.
    let (first, stride) = token_groups_layout();
    let needed = first
        .checked_add(count.checked_mul(stride).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "TOKEN_GROUPS count overflows")
        })?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "TOKEN_GROUPS size overflows"))?;
    if needed > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated TOKEN_GROUPS buffer",
        ));
    }
    let mut off = first;
    let mut enabled = Vec::with_capacity(count);
    let mut inactive = Vec::new();
    for _ in 0..count {
        let sid = read_sid_ptr(&buf, off).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "truncated TOKEN_GROUPS SID")
        })?;
        let attributes = u32::from_le_bytes(
            buf[off + size_of::<PSID>()..off + size_of::<PSID>() + size_of::<u32>()]
                .try_into()
                .unwrap(),
        );
        // A truncated group list or an unformattable SID must fail closed: a
        // skipped group could hide an enabled capability.
        let text = sid_string(sid).ok_or_else(|| {
            io::Error::other("TOKEN_GROUPS contains a SID that could not be formatted")
        })?;
        // SE_GROUP_ENABLED is 0x4; a deny-only or disabled group grants nothing.
        if attributes & 0x4 != 0 {
            enabled.push(text);
        } else {
            inactive.push(text);
        }
        off += stride;
    }
    Ok((enabled, inactive))
}

/// Resolve every entry of `TokenPrivileges` to its name and enabled state.
/// Failure is an error: an unresolved privilege must not be mistaken for a
/// missing one. `TOKEN_PRIVILEGES` is { DWORD PrivilegeCount;
/// LUID_AND_ATTRIBUTES Privileges[] }, with each entry 12 bytes (8-byte LUID
/// plus 4-byte attributes).
fn token_privileges(token: HANDLE) -> io::Result<Vec<PrivilegeFact>> {
    let buf = token_bytes(token, TokenPrivileges)?;
    if buf.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short TokenPrivileges buffer",
        ));
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut off = 4usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if off + 12 > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated TokenPrivileges buffer",
            ));
        }
        let luid = LUID {
            LowPart: u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()),
            HighPart: i32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap()),
        };
        let attributes = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
        let mut len = 0u32;
        // SAFETY: the first call asks for the required buffer size. The LUID
        // is a local value that outlives both calls.
        unsafe { LookupPrivilegeNameW(null(), &luid, null_mut(), &mut len) };
        if len == 0 {
            return Err(io::Error::other(format!(
                "LookupPrivilegeNameW failed for LUID {:#x}:{:#x}: {}",
                luid.LowPart,
                luid.HighPart,
                io::Error::last_os_error()
            )));
        }
        let mut name = vec![0u16; len as usize + 1];
        // SAFETY: `name` is writable for `len` UTF-16 code units.
        if unsafe { LookupPrivilegeNameW(null(), &luid, name.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        name.truncate(len as usize);
        let name = String::from_utf16(&name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "privilege name is not valid UTF-16",
            )
        })?;
        out.push(PrivilegeFact {
            name,
            enabled: attributes & SE_PRIVILEGE_ENABLED != 0,
        });
        off += 12;
    }
    Ok(out)
}

/// SIDs returned by `TokenCapabilities`, which has `TOKEN_GROUPS` layout.
/// Every entry is retained; an empty-capability token must return none.
fn token_capabilities(token: HANDLE) -> io::Result<Vec<String>> {
    let buf = token_bytes(token, TokenCapabilities)?;
    if buf.len() < size_of::<u32>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short TokenCapabilities buffer",
        ));
    }
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let (first, stride) = token_groups_layout();
    let needed = first
        .checked_add(count.checked_mul(stride).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "TokenCapabilities count overflows")
        })?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "TokenCapabilities size overflows"))?;
    if needed > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated TokenCapabilities buffer",
        ));
    }
    let mut off = first;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let sid = read_sid_ptr(&buf, off).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "truncated TokenCapabilities SID")
        })?;
        let text = sid_string(sid).ok_or_else(|| {
            io::Error::other("TokenCapabilities contains a SID that could not be formatted")
        })?;
        out.push(text);
        off += stride;
    }
    Ok(out)
}

pub(super) fn token_facts(token: HANDLE) -> io::Result<TokenFacts> {
    // SAFETY: every buffer handed to GetTokenInformation is sized by the API.
    unsafe {
        let integrity = {
            let buf = token_bytes(token, TokenIntegrityLevel)?;
            if buf.len() < size_of::<PSID>() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "short TokenIntegrityLevel buffer",
                ));
            }
            let sid = read_sid_ptr(&buf, 0).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "short TokenIntegrityLevel SID")
            })?;
            if sid.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TokenIntegrityLevel has no SID",
                ));
            }
            *GetSidSubAuthority(sid, 0)
        };
        let container = token_bytes(token, TokenIsAppContainer)?;
        if container.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short TokenIsAppContainer buffer",
            ));
        }
        let app_container = u32::from_le_bytes(container[0..4].try_into().unwrap()) == 1;
        let app_container_sid = match token_bytes(token, TokenAppContainerSid) {
            Ok(buf) if buf.len() >= size_of::<PSID>() => {
                let sid = read_sid_ptr(&buf, 0).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "short TokenAppContainerSid SID")
                })?;
                sid_string(sid)
            }
            Ok(_) => None,
            Err(e) if app_container => return Err(e),
            Err(_) => None,
        };
        let elevation = token_bytes(token, TokenElevation)?;
        if elevation.len() < 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short TokenElevation buffer",
            ));
        }
        let elevated = u32::from_le_bytes(elevation[0..4].try_into().unwrap()) == 1;
        let privilege_details = token_privileges(token)?;
        let privileges = u32::try_from(privilege_details.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "too many token privileges"))?;
        let capabilities = match token_capabilities(token) {
            Ok(capabilities) => capabilities,
            Err(e) if app_container => return Err(e),
            Err(_) => Vec::new(),
        };
        let (groups, inactive_groups) = token_groups(token, TokenGroups)?;
        Ok(TokenFacts {
            integrity,
            app_container,
            app_container_sid,
            elevated,
            groups,
            inactive_groups,
            privileges,
            privilege_details,
            capabilities,
        })
    }
}

/// Native layout of the flexible `SID_AND_ATTRIBUTES` array in TOKEN_GROUPS.
/// The `Vec<u8>` returned by GetTokenInformation is not aligned for a raw
/// structure, so callers pair this with [`read_sid_ptr`].
fn token_groups_layout() -> (usize, usize) {
    token_groups_layout_for(align_of::<PSID>(), size_of::<SID_AND_ATTRIBUTES>())
}

fn token_groups_layout_for(alignment: usize, stride: usize) -> (usize, usize) {
    let first = (size_of::<u32>() + alignment - 1) / alignment * alignment;
    (first, stride)
}

/// Read a native pointer from a byte buffer without assuming Vec alignment.
fn read_sid_ptr(buf: &[u8], offset: usize) -> Option<PSID> {
    let end = offset.checked_add(size_of::<PSID>())?;
    if end > buf.len() {
        return None;
    }
    // SAFETY: the bounds check covers one complete PSID-sized pointer. The
    // source is intentionally read unaligned because Vec<u8> has byte
    // alignment only. The pointer is validated by sid_string at each caller.
    Some(unsafe { read_unaligned(buf.as_ptr().add(offset).cast::<PSID>()) })
}

/// The primary token of this process, for hosts that report their own state.
pub fn current_token_facts() -> io::Result<TokenFacts> {
    let mut raw = null_mut();
    // SAFETY: the token handle is owned by this function.
    unsafe {
        ok(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw))?;
        let token = OwnedHandle::from_raw_handle(raw);
        token_facts(token.as_raw_handle())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_group_layout_matches_native_pointer_width() {
        let (first, stride) = token_groups_layout();
        match size_of::<PSID>() {
            4 => assert_eq!((first, stride), (4, 8)),
            8 => assert_eq!((first, stride), (8, 16)),
            width => panic!("unexpected PSID width {width}"),
        }
    }

    #[test]
    fn token_group_layout_covers_x86_and_x64_examples() {
        assert_eq!(token_groups_layout_for(4, 8), (4, 8));
        assert_eq!(token_groups_layout_for(8, 16), (8, 16));
    }

    #[test]
    fn sid_pointer_reader_accepts_unaligned_native_pointer() {
        let mut marker = 0u8;
        let address = (&mut marker as *mut u8) as usize;
        let mut bytes = vec![0u8; size_of::<PSID>() + 1];
        bytes[1..].copy_from_slice(&address.to_ne_bytes());
        let sid = read_sid_ptr(&bytes, 1).expect("complete unaligned pointer");
        assert_eq!(sid as usize, address);
    }

    #[test]
    fn sid_pointer_reader_rejects_truncated_pointer() {
        let bytes = vec![0u8; size_of::<PSID>() - 1];
        assert!(read_sid_ptr(&bytes, 0).is_none());
    }
}
