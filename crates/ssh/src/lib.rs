//! sag-ssh: the SSH client the app uses for tunnels, remote SQLite files and the remote file browser.
//!
//! Built on russh (pure Rust, `ring` crypto). Only `exec`, `sftp` and `direct-tcpip` channels are ever
//! opened; never a shell.
//!
//! * [`SshSession::connect`] verifies the host key *before* authenticating: the app's JSON store first, then
//!   `~/.ssh/known_hosts` (plain, `[host]:port` and hashed entries; never written). Unknown and changed keys
//!   go to the [`HostKeyVerifier`]; accepted keys are saved to the JSON store.
//! * [`SshSession::forward`] opens a local port whose connections are forwarded to a remote host and port.
//! * [`SshSession::exec`] runs a command with piped stdin/stdout and captured stderr.
//! * [`SshSession::read_dir`] lists a remote directory over SFTP.

use std::path::PathBuf;
use std::sync::Arc;

mod auth;
mod exec;
pub mod hostkeys;
mod session;
#[cfg(feature = "test-server")]
pub mod testing;
mod tunnel;

pub use exec::{ExecProcess, ExecStatus, ExecStdin, ExecStdout, ExitState};
#[doc(hidden)]
pub use session::ConnectOverrides;
pub use session::{ExecOutput, SshSession};
pub use tunnel::Tunnel;

/// Everything needed to open an SSH connection.
#[derive(Clone)]
pub struct SshOptions {
    pub config: sag_core::SshConfig,
    /// Password for [`sag_core::SshAuth::Password`]; for the other methods, tried as a second factor when the
    /// server asks for one.
    pub password: Option<String>,
    /// Passphrase of an encrypted private key.
    pub passphrase: Option<String>,
    /// The app's JSON store of trusted host keys (created when the first key is accepted).
    pub known_hosts: PathBuf,
    pub verifier: Arc<dyn HostKeyVerifier>,
}

impl std::fmt::Debug for SshOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshOptions")
            .field("config", &self.config)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("passphrase", &self.passphrase.as_ref().map(|_| "***"))
            .field("known_hosts", &self.known_hosts)
            .finish()
    }
}

/// Asks the user whether to trust a host key that is not on record (or that changed).
#[async_trait::async_trait]
pub trait HostKeyVerifier: Send + Sync {
    /// `true` accepts the key (it is then saved to the app's store); `false` aborts the connection.
    async fn confirm(&self, prompt: HostKeyPrompt) -> bool;
}

/// What the user is asked about a host key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    /// e.g. `ssh-ed25519`.
    pub key_type: String,
    /// `SHA256:…`, as `ssh-keygen -l` shows it.
    pub fingerprint: String,
    /// A different key of this type was on record: possibly a man-in-the-middle. The UI warns loudly.
    pub changed: bool,
    pub previous_fingerprint: Option<String>,
}

/// One entry of a remote directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    /// Absolute remote path.
    pub path: String,
    /// A directory, or a symlink to one.
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    /// Unix seconds.
    pub mtime: Option<i64>,
}

/// A remote directory: directories first, then files, each by name (case-insensitive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirListing {
    /// The canonical absolute path that was listed.
    pub path: String,
    /// `None` at `/`.
    pub parent: Option<String>,
    pub entries: Vec<FileEntry>,
}

/// A verifier that refuses every unknown or changed key (only keys already on record connect).
pub struct TrustedOnly;

#[async_trait::async_trait]
impl HostKeyVerifier for TrustedOnly {
    async fn confirm(&self, _prompt: HostKeyPrompt) -> bool {
        false
    }
}
