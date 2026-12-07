//! The secrets of connections and SSH profiles, in the OS keychain, by "owner:field".
//!
//! macOS asks for the login password whenever an app reads a keychain item saved by a different build of it,
//! once per item, and after an update the app is a different build (it is signed ad hoc, so its identity is
//! the hash of its code). With an item per secret, read again on every connect, each update meant a question
//! for every saved password, several at once when the tabs reopened at launch connected together. So on macOS
//! all secrets are in one item, read once per launch and kept in memory: macOS asks at most once after an
//! update, and not again once allowed with "Always Allow". Secrets saved by earlier versions, an item each,
//! move into it the first time they are needed.
//!
//! Elsewhere nothing asks, and each secret stays an item of its own (Windows limits an item to 2.5 KB); they
//! are kept in memory once read too.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde::{Deserialize, Serialize};

const SERVICE: &str = "Sagittarion";

/// The account of the item that holds them all, on macOS. Single secrets are "owner:field", never this.
const ALL: &str = "all";

static KEYCHAIN: LazyLock<Keychain<OsKeychain>> =
    LazyLock::new(|| Keychain::new(OsKeychain, cfg!(target_os = "macos")));

/// The secret saved under `key`. Blocking, and on macOS it may wait on the system asking for the password:
/// call it off the UI thread.
pub fn get(key: &str) -> Option<String> {
    KEYCHAIN.get(key)
}

/// Saves the secret under `key`, or removes it for `None`.
pub fn set(key: &str, value: Option<&str>) -> anyhow::Result<()> {
    KEYCHAIN.set(key, value)
}

/// Where items are kept: the OS keychain, or a map in tests.
trait Backend {
    /// `None` when there is no such item.
    fn get(&self, account: &str) -> anyhow::Result<Option<String>>;
    fn set(&self, account: &str, value: &str) -> anyhow::Result<()>;
    /// Fine when there is no such item.
    fn delete(&self, account: &str) -> anyhow::Result<()>;
}

struct OsKeychain;

impl Backend for OsKeychain {
    fn get(&self, account: &str) -> anyhow::Result<Option<String>> {
        match keyring::Entry::new(SERVICE, account)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn set(&self, account: &str, value: &str) -> anyhow::Result<()> {
        Ok(keyring::Entry::new(SERVICE, account)?.set_password(value)?)
    }

    fn delete(&self, account: &str) -> anyhow::Result<()> {
        match keyring::Entry::new(SERVICE, account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// The secrets read so far; with one item, all of them, as saved in it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Vault {
    secrets: BTreeMap<String, String>,
    /// Secrets moved in from an item of their own that is still there (with one item): that item goes when
    /// the secret is changed or removed.
    moved: BTreeSet<String>,
}

struct Keychain<B> {
    backend: B,
    /// All secrets in one item (macOS), or an item each.
    one_item: bool,
    /// `None` until the one item has been read (always read, without it).
    cache: Mutex<Option<Vault>>,
}

impl<B: Backend> Keychain<B> {
    fn new(backend: B, one_item: bool) -> Self {
        Keychain { backend, one_item, cache: Mutex::new(None) }
    }

    /// The cached secrets, reading the one item first if need be. `None` when it could not be read (the user
    /// declined, say): it is read again next time.
    fn load<'a>(&self, cache: &'a mut Option<Vault>) -> Option<&'a mut Vault> {
        if cache.is_none() {
            let vault = if self.one_item {
                match self.backend.get(ALL) {
                    Ok(Some(json)) => serde_json::from_str(&json).unwrap_or_else(|e| {
                        tracing::warn!("the saved secrets could not be read ({e}); starting over");
                        Vault::default()
                    }),
                    Ok(None) => Vault::default(),
                    Err(e) => {
                        tracing::warn!("reading the keychain: {e:#}");
                        return None;
                    }
                }
            } else {
                Vault::default()
            };
            *cache = Some(vault);
        }
        cache.as_mut()
    }

    fn get(&self, key: &str) -> Option<String> {
        // Held while the keychain is read, so that connections opening together ask the system once.
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let vault = self.load(&mut cache)?;
        if let Some(v) = vault.secrets.get(key) {
            return Some(v.clone());
        }
        // An item of its own: not read yet, or (with one item) saved by an earlier version.
        let value = match self.backend.get(key) {
            Ok(v) => v?,
            Err(e) => {
                tracing::warn!("reading the keychain: {e:#}");
                return None;
            }
        };
        vault.secrets.insert(key.to_string(), value.clone());
        if self.one_item {
            vault.moved.insert(key.to_string());
            if let Err(e) = self.save(vault) {
                tracing::warn!("saving to the keychain: {e:#}");
            }
        }
        Some(value)
    }

    fn set(&self, key: &str, value: Option<&str>) -> anyhow::Result<()> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(vault) = self.load(&mut cache) else {
            anyhow::bail!("Sagittarion could not read its saved passwords from the keychain");
        };
        if !self.one_item {
            match value {
                Some(v) => self.backend.set(key, v)?,
                None => self.backend.delete(key)?,
            }
            match value {
                Some(v) => vault.secrets.insert(key.to_string(), v.to_string()),
                None => vault.secrets.remove(key),
            };
            return Ok(());
        }
        // A secret not in the one item may still be in one of its own, from an earlier version.
        let on_its_own = !vault.secrets.contains_key(key) || vault.moved.contains(key);
        if vault.secrets.get(key).map(String::as_str) != value || vault.moved.contains(key) {
            let mut next = vault.clone();
            match value {
                Some(v) => next.secrets.insert(key.to_string(), v.to_string()),
                None => next.secrets.remove(key),
            };
            next.moved.remove(key);
            self.save(&next)?;
            *vault = next;
        }
        if on_its_own && let Err(e) = self.backend.delete(key) {
            // It would keep the old value, not used again.
            tracing::warn!("removing an old keychain item: {e:#}");
        }
        Ok(())
    }

    fn save(&self, vault: &Vault) -> anyhow::Result<()> {
        self.backend.set(ALL, &serde_json::to_string(vault)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A keychain in memory that counts what is read.
    #[derive(Default)]
    struct Fake {
        items: RefCell<BTreeMap<String, String>>,
        reads: RefCell<Vec<String>>,
        refuse: RefCell<bool>,
    }

    impl Backend for &Fake {
        fn get(&self, account: &str) -> anyhow::Result<Option<String>> {
            self.reads.borrow_mut().push(account.to_string());
            if *self.refuse.borrow() {
                anyhow::bail!("the user declined");
            }
            Ok(self.items.borrow().get(account).cloned())
        }
        fn set(&self, account: &str, value: &str) -> anyhow::Result<()> {
            self.items.borrow_mut().insert(account.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&self, account: &str) -> anyhow::Result<()> {
            self.items.borrow_mut().remove(account);
            Ok(())
        }
    }

    #[test]
    fn one_item_is_read_once_per_launch() {
        let fake = Fake::default();
        let k = Keychain::new(&fake, true);
        k.set("a:password", Some("one")).unwrap();
        k.set("b:password", Some("two")).unwrap();
        assert_eq!(fake.items.borrow().keys().collect::<Vec<_>>(), vec![ALL], "no item of their own");

        // The next launch reads the one item, once, however many secrets it needs.
        fake.reads.borrow_mut().clear();
        let k = Keychain::new(&fake, true);
        for _ in 0..3 {
            assert_eq!(k.get("a:password").as_deref(), Some("one"));
            assert_eq!(k.get("b:password").as_deref(), Some("two"));
        }
        assert_eq!(*fake.reads.borrow(), vec![ALL]);

        // Changing and removing.
        k.set("a:password", Some("uno")).unwrap();
        k.set("b:password", None).unwrap();
        let k = Keychain::new(&fake, true);
        assert_eq!(k.get("a:password").as_deref(), Some("uno"));
        assert_eq!(k.get("b:password"), None);
    }

    #[test]
    fn secrets_of_earlier_versions_move_in_when_needed() {
        let fake = Fake::default();
        fake.items.borrow_mut().insert("a:password".into(), "old-a".into());
        fake.items.borrow_mut().insert("b:password".into(), "old-b".into());
        fake.items.borrow_mut().insert("c:password".into(), "old-c".into());

        let k = Keychain::new(&fake, true);
        assert_eq!(k.get("a:password").as_deref(), Some("old-a"));
        assert_eq!(k.get("b:password").as_deref(), Some("old-b"));
        // The next launch finds them in the one item and reads nothing else.
        fake.reads.borrow_mut().clear();
        let k = Keychain::new(&fake, true);
        assert_eq!(k.get("a:password").as_deref(), Some("old-a"));
        assert_eq!(k.get("b:password").as_deref(), Some("old-b"));
        assert_eq!(*fake.reads.borrow(), vec![ALL]);

        // A changed secret takes its old item with it, so the old value is not left behind; so does a removed
        // one, moved in or not.
        k.set("a:password", Some("new-a")).unwrap();
        k.set("c:password", None).unwrap();
        let items = fake.items.borrow();
        assert!(!items.contains_key("a:password") && !items.contains_key("c:password"));
        assert_eq!(items.get("b:password").map(String::as_str), Some("old-b"), "left until changed");
        drop(items);
        let k = Keychain::new(&fake, true);
        assert_eq!(k.get("a:password").as_deref(), Some("new-a"));
        assert_eq!(k.get("c:password"), None);
    }

    #[test]
    fn a_declined_read_is_asked_again_and_overwrites_nothing() {
        let fake = Fake::default();
        Keychain::new(&fake, true).set("a:password", Some("one")).unwrap();
        *fake.refuse.borrow_mut() = true;
        let k = Keychain::new(&fake, true);
        assert_eq!(k.get("a:password"), None);
        assert!(k.set("b:password", Some("two")).is_err());
        *fake.refuse.borrow_mut() = false;
        assert_eq!(k.get("a:password").as_deref(), Some("one"));
        k.set("b:password", Some("two")).unwrap();
        let k = Keychain::new(&fake, true);
        assert_eq!(k.get("a:password").as_deref(), Some("one"), "kept");
        assert_eq!(k.get("b:password").as_deref(), Some("two"));
    }

    #[test]
    fn an_item_each_is_read_once() {
        let fake = Fake::default();
        let k = Keychain::new(&fake, false);
        k.set("a:password", Some("one")).unwrap();
        assert!(fake.items.borrow().contains_key("a:password") && !fake.items.borrow().contains_key(ALL));
        let k = Keychain::new(&fake, false);
        fake.reads.borrow_mut().clear();
        assert_eq!(k.get("a:password").as_deref(), Some("one"));
        assert_eq!(k.get("a:password").as_deref(), Some("one"));
        assert_eq!(*fake.reads.borrow(), vec!["a:password"]);
        k.set("a:password", None).unwrap();
        assert_eq!(k.get("a:password"), None);
        assert!(fake.items.borrow().is_empty());
    }
}
