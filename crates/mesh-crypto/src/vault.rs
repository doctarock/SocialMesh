//! Secret files at rest (`identity.key`, `anonymous.key`, `link.key`,
//! `sites/*.key`): plain hex, or encrypted under a passphrase.
//!
//! A home folder is **locked** when it holds a `lock` file. That file keeps
//! the Argon2id parameters, a random salt, and a random **home key** wrapped
//! under the passphrase (stretched by Argon2id). The home key encrypts each
//! secret file with XChaCha20-Poly1305 (a fresh random nonce per write, and
//! the file's name as associated data, so files can't be swapped for one
//! another). Changing the passphrase rewraps the home key: one atomic write.
//!
//! Formats (SPEC.md §12.1):
//!
//! ```text
//! lock:         socialmesh-lock 1
//!               argon2id m=<KiB> t=<passes> p=<lanes>
//!               salt <hex 16 bytes>
//!               key <hex nonce 24> <hex wrapped home key 48>
//! secret file:  <hex 32 bytes>                                  (plain)
//!               locked1:<hex nonce 24>:<hex ciphertext 48>      (encrypted)
//! ```
//!
//! Reading accepts both forms whatever the state, so a lock or unlock cut
//! short (power loss) loses nothing: every file is rewritten in place with a
//! rename, and the next lock or unlock finishes the job.

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use std::fs;
use std::path::{Path, PathBuf};

const LOCK_FILE: &str = "lock";
const LOCK_HEADER: &str = "socialmesh-lock 1";
const LOCKED_PREFIX: &str = "locked1:";
const WRAP_AD: &[u8] = b"socialmesh home key";

/// Argon2id cost for new locks: 64 MiB, 3 passes. About a second on a
/// phone, once per start; costly to guess at scale.
const DEFAULT_M_KIB: u32 = 64 * 1024;
const DEFAULT_T: u32 = 3;
const DEFAULT_P: u32 = 1;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VaultError {
    #[error("this home is locked: a passphrase is needed")]
    NeedsPassphrase,
    #[error("wrong passphrase")]
    WrongPassphrase,
    #[error("a passphrase must be at least {0} characters")]
    TooShort(usize),
    #[error("{0} is locked, but no passphrase was given")]
    FileLocked(String),
    #[error("{0} doesn't decrypt with this passphrase (damaged, or from another home)")]
    Damaged(String),
    #[error("{0} is not a secret file (expected 64 hex digits)")]
    Malformed(String),
    #[error("the lock file is damaged: {0}")]
    BadLock(String),
    #[error("{0}")]
    Io(String),
}

fn io(e: std::io::Error, path: &Path) -> VaultError {
    VaultError::Io(format!("{}: {e}", path.display()))
}

/// Shortest passphrase accepted for a new lock.
pub const MIN_PASSPHRASE: usize = 8;

/// The secrets of one home folder, unlocked (or never locked).
pub struct Vault {
    home: PathBuf,
    key: Option<[u8; 32]>,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vault").field("home", &self.home).field("locked", &self.key.is_some()).finish()
    }
}

struct Lock {
    m: u32,
    t: u32,
    p: u32,
    salt: [u8; 16],
    wrap_nonce: [u8; 24],
    wrapped: Vec<u8>,
}

impl Lock {
    fn parse(text: &str) -> Result<Lock, VaultError> {
        let bad = |w: &str| VaultError::BadLock(w.to_string());
        let mut lines = text.lines();
        if lines.next() != Some(LOCK_HEADER) {
            return Err(bad("unknown version"));
        }
        let kdf = lines.next().ok_or_else(|| bad("no parameters"))?;
        let mut parts = kdf.split(' ');
        if parts.next() != Some("argon2id") {
            return Err(bad("unknown key derivation"));
        }
        let (mut m, mut t, mut p) = (0, 0, 0);
        for kv in parts {
            let (k, v) = kv.split_once('=').ok_or_else(|| bad("parameters"))?;
            let v: u32 = v.parse().map_err(|_| bad("parameters"))?;
            match k {
                "m" => m = v,
                "t" => t = v,
                "p" => p = v,
                _ => return Err(bad("parameters")),
            }
        }
        // Refuse settings that would take forever (or nothing at all).
        if !(8 * 1024..=1024 * 1024).contains(&m) || !(1..=20).contains(&t) || !(1..=8).contains(&p) {
            return Err(bad("parameters out of range"));
        }
        let salt_hex = lines.next().and_then(|l| l.strip_prefix("salt ")).ok_or_else(|| bad("no salt"))?;
        let salt: [u8; 16] = hex::decode(salt_hex).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| bad("salt"))?;
        let wrap = lines.next().and_then(|l| l.strip_prefix("key ")).ok_or_else(|| bad("no key"))?;
        let (n, c) = wrap.split_once(' ').ok_or_else(|| bad("key"))?;
        let wrap_nonce: [u8; 24] = hex::decode(n).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| bad("key"))?;
        let wrapped = hex::decode(c).map_err(|_| bad("key"))?;
        Ok(Lock { m, t, p, salt, wrap_nonce, wrapped })
    }

    fn encode(&self) -> String {
        format!(
            "{LOCK_HEADER}\nargon2id m={} t={} p={}\nsalt {}\nkey {} {}\n",
            self.m,
            self.t,
            self.p,
            hex::encode(self.salt),
            hex::encode(self.wrap_nonce),
            hex::encode(&self.wrapped)
        )
    }

    fn derive(&self, passphrase: &str) -> Result<[u8; 32], VaultError> {
        let params = Params::new(self.m, self.t, self.p, Some(32)).map_err(|e| VaultError::BadLock(e.to_string()))?;
        let mut key = [0u8; 32];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), &self.salt, &mut key)
            .map_err(|e| VaultError::BadLock(e.to_string()))?;
        Ok(key)
    }

    /// A lock wrapping `home_key` under `passphrase` (fresh salt and nonce).
    fn new(passphrase: &str, home_key: &[u8; 32]) -> Result<Lock, VaultError> {
        let mut lock = Lock {
            m: DEFAULT_M_KIB,
            t: DEFAULT_T,
            p: DEFAULT_P,
            salt: crate::random_bytes(),
            wrap_nonce: crate::random_bytes(),
            wrapped: Vec::new(),
        };
        let wrap_key = lock.derive(passphrase)?;
        lock.wrapped = seal(&wrap_key, &lock.wrap_nonce, home_key, WRAP_AD);
        Ok(lock)
    }

    /// The home key, if `passphrase` is the right one.
    fn unwrap(&self, passphrase: &str) -> Result<[u8; 32], VaultError> {
        let wrap_key = self.derive(passphrase)?;
        open(&wrap_key, &self.wrap_nonce, &self.wrapped, WRAP_AD)
            .and_then(|k| k.try_into().ok())
            .ok_or(VaultError::WrongPassphrase)
    }
}

fn seal(key: &[u8; 32], nonce: &[u8; 24], plain: &[u8], ad: &[u8]) -> Vec<u8> {
    XChaCha20Poly1305::new(key.into())
        .encrypt(XNonce::from_slice(nonce), Payload { msg: plain, aad: ad })
        .expect("encryption of a short buffer cannot fail")
}

fn open(key: &[u8; 32], nonce: &[u8; 24], sealed: &[u8], ad: &[u8]) -> Option<Vec<u8>> {
    XChaCha20Poly1305::new(key.into()).decrypt(XNonce::from_slice(nonce), Payload { msg: sealed, aad: ad }).ok()
}

/// Associated data for a secret file: its path inside the home, with `/`.
fn file_ad(home: &Path, path: &Path) -> Vec<u8> {
    let rel = path.strip_prefix(home).unwrap_or(path);
    let rel: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    format!("socialmesh secret file {}", rel.join("/")).into_bytes()
}

/// Write `contents` to `path` by way of a temporary file and a rename, so
/// the file is never half-written; owner-only on Unix.
fn write_atomic(path: &Path, contents: &str) -> Result<(), VaultError> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, contents).map_err(|e| io(e, &tmp))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| io(e, &tmp))?;
    }
    fs::rename(&tmp, path).map_err(|e| io(e, path))
}

impl Vault {
    /// Whether `home` is locked (has a passphrase).
    pub fn is_locked(home: &Path) -> bool {
        home.join(LOCK_FILE).exists()
    }

    /// Open a home's secrets. An unlocked home needs no passphrase (one
    /// given is ignored); a locked one needs the right one.
    pub fn open(home: &Path, passphrase: Option<&str>) -> Result<Vault, VaultError> {
        let lock_path = home.join(LOCK_FILE);
        if !lock_path.exists() {
            return Ok(Vault { home: home.to_path_buf(), key: None });
        }
        let lock = Lock::parse(&fs::read_to_string(&lock_path).map_err(|e| io(e, &lock_path))?)?;
        let passphrase = passphrase.ok_or(VaultError::NeedsPassphrase)?;
        Ok(Vault { home: home.to_path_buf(), key: Some(lock.unwrap(passphrase)?) })
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Whether secrets written through this vault are encrypted.
    pub fn locked(&self) -> bool {
        self.key.is_some()
    }

    /// Read a 32-byte secret, plain or encrypted.
    pub fn read(&self, path: &Path) -> Result<[u8; 32], VaultError> {
        let text = fs::read_to_string(path).map_err(|e| io(e, path))?;
        let text = text.trim();
        let name = || path.display().to_string();
        if let Some(rest) = text.strip_prefix(LOCKED_PREFIX) {
            let key = self.key.as_ref().ok_or_else(|| VaultError::FileLocked(name()))?;
            let (n, c) = rest.split_once(':').ok_or_else(|| VaultError::Malformed(name()))?;
            let nonce: [u8; 24] =
                hex::decode(n).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| VaultError::Malformed(name()))?;
            let sealed = hex::decode(c).map_err(|_| VaultError::Malformed(name()))?;
            let plain = open(key, &nonce, &sealed, &file_ad(&self.home, path)).ok_or_else(|| VaultError::Damaged(name()))?;
            return plain.try_into().map_err(|_| VaultError::Malformed(name()));
        }
        hex::decode(text).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| VaultError::Malformed(name()))
    }

    /// Write a 32-byte secret: encrypted if the home is locked.
    pub fn write(&self, path: &Path, secret: &[u8; 32]) -> Result<(), VaultError> {
        let text = match &self.key {
            Some(key) => {
                let nonce: [u8; 24] = crate::random_bytes();
                let sealed = seal(key, &nonce, secret, &file_ad(&self.home, path));
                format!("{LOCKED_PREFIX}{}:{}", hex::encode(nonce), hex::encode(sealed))
            }
            None => hex::encode(secret),
        };
        write_atomic(path, &text)
    }

    /// Read the secret at `path`, creating a random one first if missing.
    pub fn read_or_create(&self, path: &Path) -> Result<[u8; 32], VaultError> {
        if !path.exists() {
            self.write(path, &crate::random_bytes())?;
        }
        self.read(path)
    }

    /// The secret files of this home: the three well-known ones that exist,
    /// and every `sites/*.key` and `community-keys/*.key`.
    pub fn secret_files(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = ["identity.key", "anonymous.key", "link.key"]
            .iter()
            .map(|f| self.home.join(f))
            .filter(|p| p.exists())
            .collect();
        for folder in ["sites", "community-keys"] {
            if let Ok(dir) = fs::read_dir(self.home.join(folder)) {
                let mut keys: Vec<PathBuf> =
                    dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "key")).collect();
                keys.sort();
                out.extend(keys);
            }
        }
        out
    }

    /// Set (or change) the passphrase. Setting one makes a random home key
    /// and encrypts every secret file under it; changing it only rewraps
    /// the same home key, so an interrupted change leaves the old
    /// passphrase or the new one working, never a mix. (Files are still
    /// rewritten, to finish any lock that was cut short.) Returns the vault
    /// for the new passphrase.
    pub fn set_passphrase(&self, passphrase: &str) -> Result<Vault, VaultError> {
        if passphrase.chars().count() < MIN_PASSPHRASE {
            return Err(VaultError::TooShort(MIN_PASSPHRASE));
        }
        // Read everything first: nothing is changed unless all of it is readable.
        let files = self.secret_files();
        let secrets = files.iter().map(|f| self.read(f)).collect::<Result<Vec<_>, _>>()?;
        let key = self.key.unwrap_or_else(crate::random_bytes);
        write_atomic(&self.home.join(LOCK_FILE), &Lock::new(passphrase, &key)?.encode())?;
        let next = Vault { home: self.home.clone(), key: Some(key) };
        for (f, s) in files.iter().zip(&secrets) {
            next.write(f, s)?;
        }
        Ok(next)
    }

    /// Remove the passphrase: every secret file is rewritten plain.
    pub fn remove_passphrase(&self) -> Result<Vault, VaultError> {
        let files = self.secret_files();
        let secrets = files.iter().map(|f| self.read(f)).collect::<Result<Vec<_>, _>>()?;
        let next = Vault { home: self.home.clone(), key: None };
        for (f, s) in files.iter().zip(&secrets) {
            next.write(f, s)?;
        }
        let lock = self.home.join(LOCK_FILE);
        if lock.exists() {
            fs::remove_file(&lock).map_err(|e| io(e, &lock))?;
        }
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path(), None).unwrap();
        fs::create_dir_all(dir.path().join("sites")).unwrap();
        fs::create_dir_all(dir.path().join("community-keys")).unwrap();
        (dir, v)
    }

    #[test]
    fn lock_change_and_unlock_keep_every_secret() {
        let (dir, plain) = home();
        let h = dir.path();
        let id = [1u8; 32];
        let site = [2u8; 32];
        plain.write(&h.join("identity.key"), &id).unwrap();
        plain.write(&h.join("sites/pamphlet.key"), &site).unwrap();
        plain.write(&h.join("community-keys/water.key"), &site).unwrap();
        // Plain files are the old format: 64 hex digits.
        assert_eq!(fs::read_to_string(h.join("identity.key")).unwrap(), hex::encode(id));

        assert_eq!(plain.set_passphrase("short").unwrap_err(), VaultError::TooShort(MIN_PASSPHRASE));
        plain.set_passphrase("correct horse").unwrap();
        assert!(Vault::is_locked(h));
        let on_disk = fs::read_to_string(h.join("identity.key")).unwrap();
        assert!(on_disk.starts_with(LOCKED_PREFIX) && !on_disk.contains(&hex::encode(id)), "{on_disk}");

        assert_eq!(Vault::open(h, None).unwrap_err(), VaultError::NeedsPassphrase);
        assert_eq!(Vault::open(h, Some("wrong horse")).unwrap_err(), VaultError::WrongPassphrase);
        let v = Vault::open(h, Some("correct horse")).unwrap();
        assert_eq!(v.read(&h.join("identity.key")).unwrap(), id);
        assert_eq!(v.read(&h.join("sites/pamphlet.key")).unwrap(), site);
        assert_eq!(v.read(&h.join("community-keys/water.key")).unwrap(), site);
        assert!(fs::read_to_string(h.join("community-keys/water.key")).unwrap().starts_with("locked1:"));
        // New secrets are written locked too.
        let anon = v.read_or_create(&h.join("anonymous.key")).unwrap();
        assert!(fs::read_to_string(h.join("anonymous.key")).unwrap().starts_with(LOCKED_PREFIX));

        let v = v.set_passphrase("battery staple").unwrap();
        assert_eq!(Vault::open(h, Some("correct horse")).unwrap_err(), VaultError::WrongPassphrase);
        assert_eq!(Vault::open(h, Some("battery staple")).unwrap().read(&h.join("anonymous.key")).unwrap(), anon);

        v.remove_passphrase().unwrap();
        assert!(!Vault::is_locked(h));
        assert_eq!(fs::read_to_string(h.join("identity.key")).unwrap(), hex::encode(id));
        assert_eq!(Vault::open(h, None).unwrap().read(&h.join("sites/pamphlet.key")).unwrap(), site);
    }

    #[test]
    fn locked_files_cannot_be_swapped_or_read_without_the_key() {
        let (dir, plain) = home();
        let h = dir.path();
        plain.write(&h.join("identity.key"), &[1; 32]).unwrap();
        plain.write(&h.join("anonymous.key"), &[2; 32]).unwrap();
        let v = plain.set_passphrase("correct horse").unwrap();
        // Swap the two encrypted files: each is bound to its own name.
        let a = fs::read_to_string(h.join("identity.key")).unwrap();
        let b = fs::read_to_string(h.join("anonymous.key")).unwrap();
        fs::write(h.join("identity.key"), &b).unwrap();
        fs::write(h.join("anonymous.key"), &a).unwrap();
        assert!(matches!(v.read(&h.join("identity.key")), Err(VaultError::Damaged(_))));
        // An unlocked vault can't read an encrypted file.
        let none = Vault { home: h.to_path_buf(), key: None };
        assert!(matches!(none.read(&h.join("anonymous.key")), Err(VaultError::FileLocked(_))));
    }

    #[test]
    fn a_lock_cut_short_loses_nothing() {
        let (dir, plain) = home();
        let h = dir.path();
        plain.write(&h.join("identity.key"), &[1; 32]).unwrap();
        plain.write(&h.join("link.key"), &[3; 32]).unwrap();
        let v = plain.set_passphrase("correct horse").unwrap();
        // As if power failed mid-lock: one file still plain.
        fs::write(h.join("link.key"), hex::encode([3u8; 32])).unwrap();
        let v2 = Vault::open(h, Some("correct horse")).unwrap();
        assert_eq!(v2.read(&h.join("link.key")).unwrap(), [3; 32]);
        // Locking again finishes the job.
        v.set_passphrase("correct horse").unwrap();
        assert!(fs::read_to_string(h.join("link.key")).unwrap().starts_with(LOCKED_PREFIX));
    }

    #[test]
    fn a_change_cut_short_leaves_one_passphrase_that_works() {
        let (dir, plain) = home();
        let h = dir.path();
        plain.write(&h.join("identity.key"), &[1; 32]).unwrap();
        plain.write(&h.join("anonymous.key"), &[2; 32]).unwrap();
        let v = plain.set_passphrase("correct horse").unwrap();
        let identity_before = fs::read_to_string(h.join("identity.key")).unwrap();
        // A change only rewraps the home key: as if power failed right after
        // the new lock file landed, with no secret file rewritten yet.
        let key = v.key.unwrap();
        write_atomic(&h.join(LOCK_FILE), &Lock::new("battery staple", &key).unwrap().encode()).unwrap();
        fs::write(h.join("identity.key"), &identity_before).unwrap();
        let v2 = Vault::open(h, Some("battery staple")).unwrap();
        assert_eq!(v2.read(&h.join("identity.key")).unwrap(), [1; 32]);
        assert_eq!(v2.read(&h.join("anonymous.key")).unwrap(), [2; 32]);
    }
}
