//! Client authentication: password (and keyboard-interactive with the same password), private keys, and the
//! SSH agent.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail};
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg};
use russh::{MethodKind, MethodSet};
use sag_core::SshAuth;

use crate::SshOptions;
use crate::session::{ClientHandler, ConnectOverrides};

/// Default keys, in the order OpenSSH tries them.
pub const DEFAULT_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

type Handle = client::Handle<ClientHandler>;

/// The outcome of one method.
enum Step {
    Done,
    /// Rejected; `partial` means the method was accepted but the server wants another one as well.
    Failed {
        remaining: MethodSet,
        partial: bool,
    },
}

impl From<AuthResult> for Step {
    fn from(r: AuthResult) -> Self {
        match r {
            AuthResult::Success => Step::Done,
            AuthResult::Failure { remaining_methods, partial_success } => {
                Step::Failed { remaining: remaining_methods, partial: partial_success }
            }
        }
    }
}

pub(crate) async fn authenticate(
    handle: &mut Handle,
    opts: &SshOptions,
    ov: &ConnectOverrides,
    port: u16,
) -> anyhow::Result<()> {
    let user = opts.config.user.trim().to_string();
    let host = opts.config.host.trim().to_string();
    let who = if port == 22 { format!("{user}@{host}") } else { format!("{user}@{host}:{port}") };
    let step = match opts.config.auth {
        SshAuth::Password => {
            let pw = opts.password.clone().unwrap_or_default();
            match password_or_keyboard(handle, &user, &pw).await? {
                Step::Done => return Ok(()),
                Step::Failed { .. } => {
                    let hint = if opts.password.as_deref().unwrap_or("").is_empty() {
                        "No password was given."
                    } else {
                        "Check the user name and password."
                    };
                    bail!("Permission denied (password) for {who}. {hint}");
                }
            }
        }
        SshAuth::Key => with_keys(handle, &user, opts, ov, &who).await?,
        SshAuth::Agent => with_agent(handle, &user, ov, &who).await?,
    };
    match step {
        Step::Done => Ok(()),
        Step::Failed { remaining, partial: true } => {
            // The key was accepted, but the server wants a second factor.
            let wants_password =
                remaining.iter().any(|m| matches!(m, MethodKind::Password | MethodKind::KeyboardInteractive));
            match (&opts.password, wants_password) {
                (Some(pw), true) => match password_or_keyboard(handle, &user, pw).await? {
                    Step::Done => Ok(()),
                    Step::Failed { .. } => {
                        bail!("Permission denied for {who}: the key was accepted but the password was not.")
                    }
                },
                _ => bail!(
                    "{who} accepted the key but requires another authentication step ({}).",
                    method_names(&remaining)
                ),
            }
        }
        Step::Failed { remaining, .. } => {
            bail!("Permission denied for {who} (the server offers: {}).", method_names(&remaining))
        }
    }
}

fn method_names(m: &MethodSet) -> String {
    let names: Vec<&str> = m.iter().map(<&str>::from).collect();
    if names.is_empty() { "none offered".into() } else { names.join(", ") }
}

/// Password, then keyboard-interactive answering every prompt with the password.
async fn password_or_keyboard(handle: &mut Handle, user: &str, password: &str) -> anyhow::Result<Step> {
    let first: Step = handle.authenticate_password(user, password).await.map_err(closed)?.into();
    let remaining = match first {
        Step::Done => return Ok(Step::Done),
        Step::Failed { partial: true, remaining } => return Ok(Step::Failed { partial: true, remaining }),
        Step::Failed { remaining, .. } => remaining,
    };
    if !remaining.contains(&MethodKind::KeyboardInteractive) {
        return Ok(Step::Failed { remaining, partial: false });
    }
    let mut reply = handle.authenticate_keyboard_interactive_start(user, None::<String>).await.map_err(closed)?;
    for _ in 0..8 {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(Step::Done),
            KeyboardInteractiveAuthResponse::Failure { remaining_methods, partial_success } => {
                return Ok(Step::Failed { remaining: remaining_methods, partial: partial_success });
            }
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts.iter().map(|_| password.to_string()).collect();
                reply = handle.authenticate_keyboard_interactive_respond(answers).await.map_err(closed)?;
            }
        }
    }
    Ok(Step::Failed { remaining, partial: false })
}

fn closed(e: russh::Error) -> anyhow::Error {
    anyhow!("The server closed the connection during authentication ({e}).")
}

fn expand_home(p: &str) -> PathBuf {
    if p == "~" {
        return std::env::home_dir().unwrap_or_else(|| PathBuf::from(p));
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\"))
        && let Some(h) = std::env::home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(p)
}

fn load_key(path: &Path, passphrase: Option<&str>) -> anyhow::Result<PrivateKey> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow!("Could not read private key {}: {e}", path.display()))?;
    let passphrase = passphrase.filter(|p| !p.is_empty());
    match russh::keys::decode_secret_key(&text, passphrase) {
        Ok(k) => Ok(k),
        Err(russh::keys::Error::KeyIsEncrypted) => {
            bail!("The private key {} is encrypted. Enter its passphrase and try again.", path.display())
        }
        Err(e) if passphrase.is_some() && looks_encrypted(&text) => {
            bail!("Could not decrypt the private key {}: wrong passphrase? ({e})", path.display())
        }
        Err(e) => bail!("Could not read the private key {}: {e}", path.display()),
    }
}

fn looks_encrypted(text: &str) -> bool {
    text.contains("ENCRYPTED") || text.contains("Proc-Type: 4,ENCRYPTED") || {
        // OpenSSH format: the cipher name is in the base64 body; an unencrypted key says "none".
        text.contains("BEGIN OPENSSH PRIVATE KEY") && !text.contains("b3BlbnNzaC1rZXktdjEAAAAABG5vbmU")
    }
}

async fn rsa_hash(handle: &Handle) -> Option<HashAlg> {
    match handle.best_supported_rsa_hash().await {
        Ok(Some(h)) => h,
        // No server-sig-algs: SHA-256 is what modern servers accept.
        _ => Some(HashAlg::Sha256),
    }
}

async fn with_keys(
    handle: &mut Handle,
    user: &str,
    opts: &SshOptions,
    ov: &ConnectOverrides,
    who: &str,
) -> anyhow::Result<Step> {
    let explicit = opts.config.key_path.trim();
    let candidates: Vec<PathBuf> = if explicit.is_empty() {
        let dir = ov.ssh_dir.clone().or_else(|| std::env::home_dir().map(|h| h.join(".ssh")));
        let Some(dir) = dir else { bail!("No private key given and no home directory to look for one in.") };
        let found: Vec<PathBuf> = DEFAULT_KEYS.iter().map(|n| dir.join(n)).filter(|p| p.is_file()).collect();
        if found.is_empty() {
            bail!("No private key path given and none of {} exist in {}.", DEFAULT_KEYS.join(", "), dir.display());
        }
        found
    } else {
        vec![expand_home(explicit)]
    };
    let mut skipped = Vec::new();
    let mut tried = Vec::new();
    for path in &candidates {
        let key = match load_key(path, opts.passphrase.as_deref()) {
            Ok(k) => k,
            // An explicitly chosen key must load; default keys that do not are skipped.
            Err(e) if !explicit.is_empty() => return Err(e),
            Err(e) => {
                skipped.push(format!("{e:#}"));
                continue;
            }
        };
        let hash = if key.algorithm().is_rsa() { rsa_hash(handle).await } else { None };
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
        let step: Step = handle.authenticate_publickey(user, key).await.map_err(closed)?.into();
        match step {
            Step::Done => return Ok(Step::Done),
            Step::Failed { partial: true, remaining } => return Ok(Step::Failed { partial: true, remaining }),
            Step::Failed { remaining, .. } => {
                tried.push(path.display().to_string());
                if !remaining.contains(&MethodKind::PublicKey) {
                    break;
                }
            }
        }
    }
    if let Some(pw) = &opts.password {
        // Some servers take a password where the key is not authorized.
        if let Step::Done = password_or_keyboard(handle, user, pw).await? {
            return Ok(Step::Done);
        }
    }
    let mut msg = if tried.is_empty() {
        format!("Permission denied (publickey) for {who}: no usable private key.")
    } else {
        format!(
            "Permission denied (publickey) for {who}. Check that the key ({}) is authorized for this user (~/.ssh/authorized_keys on the server).",
            tried.join(", ")
        )
    };
    for s in skipped {
        msg.push_str("\nSkipped: ");
        msg.push_str(&s);
    }
    bail!(msg)
}

type DynAgent =
    russh::keys::agent::client::AgentClient<Box<dyn russh::keys::agent::client::AgentStream + Send + Unpin>>;

#[cfg(unix)]
async fn connect_agent(ov: &ConnectOverrides) -> anyhow::Result<DynAgent> {
    use russh::keys::agent::client::AgentClient;
    let path = match &ov.agent {
        Some(p) => p.clone(),
        None => match std::env::var_os("SSH_AUTH_SOCK") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => bail!("No SSH agent found: SSH_AUTH_SOCK is not set. Start ssh-agent and add your key (ssh-add)."),
        },
    };
    let agent = AgentClient::connect_uds(&path)
        .await
        .map_err(|e| anyhow!("Could not reach the SSH agent at {}: {e}", path.display()))?;
    Ok(agent.dynamic())
}

#[cfg(windows)]
async fn connect_agent(ov: &ConnectOverrides) -> anyhow::Result<DynAgent> {
    use russh::keys::agent::client::AgentClient;
    let pipe = ov
        .agent
        .clone()
        .or_else(|| std::env::var_os("SSH_AUTH_SOCK").filter(|s| !s.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(r"\\.\pipe\openssh-ssh-agent"));
    if let Ok(Ok(a)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), AgentClient::connect_named_pipe(&pipe)).await
    {
        return Ok(a.dynamic());
    }
    match AgentClient::connect_pageant().await {
        Ok(a) => Ok(a.dynamic()),
        Err(_) => bail!(
            "No SSH agent found: start the \"OpenSSH Authentication Agent\" service (or Pageant) and add your key."
        ),
    }
}

#[cfg(not(any(unix, windows)))]
async fn connect_agent(_ov: &ConnectOverrides) -> anyhow::Result<DynAgent> {
    bail!("SSH agents are not supported on this platform.")
}

async fn with_agent(handle: &mut Handle, user: &str, ov: &ConnectOverrides, who: &str) -> anyhow::Result<Step> {
    let mut agent = connect_agent(ov).await?;
    let identities =
        agent.request_identities().await.map_err(|e| anyhow!("The SSH agent did not list its keys: {e}"))?;
    if identities.is_empty() {
        bail!("The SSH agent has no keys loaded (check with ssh-add -l).");
    }
    let mut tried = 0usize;
    for id in identities {
        let result = match id {
            AgentIdentity::PublicKey { key, .. } => {
                let hash = if key.algorithm().is_rsa() { rsa_hash(handle).await } else { None };
                handle.authenticate_publickey_with(user, key, hash, &mut agent).await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                let hash = if certificate.algorithm().is_rsa() { rsa_hash(handle).await } else { None };
                handle.authenticate_certificate_with(user, certificate, hash, &mut agent).await
            }
        };
        tried += 1;
        match result {
            Ok(r) => match Step::from(r) {
                Step::Done => return Ok(Step::Done),
                Step::Failed { partial: true, remaining } => return Ok(Step::Failed { partial: true, remaining }),
                Step::Failed { remaining, .. } => {
                    if !remaining.contains(&MethodKind::PublicKey) {
                        break;
                    }
                }
            },
            // The agent would not sign with this key (confirmation declined, smartcard missing...): next one.
            Err(e) => tracing::debug!("ssh agent could not sign: {e:?}"),
        }
    }
    bail!("Permission denied (publickey) for {who}: none of the {tried} keys in the SSH agent were accepted.")
}
