//! Host key trust: the app's own JSON store first, then the user's OpenSSH `known_hosts` files (read only).
//!
//! The JSON store has the same shape as the Electron app's `known_hosts.json` (an array of entries with
//! `host`, `port`, `keyType`, `fingerprint`, `key`, `addedAt`), so trust decisions carry over.
//!
//! Keys are compared per key type, as OpenSSH does: a server that presents an Ed25519 key when only its RSA
//! key is known is *unknown* (a normal prompt), not *changed* (the loud warning).

use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde::{Deserialize, Serialize};

/// One trusted key in the app's store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostEntry {
    pub host: String,
    pub port: u16,
    /// e.g. `ssh-ed25519`, `ecdsa-sha2-nistp256`, `ssh-rsa`.
    pub key_type: String,
    /// `SHA256:…`
    pub fingerprint: String,
    /// Base64 of the public key blob (SSH wire format).
    pub key: String,
    /// Unix milliseconds.
    #[serde(default)]
    pub added_at: i64,
}

impl KnownHostEntry {
    pub fn new(host: &str, port: u16, blob: &[u8]) -> Self {
        KnownHostEntry {
            host: host.to_string(),
            port,
            key_type: key_type_of_blob(blob),
            fingerprint: fingerprint_sha256(blob),
            key: STANDARD.encode(blob),
            added_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        }
    }

    fn is_for(&self, host: &str, port: u16) -> bool {
        self.port == port && self.host.eq_ignore_ascii_case(host)
    }
}

/// What we know about a presented host key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    /// In the app's store or in an OpenSSH known_hosts file.
    Trusted,
    /// Never seen (possibly with keys of other types known).
    Unknown,
    /// A different key of the same type is on record.
    Changed { previous_fingerprint: Option<String> },
    /// Marked `@revoked` in a known_hosts file: never accept.
    Revoked,
}

/// Result of looking a key up in an OpenSSH known_hosts file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenSshMatch {
    Match,
    /// A key of the same type is listed for the host, but not this one.
    Mismatch {
        previous_fingerprint: Option<String>,
    },
    Revoked,
    None,
}

/// `SHA256:<base64 without padding>`, as `ssh-keygen -l` prints it.
pub fn fingerprint_sha256(blob: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, blob);
    format!("SHA256:{}", STANDARD_NO_PAD.encode(digest.as_ref()))
}

/// The key type named at the start of a public key blob.
pub fn key_type_of_blob(blob: &[u8]) -> String {
    if blob.len() < 4 {
        return "unknown".into();
    }
    let len = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    if len == 0 || len > 64 || blob.len() < 4 + len {
        return "unknown".into();
    }
    String::from_utf8_lossy(&blob[4..4 + len]).into_owned()
}

/// The names a host is listed under in known_hosts: `host`, or `[host]:port` off port 22.
fn host_names(host: &str, port: u16) -> String {
    let h = host.to_ascii_lowercase();
    if port == 22 { h } else { format!("[{h}]:{port}") }
}

/// Matches OpenSSH host patterns: `*` and `?` wildcards.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether a known_hosts host field (comma-separated patterns, `!negations`, or one hashed `|1|salt|hash`)
/// names `name`.
fn host_field_matches(field: &str, name: &str) -> bool {
    if let Some(rest) = field.strip_prefix("|1|") {
        return hashed_matches(rest, name);
    }
    let mut matched = false;
    for pat in field.split(',') {
        let pat = pat.trim();
        if pat.is_empty() {
            continue;
        }
        if let Some(neg) = pat.strip_prefix('!') {
            if wildcard_match(neg, name) {
                return false;
            }
        } else if wildcard_match(pat, name) {
            matched = true;
        }
    }
    matched
}

/// `salt|hash` of a hashed entry: HMAC-SHA1 keyed with the salt over the host name.
fn hashed_matches(rest: &str, name: &str) -> bool {
    let mut parts = rest.splitn(2, '|');
    let (Some(salt), Some(hash)) = (parts.next(), parts.next()) else { return false };
    let (Ok(salt), Ok(hash)) = (STANDARD.decode(salt.trim()), STANDARD.decode(hash.trim())) else { return false };
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &salt);
    ring::hmac::verify(&key, name.as_bytes(), &hash).is_ok()
}

/// Looks a key up in the contents of an OpenSSH known_hosts file.
pub fn match_openssh_known_hosts(content: &str, host: &str, port: u16, blob: &[u8]) -> OpenSshMatch {
    let key_b64 = STANDARD.encode(blob);
    let key_type = key_type_of_blob(blob);
    let name = host_names(host, port);
    let mut mismatch: Option<Option<String>> = None;
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(mut first) = fields.next() else { continue };
        let mut marker = "";
        if first.starts_with('@') {
            marker = first;
            let Some(next) = fields.next() else { continue };
            first = next;
        }
        if marker == "@cert-authority" {
            continue;
        }
        let (Some(typ), Some(b64)) = (fields.next(), fields.next()) else { continue };
        if typ != key_type {
            continue;
        }
        if !host_field_matches(first, &name) {
            continue;
        }
        if b64 == key_b64 {
            if marker == "@revoked" {
                return OpenSshMatch::Revoked;
            }
            return OpenSshMatch::Match;
        }
        if marker == "@revoked" {
            continue;
        }
        if mismatch.is_none() {
            mismatch = Some(STANDARD.decode(b64).ok().map(|b| fingerprint_sha256(&b)));
        }
    }
    match mismatch {
        Some(previous_fingerprint) => OpenSshMatch::Mismatch { previous_fingerprint },
        None => OpenSshMatch::None,
    }
}

/// Key types listed for a host in an OpenSSH known_hosts file (to prefer them during key exchange).
pub fn openssh_key_types_for(content: &str, host: &str, port: u16) -> Vec<String> {
    let name = host_names(host, port);
    let mut out = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('@') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(hosts), Some(typ)) = (fields.next(), fields.next()) else { continue };
        if host_field_matches(hosts, &name) && !out.iter().any(|t| t == typ) {
            out.push(typ.to_string());
        }
    }
    out
}

/// The OpenSSH known_hosts files consulted after the app's store: the user's, then the system's.
pub fn default_openssh_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = std::env::home_dir() {
        out.push(home.join(".ssh").join("known_hosts"));
        out.push(home.join(".ssh").join("known_hosts2"));
    }
    #[cfg(unix)]
    out.push(PathBuf::from("/etc/ssh/ssh_known_hosts"));
    #[cfg(windows)]
    if let Some(pd) = std::env::var_os("ProgramData") {
        out.push(PathBuf::from(pd).join("ssh").join("ssh_known_hosts"));
    }
    out
}

/// Serializes writes to the JSON store within this process.
static STORE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The app's JSON trust store.
#[derive(Debug, Clone)]
pub struct KnownHostsStore {
    path: PathBuf,
}

impl KnownHostsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        KnownHostsStore { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every entry; a missing or unreadable file is an empty store.
    pub async fn load(&self) -> Vec<KnownHostEntry> {
        match tokio::fs::read(&self.path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    pub async fn entries_for(&self, host: &str, port: u16) -> Vec<KnownHostEntry> {
        self.load().await.into_iter().filter(|e| e.is_for(host, port)).collect()
    }

    /// Adds or replaces the entry for the entry's host, port and key type.
    pub async fn save(&self, entry: KnownHostEntry) -> anyhow::Result<()> {
        let _guard = STORE_LOCK.lock().await;
        let mut list = self.load().await;
        list.retain(|e| !(e.is_for(&entry.host, entry.port) && e.key_type == entry.key_type));
        list.push(entry);
        self.persist(&list).await
    }

    /// Forgets every key of a host.
    pub async fn remove(&self, host: &str, port: u16) -> anyhow::Result<()> {
        let _guard = STORE_LOCK.lock().await;
        let mut list = self.load().await;
        list.retain(|e| !e.is_for(host, port));
        self.persist(&list).await
    }

    async fn persist(&self, list: &[KnownHostEntry]) -> anyhow::Result<()> {
        if let Some(dir) = self.path.parent()
            && !dir.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(dir).await?;
        }
        let tmp = self.path.with_extension("json.tmp");
        tokio::fs::write(&tmp, serde_json::to_vec_pretty(list)?).await?;
        tokio::fs::rename(&tmp, &self.path).await?;
        Ok(())
    }
}

/// Checks a presented key against the app's store, then the OpenSSH files.
pub async fn check_host_key(
    store: &KnownHostsStore,
    openssh_files: &[PathBuf],
    host: &str,
    port: u16,
    blob: &[u8],
) -> HostKeyStatus {
    let key_type = key_type_of_blob(blob);
    let key_b64 = STANDARD.encode(blob);
    for e in store.entries_for(host, port).await {
        if e.key_type != key_type {
            continue;
        }
        if e.key == key_b64 {
            return HostKeyStatus::Trusted;
        }
        return HostKeyStatus::Changed { previous_fingerprint: Some(e.fingerprint.clone()) };
    }
    let mut status = HostKeyStatus::Unknown;
    for f in openssh_files {
        let Ok(content) = tokio::fs::read_to_string(f).await else { continue };
        match match_openssh_known_hosts(&content, host, port, blob) {
            OpenSshMatch::Match => return HostKeyStatus::Trusted,
            OpenSshMatch::Revoked => return HostKeyStatus::Revoked,
            OpenSshMatch::Mismatch { previous_fingerprint } => {
                if status == HostKeyStatus::Unknown {
                    status = HostKeyStatus::Changed { previous_fingerprint };
                }
            }
            OpenSshMatch::None => {}
        }
    }
    status
}

/// Key types already trusted for a host, from both sources, in no particular order.
pub async fn known_key_types(store: &KnownHostsStore, openssh_files: &[PathBuf], host: &str, port: u16) -> Vec<String> {
    let mut out: Vec<String> = store.entries_for(host, port).await.into_iter().map(|e| e.key_type).collect();
    for f in openssh_files {
        let Ok(content) = tokio::fs::read_to_string(f).await else { continue };
        for t in openssh_key_types_for(&content, host, port) {
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real ed25519 public key blob (from an OpenSSH public key line).
    const ED_LINE: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILI6LUWXmw29O9iOoB0JpEwBJ+DZtw43bcHrqeS7si8U test@example";
    const ED_LINE2: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFhlVtZOBY4JXqqTqnixhC5RGJTy57e5ucSc4QUWkyE7 other@example";

    fn blob(line: &str) -> Vec<u8> {
        STANDARD.decode(line.split_whitespace().nth(1).unwrap()).unwrap()
    }

    fn hashed_entry(name: &str, salt: &[u8], line: &str) -> String {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, salt);
        let tag = ring::hmac::sign(&key, name.as_bytes());
        let mut parts = line.split_whitespace();
        let typ = parts.next().unwrap();
        let b64 = parts.next().unwrap();
        format!("|1|{}|{} {typ} {b64}", STANDARD.encode(salt), STANDARD.encode(tag.as_ref()))
    }

    #[test]
    fn key_type_and_fingerprint() {
        let b = blob(ED_LINE);
        assert_eq!(key_type_of_blob(&b), "ssh-ed25519");
        let fp = fingerprint_sha256(&b);
        assert!(fp.starts_with("SHA256:"));
        assert!(!fp.ends_with('='));
        assert_eq!(fp.len(), "SHA256:".len() + 43);
        assert_eq!(key_type_of_blob(&[0, 0]), "unknown");
    }

    #[test]
    fn plain_entries() {
        let b = blob(ED_LINE);
        let content = format!("# comment\n\nexample.com,10.0.0.1 {ED_LINE}\n");
        assert_eq!(match_openssh_known_hosts(&content, "example.com", 22, &b), OpenSshMatch::Match);
        assert_eq!(match_openssh_known_hosts(&content, "EXAMPLE.com", 22, &b), OpenSshMatch::Match);
        assert_eq!(match_openssh_known_hosts(&content, "10.0.0.1", 22, &b), OpenSshMatch::Match);
        assert_eq!(match_openssh_known_hosts(&content, "other.com", 22, &b), OpenSshMatch::None);
        // Port 22 entries do not cover other ports.
        assert_eq!(match_openssh_known_hosts(&content, "example.com", 2222, &b), OpenSshMatch::None);
    }

    #[test]
    fn bracketed_port_entries() {
        let b = blob(ED_LINE);
        let content = format!("[example.com]:2222 {ED_LINE}\n");
        assert_eq!(match_openssh_known_hosts(&content, "example.com", 2222, &b), OpenSshMatch::Match);
        assert_eq!(match_openssh_known_hosts(&content, "example.com", 22, &b), OpenSshMatch::None);
    }

    #[test]
    fn mismatch_reports_previous_fingerprint() {
        let b = blob(ED_LINE);
        let other = blob(ED_LINE2);
        let content = format!("example.com {ED_LINE2}\n");
        assert_eq!(
            match_openssh_known_hosts(&content, "example.com", 22, &b),
            OpenSshMatch::Mismatch { previous_fingerprint: Some(fingerprint_sha256(&other)) }
        );
    }

    #[test]
    fn other_key_types_do_not_conflict() {
        let b = blob(ED_LINE);
        let content = "example.com ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ== x\n";
        assert_eq!(match_openssh_known_hosts(content, "example.com", 22, &b), OpenSshMatch::None);
        assert_eq!(openssh_key_types_for(content, "example.com", 22), vec!["ssh-rsa".to_string()]);
    }

    #[test]
    fn hashed_entries() {
        let b = blob(ED_LINE);
        let salt = b"0123456789abcdef0123";
        let content =
            hashed_entry("example.com", salt, ED_LINE) + "\n" + &hashed_entry("[db.local]:2200", salt, ED_LINE);
        assert_eq!(match_openssh_known_hosts(&content, "example.com", 22, &b), OpenSshMatch::Match);
        assert_eq!(match_openssh_known_hosts(&content, "db.local", 2200, &b), OpenSshMatch::Match);
        assert_eq!(match_openssh_known_hosts(&content, "db.local", 22, &b), OpenSshMatch::None);
        assert_eq!(match_openssh_known_hosts(&content, "nope", 22, &b), OpenSshMatch::None);
        // A corrupt hashed field is skipped.
        assert_eq!(
            match_openssh_known_hosts(&format!("|1|@@|@@ {ED_LINE}"), "example.com", 22, &b),
            OpenSshMatch::None
        );
    }

    #[test]
    fn wildcards_negation_markers() {
        let b = blob(ED_LINE);
        let content = format!("*.example.com,!bad.example.com {ED_LINE}\n");
        assert_eq!(match_openssh_known_hosts(&content, "db.example.com", 22, &b), OpenSshMatch::Match);
        assert_eq!(match_openssh_known_hosts(&content, "bad.example.com", 22, &b), OpenSshMatch::None);
        assert!(wildcard_match("db?.example.*", "db1.example.org"));
        assert!(!wildcard_match("db?.example.*", "db12.example.org"));

        let revoked = format!("@revoked * {ED_LINE}\n");
        assert_eq!(match_openssh_known_hosts(&revoked, "anything", 22, &b), OpenSshMatch::Revoked);
        let ca = format!("@cert-authority *.example.com {ED_LINE}\n");
        assert_eq!(match_openssh_known_hosts(&ca, "db.example.com", 22, &b), OpenSshMatch::None);
    }

    #[tokio::test]
    async fn store_round_trip_and_check() {
        let dir = std::env::temp_dir().join(format!("sag-ssh-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = KnownHostsStore::new(dir.join("sub").join("known_hosts.json"));
        let b = blob(ED_LINE);
        let other = blob(ED_LINE2);
        assert_eq!(check_host_key(&store, &[], "h", 22, &b).await, HostKeyStatus::Unknown);
        store.save(KnownHostEntry::new("h", 22, &b)).await.unwrap();
        assert_eq!(check_host_key(&store, &[], "H", 22, &b).await, HostKeyStatus::Trusted);
        assert_eq!(check_host_key(&store, &[], "h", 23, &b).await, HostKeyStatus::Unknown);
        assert_eq!(
            check_host_key(&store, &[], "h", 22, &other).await,
            HostKeyStatus::Changed { previous_fingerprint: Some(fingerprint_sha256(&b)) }
        );
        // Replacing keeps one entry per host, port and type.
        store.save(KnownHostEntry::new("h", 22, &other)).await.unwrap();
        assert_eq!(store.load().await.len(), 1);
        assert_eq!(check_host_key(&store, &[], "h", 22, &other).await, HostKeyStatus::Trusted);
        assert_eq!(known_key_types(&store, &[], "h", 22).await, vec!["ssh-ed25519".to_string()]);

        // The OpenSSH file is the second source.
        let ossh = dir.join("known_hosts");
        std::fs::write(&ossh, format!("[g]:2222 {ED_LINE}\n")).unwrap();
        assert_eq!(check_host_key(&store, std::slice::from_ref(&ossh), "g", 2222, &b).await, HostKeyStatus::Trusted);
        assert_eq!(
            check_host_key(&store, std::slice::from_ref(&ossh), "g", 2222, &other).await,
            HostKeyStatus::Changed { previous_fingerprint: Some(fingerprint_sha256(&b)) }
        );
        // The JSON is the Electron app's format.
        let json = std::fs::read_to_string(store.path()).unwrap();
        assert!(json.contains("\"keyType\"") && json.contains("\"addedAt\""));
        store.remove("h", 22).await.unwrap();
        assert!(store.load().await.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
