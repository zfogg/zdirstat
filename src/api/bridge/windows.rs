//! Windows named-pipe endpoint construction for the local bridge.
//!
//! Clients must still authenticate the server before exchanging bridge data.

use std::{ffi::OsStr, io, mem, ptr};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
};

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
        let name = format!(r"\\.\pipe\zdirstat-bridge-test-{}", std::process::id());
        let server = create(OsStr::new(&name), true).unwrap();
        assert!(create(OsStr::new(&name), true).is_err());
        let _client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
    }
}
