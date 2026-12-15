use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use snapshotty_core::SnapshottyPaths;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const VAULT_MAGIC: &[u8; 8] = b"SNPV1\0\0\0";
const VAULT_AAD: &[u8] = b"snapshotty-vault-v1";
const NONCE_LEN: usize = 12;

const SECRET_SERVICE_BUS: &str = "org.freedesktop.secrets";
const SECRET_SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SECRET_SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
const SECRET_COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";
const SECRET_ITEM_IFACE: &str = "org.freedesktop.Secret.Item";
const SECRET_SESSION_IFACE: &str = "org.freedesktop.Secret.Session";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretBackend {
    SecretService,
    EncryptedVault,
}

impl SecretBackend {
    /// Where secrets live, in words for Settings.
    pub fn label(self) -> &'static str {
        match self {
            Self::SecretService => "the desktop keyring",
            Self::EncryptedVault => "this computer's encrypted vault file",
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct VaultPayload {
    #[serde(default)]
    services: BTreeMap<String, BTreeMap<String, String>>,
}

/// Cross-session secret store backed by Linux Secret Service (`org.freedesktop.secrets` over
/// D-Bus) when an unlocked session keyring is available, with automatic transparent fallback
/// to an AES-256-GCM encrypted vault file (`0600`) at `<data_dir>/.vault.enc`.
///
/// The vault key is derived from `/etc/machine-id` and the user id, both readable by any process of
/// that user. The vault therefore protects a copy of the file that leaves this machine (a backup, a
/// synced folder), not a process already running as the user. The keyring is the real protection,
/// so secrets found in the vault are moved there as soon as it is available.
pub struct SecretStore {
    vault_path: PathBuf,
    prefer_secret_service: bool,
    vault_lock: Mutex<()>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore")
            .field("vault_path", &self.vault_path)
            .field("prefer_secret_service", &self.prefer_secret_service)
            .finish()
    }
}

impl SecretStore {
    /// Creates a `SecretStore` using `org.freedesktop.secrets` when available on the D-Bus
    /// session, falling back transparently to `paths.data_dir.join(".vault.enc")`.
    pub fn new(paths: &SnapshottyPaths) -> Self {
        let vault_path = paths.data_dir.join(".vault.enc");
        let prefer_secret_service = Self::probe_secret_service();
        Self {
            vault_path,
            prefer_secret_service,
            vault_lock: Mutex::new(()),
        }
    }

    /// Creates a `SecretStore` pinned directly to the encrypted vault file fallback.
    pub fn new_vault_only(paths: &SnapshottyPaths) -> Self {
        Self {
            vault_path: paths.data_dir.join(".vault.enc"),
            prefer_secret_service: false,
            vault_lock: Mutex::new(()),
        }
    }

    pub fn vault_path(&self) -> &Path {
        &self.vault_path
    }

    pub fn active_backend(&self) -> SecretBackend {
        if self.prefer_secret_service && Self::probe_secret_service() {
            SecretBackend::SecretService
        } else {
            SecretBackend::EncryptedVault
        }
    }

    pub fn get(&self, service: &str, key: &str) -> Result<Option<String>> {
        if self.prefer_secret_service
            && let Ok(val) = Self::dbus_get(service, key)
        {
            if val.is_some() {
                return Ok(val);
            }
            // Also check vault in case the entry was previously written during a headless run, and
            // move it into the keyring now that one is available.
            if let Ok(Some(vault_val)) = self.vault_get(service, key) {
                if Self::dbus_set(service, key, &vault_val).is_ok() {
                    let _ = self.vault_delete(service, key);
                }
                return Ok(Some(vault_val));
            }
            return Ok(None);
        }
        self.vault_get(service, key)
    }

    pub fn set(&self, service: &str, key: &str, value: &str) -> Result<()> {
        if self.prefer_secret_service && Self::dbus_set(service, key, value).is_ok() {
            return Ok(());
        }
        self.vault_set(service, key, value)
    }

    pub fn delete(&self, service: &str, key: &str) -> Result<()> {
        if self.prefer_secret_service {
            let _ = Self::dbus_delete(service, key);
        }
        self.vault_delete(service, key)
    }

    pub fn list_keys(&self, service: &str) -> Result<Vec<String>> {
        let mut keys = std::collections::BTreeSet::new();
        if self.prefer_secret_service
            && let Ok(dbus_keys) = Self::dbus_list_keys(service)
        {
            keys.extend(dbus_keys);
        }
        for k in self.vault_list_keys(service)? {
            keys.insert(k);
        }
        Ok(keys.into_iter().collect())
    }

    // -------------------------------------------------------------------------
    // Linux Secret Service (org.freedesktop.secrets over zbus)
    // -------------------------------------------------------------------------

    fn probe_secret_service() -> bool {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return false;
        }
        Self::with_dbus_session(|conn, collection, _session| {
            let col_proxy = zbus::blocking::Proxy::new(
                conn,
                SECRET_SERVICE_BUS,
                collection.as_str(),
                SECRET_COLLECTION_IFACE,
            )?;
            let locked: bool = col_proxy.get_property("Locked")?;
            if locked {
                return Err(anyhow!("Secret Service collection is locked"));
            }
            Ok(())
        })
        .is_ok()
    }

    fn with_dbus_session<T, F>(op: F) -> Result<T>
    where
        F: FnOnce(&zbus::blocking::Connection, &OwnedObjectPath, &OwnedObjectPath) -> Result<T>,
    {
        let conn =
            zbus::blocking::Connection::session().context("Failed to connect to session D-Bus")?;
        let service_proxy = zbus::blocking::Proxy::new(
            &conn,
            SECRET_SERVICE_BUS,
            SECRET_SERVICE_PATH,
            SECRET_SERVICE_IFACE,
        )?;

        let (_, session_path): (OwnedValue, OwnedObjectPath) =
            service_proxy.call("OpenSession", &("plain", Value::from("")))?;

        let result = (|| {
            let default_collection: OwnedObjectPath =
                service_proxy.call("ReadAlias", &("default",))?;
            if default_collection.as_str() == "/" {
                return Err(anyhow!("No default Secret Service collection"));
            }

            let col_proxy = zbus::blocking::Proxy::new(
                &conn,
                SECRET_SERVICE_BUS,
                default_collection.as_str(),
                SECRET_COLLECTION_IFACE,
            )?;
            let locked: bool = col_proxy.get_property("Locked")?;
            if locked {
                let (unlocked, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) =
                    service_proxy.call("Unlock", &(vec![default_collection.clone()],))?;
                if unlocked.is_empty() || prompt.as_str() != "/" {
                    return Err(anyhow!(
                        "Default Secret Service collection requires interactive unlock"
                    ));
                }
            }

            op(&conn, &default_collection, &session_path)
        })();

        let _ = zbus::blocking::Proxy::new(
            &conn,
            SECRET_SERVICE_BUS,
            session_path.as_str(),
            SECRET_SESSION_IFACE,
        )
        .and_then(|p| p.call::<_, _, ()>("Close", &()));

        result
    }

    fn item_attributes<'a>(
        service: &'a str,
        key: Option<&'a str>,
    ) -> std::collections::HashMap<&'static str, &'a str> {
        let mut attrs = std::collections::HashMap::new();
        attrs.insert("application", "snapshotty");
        attrs.insert("service", service);
        if let Some(k) = key {
            attrs.insert("account", k);
        }
        attrs
    }

    fn dbus_get(service: &str, key: &str) -> Result<Option<String>> {
        Self::with_dbus_session(|conn, collection, session| {
            let col_proxy = zbus::blocking::Proxy::new(
                conn,
                SECRET_SERVICE_BUS,
                collection.as_str(),
                SECRET_COLLECTION_IFACE,
            )?;
            let attrs = Self::item_attributes(service, Some(key));
            let items: Vec<OwnedObjectPath> = col_proxy.call("SearchItems", &(attrs,))?;
            let Some(item_path) = items.first() else {
                return Ok(None);
            };
            let item_proxy = zbus::blocking::Proxy::new(
                conn,
                SECRET_SERVICE_BUS,
                item_path.as_str(),
                SECRET_ITEM_IFACE,
            )?;
            let locked: bool = item_proxy.get_property("Locked")?;
            if locked {
                return Err(anyhow!("Secret Service item is locked"));
            }
            let (_sess, _params, secret_bytes, _content_type): (
                OwnedObjectPath,
                Vec<u8>,
                Vec<u8>,
                String,
            ) = item_proxy.call("GetSecret", &(session,))?;
            let value = String::from_utf8(secret_bytes)
                .context("Secret Service value is not valid UTF-8")?;
            Ok(Some(value))
        })
    }

    fn dbus_set(service: &str, key: &str, value: &str) -> Result<()> {
        Self::with_dbus_session(|conn, collection, session| {
            let col_proxy = zbus::blocking::Proxy::new(
                conn,
                SECRET_SERVICE_BUS,
                collection.as_str(),
                SECRET_COLLECTION_IFACE,
            )?;
            let label = format!("Snapshotty: {service}/{key}");
            let attrs = Self::item_attributes(service, Some(key));
            let mut props: std::collections::HashMap<&str, Value<'_>> =
                std::collections::HashMap::new();
            props.insert("org.freedesktop.Secret.Item.Label", Value::from(label));
            props.insert("org.freedesktop.Secret.Item.Attributes", Value::from(attrs));

            let secret = (
                session.clone(),
                Vec::<u8>::new(),
                value.as_bytes().to_vec(),
                "text/plain; charset=utf-8",
            );

            let (item_path, prompt): (OwnedObjectPath, OwnedObjectPath) =
                col_proxy.call("CreateItem", &(props, secret, true))?;
            if item_path.as_str() == "/" || prompt.as_str() != "/" {
                return Err(anyhow!(
                    "Secret Service CreateItem required interactive prompt"
                ));
            }
            Ok(())
        })
    }

    fn dbus_delete(service: &str, key: &str) -> Result<()> {
        Self::with_dbus_session(|conn, collection, _session| {
            let col_proxy = zbus::blocking::Proxy::new(
                conn,
                SECRET_SERVICE_BUS,
                collection.as_str(),
                SECRET_COLLECTION_IFACE,
            )?;
            let attrs = Self::item_attributes(service, Some(key));
            let items: Vec<OwnedObjectPath> = col_proxy.call("SearchItems", &(attrs,))?;
            for item_path in items {
                let item_proxy = zbus::blocking::Proxy::new(
                    conn,
                    SECRET_SERVICE_BUS,
                    item_path.as_str(),
                    SECRET_ITEM_IFACE,
                )?;
                let _prompt: OwnedObjectPath = item_proxy.call("Delete", &())?;
            }
            Ok(())
        })
    }

    fn dbus_list_keys(service: &str) -> Result<Vec<String>> {
        Self::with_dbus_session(|conn, collection, _session| {
            let col_proxy = zbus::blocking::Proxy::new(
                conn,
                SECRET_SERVICE_BUS,
                collection.as_str(),
                SECRET_COLLECTION_IFACE,
            )?;
            let attrs = Self::item_attributes(service, None);
            let items: Vec<OwnedObjectPath> = col_proxy.call("SearchItems", &(attrs,))?;
            let mut keys = std::collections::BTreeSet::new();
            for item_path in items {
                let item_proxy = zbus::blocking::Proxy::new(
                    conn,
                    SECRET_SERVICE_BUS,
                    item_path.as_str(),
                    SECRET_ITEM_IFACE,
                )?;
                if let Ok(item_attrs) = item_proxy
                    .get_property::<std::collections::HashMap<String, String>>("Attributes")
                    && let Some(account) = item_attrs.get("account")
                {
                    keys.insert(account.clone());
                }
            }
            Ok(keys.into_iter().collect())
        })
    }

    // -------------------------------------------------------------------------
    // Encrypted Vault Fallback (AES-256-GCM at .vault.enc, 0600 permissions)
    // -------------------------------------------------------------------------

    fn derive_machine_key() -> [u8; 32] {
        let machine_id = fs::read_to_string("/etc/machine-id")
            .or_else(|_| fs::read_to_string("/var/lib/dbus/machine-id"))
            .unwrap_or_else(|_| "snapshotty-fallback-machine-id".to_string());
        let uid = Self::current_uid_string();

        let mut hasher = Sha256::new();
        hasher.update(b"snapshotty-vault-key-v1:");
        hasher.update(machine_id.trim().as_bytes());
        hasher.update(b":");
        hasher.update(uid.as_bytes());
        let digest = hasher.finalize();
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        key
    }

    fn current_uid_string() -> String {
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Uid:")
                    && let Some(uid) = rest.split_whitespace().next()
                {
                    return uid.to_string();
                }
            }
        }
        std::env::var("USER").unwrap_or_else(|_| "unknown".to_string())
    }

    fn read_vault_unlocked(&self) -> Result<VaultPayload> {
        if !self.vault_path.exists() {
            return Ok(VaultPayload::default());
        }
        let bytes = fs::read(&self.vault_path)
            .with_context(|| format!("Failed to read vault file {}", self.vault_path.display()))?;
        if bytes.is_empty() {
            return Ok(VaultPayload::default());
        }
        if bytes.len() < VAULT_MAGIC.len() + NONCE_LEN + 16 {
            return Err(anyhow!("Vault file is truncated or corrupted"));
        }
        if &bytes[..VAULT_MAGIC.len()] != VAULT_MAGIC {
            return Err(anyhow!("Invalid vault header"));
        }
        let nonce_start = VAULT_MAGIC.len();
        let nonce_end = nonce_start + NONCE_LEN;
        let nonce = Nonce::from_slice(&bytes[nonce_start..nonce_end]);
        let ciphertext = &bytes[nonce_end..];

        let key = Self::derive_machine_key();
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| anyhow!("Failed to initialize vault cipher: {e}"))?;
        let plaintext = cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: VAULT_AAD,
                },
            )
            .map_err(|_| anyhow!("Failed to decrypt vault (tampered or wrong machine key)"))?;

        let payload: VaultPayload =
            serde_json::from_slice(&plaintext).context("Failed to decode vault payload")?;
        Ok(payload)
    }

    fn write_vault_unlocked(&self, payload: &VaultPayload) -> Result<()> {
        let parent = self
            .vault_path
            .parent()
            .ok_or_else(|| anyhow!("Vault path has no parent"))?;
        fs::create_dir_all(parent)?;

        let plaintext = serde_json::to_vec(payload)?;
        let key = Self::derive_machine_key();
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| anyhow!("Failed to initialize vault cipher: {e}"))?;

        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: &plaintext,
                    aad: VAULT_AAD,
                },
            )
            .map_err(|e| anyhow!("Failed to encrypt vault: {e}"))?;

        let mut encoded = Vec::with_capacity(VAULT_MAGIC.len() + NONCE_LEN + ciphertext.len());
        encoded.extend_from_slice(VAULT_MAGIC);
        encoded.extend_from_slice(&nonce_bytes);
        encoded.extend_from_slice(&ciphertext);

        let tmp_path = parent.join(format!(".vault.enc.tmp.{}", uuid::Uuid::new_v4()));
        {
            #[cfg(unix)]
            let mut file = {
                use std::os::unix::fs::OpenOptionsExt;
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp_path)?
            };
            #[cfg(not(unix))]
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;

            file.write_all(&encoded)?;
            file.sync_all()?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }

        fs::rename(&tmp_path, &self.vault_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.vault_path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    fn vault_get(&self, service: &str, key: &str) -> Result<Option<String>> {
        let _guard = self
            .vault_lock
            .lock()
            .map_err(|_| anyhow!("SecretStore vault lock poisoned"))?;
        let payload = self.read_vault_unlocked()?;
        Ok(payload
            .services
            .get(service)
            .and_then(|map| map.get(key))
            .cloned())
    }

    fn vault_set(&self, service: &str, key: &str, value: &str) -> Result<()> {
        let _guard = self
            .vault_lock
            .lock()
            .map_err(|_| anyhow!("SecretStore vault lock poisoned"))?;
        let mut payload = self.read_vault_unlocked()?;
        payload
            .services
            .entry(service.to_string())
            .or_default()
            .insert(key.to_string(), value.to_string());
        self.write_vault_unlocked(&payload)
    }

    fn vault_delete(&self, service: &str, key: &str) -> Result<()> {
        let _guard = self
            .vault_lock
            .lock()
            .map_err(|_| anyhow!("SecretStore vault lock poisoned"))?;
        if !self.vault_path.exists() {
            return Ok(());
        }
        let mut payload = self.read_vault_unlocked()?;
        if let Some(entries) = payload.services.get_mut(service) {
            entries.remove(key);
            if entries.is_empty() {
                payload.services.remove(service);
            }
        }
        self.write_vault_unlocked(&payload)
    }

    fn vault_list_keys(&self, service: &str) -> Result<Vec<String>> {
        let _guard = self
            .vault_lock
            .lock()
            .map_err(|_| anyhow!("SecretStore vault lock poisoned"))?;
        let payload = self.read_vault_unlocked()?;
        Ok(payload
            .services
            .get(service)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(dir: &Path) -> SnapshottyPaths {
        SnapshottyPaths::from_roots(dir.join("config"), dir.join("data"), dir.join("state"))
    }

    #[test]
    fn vault_fallback_round_trip_permissions_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store = SecretStore::new_vault_only(&paths);

        assert_eq!(store.get("snapshotty.cloud", "access_key").unwrap(), None);
        assert!(store.list_keys("snapshotty.cloud").unwrap().is_empty());

        store
            .set("snapshotty.cloud", "access_key", "ak_live_123")
            .unwrap();
        store
            .set("snapshotty.cloud", "secret_key", "sk_live_456")
            .unwrap();
        store
            .set("snapshotty.ocr", "endpoint-1", "ocr_tok_789")
            .unwrap();

        assert_eq!(
            store
                .get("snapshotty.cloud", "access_key")
                .unwrap()
                .as_deref(),
            Some("ak_live_123")
        );
        assert_eq!(
            store.list_keys("snapshotty.cloud").unwrap(),
            vec!["access_key".to_string(), "secret_key".to_string()]
        );
        assert_eq!(
            store.list_keys("snapshotty.ocr").unwrap(),
            vec!["endpoint-1".to_string()]
        );

        // Verify 0600 permissions on .vault.enc
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.vault_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Verify file contents are actually encrypted (no plaintext secret leakage)
        let raw = fs::read(store.vault_path()).unwrap();
        assert!(raw.starts_with(VAULT_MAGIC));
        assert!(!String::from_utf8_lossy(&raw).contains("ak_live_123"));

        // Overwrite existing key
        store
            .set("snapshotty.cloud", "access_key", "ak_live_updated")
            .unwrap();
        assert_eq!(
            store
                .get("snapshotty.cloud", "access_key")
                .unwrap()
                .as_deref(),
            Some("ak_live_updated")
        );

        // Delete key
        store.delete("snapshotty.cloud", "access_key").unwrap();
        assert_eq!(store.get("snapshotty.cloud", "access_key").unwrap(), None);
        assert_eq!(
            store.list_keys("snapshotty.cloud").unwrap(),
            vec!["secret_key".to_string()]
        );
    }

    #[test]
    fn tampered_vault_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store = SecretStore::new_vault_only(&paths);
        store.set("svc", "k", "secret").unwrap();

        let mut raw = fs::read(store.vault_path()).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        fs::write(store.vault_path(), &raw).unwrap();

        assert!(store.get("svc", "k").is_err());
    }

    #[test]
    fn new_store_works_even_without_dbus() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        // Even if D-Bus is present or absent, SecretStore::new must succeed and round-trip.
        let store = SecretStore::new(&paths);
        let svc = format!("snapshotty-test-{}", uuid::Uuid::new_v4());
        store.set(&svc, "token", "abc123").unwrap();
        assert_eq!(store.get(&svc, "token").unwrap().as_deref(), Some("abc123"));
        assert_eq!(store.list_keys(&svc).unwrap(), vec!["token".to_string()]);
        store.delete(&svc, "token").unwrap();
        assert_eq!(store.get(&svc, "token").unwrap(), None);
    }
}
