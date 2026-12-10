//! Windows named-pipe endpoint construction for the local bridge.
//!
//! Clients must still authenticate the server before exchanging bridge data.

use std::{ffi::OsStr, io, mem, os::windows::io::AsRawHandle, ptr};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, LocalFree},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        EqualSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsWellKnownSid,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TOKEN_USER, TokenIntegrityLevel, TokenUser, WinLocalSystemSid,
    },
    System::{
        Pipes::GetNamedPipeServerProcessId,
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: this wrapper only contains owned, valid handles.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Owns the token information buffer for as long as its SID is inspected.
struct TokenUserBuffer(Vec<usize>);

impl TokenUserBuffer {
    fn for_process(process: HANDLE) -> io::Result<Self> {
        let mut token = ptr::null_mut();
        // SAFETY: process is a live process handle and token is a valid out pointer.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle(token);
        let mut bytes = 0u32;
        // SAFETY: querying the required size with a null buffer is supported.
        unsafe {
            GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut bytes);
        }
        if bytes < mem::size_of::<TOKEN_USER>() as u32 || bytes > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid bridge peer token size",
            ));
        }
        let mut buffer = vec![0usize; (bytes as usize).div_ceil(mem::size_of::<usize>())];
        // SAFETY: the usize buffer is suitably aligned and has at least bytes bytes.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(buffer))
    }

    fn sid(&self) -> PSID {
        // SAFETY: GetTokenInformation populated an aligned TOKEN_USER in this buffer.
        unsafe { (*(self.0.as_ptr() as *const TOKEN_USER)).User.Sid }
    }
}

fn integrity_level(process: HANDLE) -> io::Result<u32> {
    let mut token = ptr::null_mut();
    // SAFETY: process is a live process handle and token is a valid out pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle(token);
    let mut bytes = 0u32;
    // SAFETY: this first call requests the size of the token information.
    unsafe {
        GetTokenInformation(token.0, TokenIntegrityLevel, ptr::null_mut(), 0, &mut bytes);
    }
    if bytes < mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 || bytes > 64 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid bridge integrity token size",
        ));
    }
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(mem::size_of::<usize>())];
    // SAFETY: the buffer is aligned and large enough for the reported token data.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            buffer.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the populated label contains a valid SID retained by buffer.
    let sid = unsafe {
        (*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL))
            .Label
            .Sid
    };
    // SAFETY: the SID was returned by GetTokenInformation.
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty bridge integrity SID",
        ));
    }
    // SAFETY: count is nonzero and the final subauthority belongs to this SID.
    Ok(unsafe { *GetSidSubAuthority(sid, u32::from(count - 1)) })
}

/// Authenticate a connected pipe's server as this user or LocalSystem.
/// The live pipe binds the reported PID to the server process; if it exits,
/// the connection breaks rather than transferring to a reused PID.
pub fn authenticate_server(client: &NamedPipeClient) -> io::Result<()> {
    let mut pid = 0u32;
    // SAFETY: client owns a valid pipe handle and pid is a valid out pointer.
    if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle().cast(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcess receives a PID returned by the operating system.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = OwnedHandle(process);
    let peer = TokenUserBuffer::for_process(process.0)?;
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle for this process.
    let current = TokenUserBuffer::for_process(unsafe { GetCurrentProcess() })?;
    // SAFETY: both SIDs remain valid while their owning buffers live.
    let allowed = unsafe {
        EqualSid(peer.sid(), current.sid()) != 0
            || IsWellKnownSid(peer.sid(), WinLocalSystemSid) != 0
    };
    // A medium-integrity process with the same user SID must not impersonate
    // the privileged indexer to a high-integrity server.
    // SAFETY: GetCurrentProcess returns this process's valid pseudo-handle.
    let own_process = unsafe { GetCurrentProcess() };
    if !allowed || integrity_level(process.0)? < integrity_level(own_process)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "bridge server has an untrusted user identity",
        ));
    }
    Ok(())
}

/// Create a local-only pipe with an explicit DACL for its owner, LocalSystem,
/// and administrators. The first instance is exclusive so another service
/// cannot silently attach an instance to an already occupied endpoint.
pub fn create(name: &OsStr, first: bool) -> io::Result<NamedPipeServer> {
    let descriptor_text: Vec<u16> = "D:P(A;;GA;;;OW)(A;;GA;;;SY)(A;;GA;;;BA)\0"
        .encode_utf16()
        .collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: descriptor_text is NUL-terminated and descriptor is a valid out pointer.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor_text.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    // SAFETY: attributes and its descriptor remain valid throughout the call.
    let result = unsafe {
        options.create_with_security_attributes_raw(
            name,
            (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
        )
    };
    // SAFETY: the descriptor was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe {
        LocalFree(descriptor.cast());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::windows::named_pipe::ClientOptions;

    #[tokio::test]
    async fn owner_connects_and_first_instance_is_exclusive() {
        use crate::api::bridge::{Request, read_frame_async, write_frame_async};
        let name = format!(r"\\.\pipe\zdirstat-bridge-test-{}", std::process::id());
        let mut server = create(OsStr::new(&name), true).unwrap();
        assert!(create(OsStr::new(&name), true).is_err());
        let mut client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        authenticate_server(&client).unwrap();
        let sender = tokio::spawn(async move {
            write_frame_async(&mut client, 23, Request::Roots)
                .await
                .unwrap();
        });
        assert_eq!(
            read_frame_async::<Request>(&mut server).await.unwrap().id,
            23
        );
        sender.await.unwrap();
    }
}
