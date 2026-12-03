//! Client for the operating system's running `ssh-agent` (KeePassXC-style).
//!
//! Instead of requiring users to change `SSH_AUTH_SOCK` or `~/.ssh/config`,
//! friendlypass connects as a client to the OS's existing SSH agent:
//!
//! * **macOS / Linux:** the Unix domain socket in `$SSH_AUTH_SOCK`;
//! * **Windows:** the built-in OpenSSH Authentication Agent named pipe
//!   `\\.\pipe\openssh-ssh-agent`.
//!
//! On unlock, keys are pushed via `SSH2_AGENTC_ADD_IDENTITY` (type 17); on
//! lock or quit, previously pushed keys are removed via
//! `SSH2_AGENTC_REMOVE_IDENTITY` (type 18).

use std::io::{Read, Write};

use anyhow::{bail, Context, Result};

use crate::openssh::{put_string, SshIdentity};
use crate::protocol::{
    encode_message, SSH2_AGENTC_REMOVE_IDENTITY, SSH_AGENT_FAILURE, SSH_AGENT_SUCCESS,
};

/// Default named pipe used by Windows's built-in OpenSSH Authentication Agent.
pub const WINDOWS_OPENSSH_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// Return the OS's default SSH agent endpoint, if available.
pub fn system_agent_endpoint() -> Option<String> {
    #[cfg(unix)]
    {
        std::env::var("SSH_AUTH_SOCK")
            .ok()
            .filter(|s| !s.trim().is_empty())
    }
    #[cfg(windows)]
    {
        Some(WINDOWS_OPENSSH_AGENT_PIPE.to_owned())
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// Push one identity into the external SSH agent at `endpoint`.
pub fn add_identity(endpoint: &str, identity: &SshIdentity) -> Result<()> {
    let body = identity.encode_add_identity_body();
    let reply = send_request(endpoint, &body)?;
    match reply.first().copied() {
        Some(SSH_AGENT_SUCCESS) => Ok(()),
        Some(SSH_AGENT_FAILURE) => {
            bail!("the system SSH agent refused to add '{}'", identity.comment)
        }
        other => bail!(
            "unexpected reply from system SSH agent for '{}': {:?}",
            identity.comment,
            other
        ),
    }
}

/// Remove one identity (identified by its SSH wire public-key blob) from the
/// external SSH agent at `endpoint`.
pub fn remove_identity(endpoint: &str, public_blob: &[u8]) -> Result<()> {
    let mut body = Vec::with_capacity(public_blob.len() + 5);
    body.push(SSH2_AGENTC_REMOVE_IDENTITY);
    put_string(&mut body, public_blob);
    let reply = send_request(endpoint, &body)?;
    match reply.first().copied() {
        Some(SSH_AGENT_SUCCESS) | Some(SSH_AGENT_FAILURE) => Ok(()),
        other => bail!("unexpected reply from system SSH agent on remove: {other:?}"),
    }
}

/// Push all `identities` into `endpoint`, returning `(added_public_blobs, errors)`.
pub fn add_identities(endpoint: &str, identities: &[SshIdentity]) -> (Vec<Vec<u8>>, Vec<String>) {
    let mut added = Vec::new();
    let mut errors = Vec::new();
    for identity in identities {
        match add_identity(endpoint, identity) {
            Ok(()) => added.push(identity.public_blob()),
            Err(err) => errors.push(format!("{}: {err:#}", identity.comment)),
        }
    }
    (added, errors)
}

/// Best-effort removal of previously added identities from `endpoint`.
pub fn remove_identities(endpoint: &str, public_blobs: &[Vec<u8>]) {
    for blob in public_blobs {
        let _ = remove_identity(endpoint, blob);
    }
}

fn send_request(endpoint: &str, body: &[u8]) -> Result<Vec<u8>> {
    let frame = encode_message(body);
    let mut stream = connect(endpoint)?;
    stream
        .write_all(&frame)
        .with_context(|| format!("failed writing to SSH agent {endpoint}"))?;
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .with_context(|| format!("failed reading reply length from SSH agent {endpoint}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > 1024 * 1024 {
        bail!("invalid SSH agent reply length: {len}");
    }
    let mut reply = vec![0u8; len];
    stream
        .read_exact(&mut reply)
        .with_context(|| format!("failed reading reply body from SSH agent {endpoint}"))?;
    Ok(reply)
}

#[cfg(unix)]
fn connect(endpoint: &str) -> Result<std::os::unix::net::UnixStream> {
    use std::time::Duration;
    let stream = std::os::unix::net::UnixStream::connect(endpoint)
        .with_context(|| format!("cannot connect to SSH agent socket {endpoint}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    Ok(stream)
}

#[cfg(windows)]
fn connect(endpoint: &str) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(endpoint)
        .with_context(|| {
            format!(
                "cannot connect to Windows OpenSSH Authentication Agent ({endpoint}); \
                 ensure the 'OpenSSH Authentication Agent' service is running"
            )
        })
}

#[cfg(not(any(unix, windows)))]
fn connect(endpoint: &str) -> Result<std::fs::File> {
    bail!("system SSH agent client is not supported on this platform ({endpoint})")
}
