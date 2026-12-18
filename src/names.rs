//! Scrambled names on MEGA. With scrambling on, a file or folder that BeeFile
//! puts on MEGA gets a sealed name there, `~bf~` and then base64: MEGA's web
//! site and apps show only that. BeeFile reads it back and shows the real
//! name, so browsing, paths, copies and the MCP tools all work with readable
//! names.
//!
//! The key comes from the encryption password saved in the keyring (the one
//! movies are sealed with), through scrypt, so the same password reads the
//! names on any computer. Once it has been used, the key itself is kept in
//! the keyring too: a later change of the saved password leaves it as it is,
//! and the names readable. Each name is sealed with AES-256-GCM and a random
//! nonce: equal names do not look equal, and a changed name is refused, not
//! misread. A name that does not open with the key is shown as stored.

use std::path::PathBuf;

use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};

/// What a scrambled name starts with. `~` and base64url keep it a valid name
/// everywhere MEGA syncs to.
pub const PREFIX: &str = "~bf~";

/// scrypt N = 2^17: derived once per run, a fraction of a second.
const WORK_FACTOR: u8 = 17;
/// Fixed, so the password alone gives the key on any computer.
const SALT: &[u8] = b"BeeFile MEGA names v1";

const NONCE: usize = 12;
const TAG: usize = 16;

pub struct NameKey {
    cipher: aes_gcm::Aes256Gcm,
}

impl NameKey {
    /// Slow on purpose (scrypt): call off the UI thread.
    pub fn derive(password: &str) -> Result<[u8; 32], String> {
        let params = scrypt::Params::new(WORK_FACTOR, 8, 1, 32).map_err(|err| err.to_string())?;
        let mut key = [0u8; 32];
        scrypt::scrypt(password.as_bytes(), SALT, &params, &mut key).map_err(|err| err.to_string())?;
        Ok(key)
    }

    pub fn new(key: &[u8; 32]) -> Self {
        use aes_gcm::KeyInit;
        Self {
            cipher: aes_gcm::Aes256Gcm::new(key.into()),
        }
    }

    /// The name to store on MEGA.
    pub fn seal(&self, name: &str) -> Result<String, String> {
        use aes_gcm::aead::{Aead, AeadCore, OsRng};
        let nonce = aes_gcm::Aes256Gcm::generate_nonce(&mut OsRng);
        let sealed = self
            .cipher
            .encrypt(&nonce, name.as_bytes())
            .map_err(|_| "Could not scramble the name".to_string())?;
        let mut bytes = nonce.to_vec();
        bytes.extend_from_slice(&sealed);
        Ok(format!("{PREFIX}{}", BASE64_URL_SAFE_NO_PAD.encode(bytes)))
    }

    /// The real name of a stored one, when it is scrambled and opens with
    /// this key.
    pub fn open(&self, stored: &str) -> Option<String> {
        use aes_gcm::aead::Aead;
        let bytes = BASE64_URL_SAFE_NO_PAD.decode(stored.strip_prefix(PREFIX)?).ok()?;
        if bytes.len() < NONCE + TAG {
            return None;
        }
        let (nonce, sealed) = bytes.split_at(NONCE);
        let plain = self
            .cipher
            .decrypt(aes_gcm::Nonce::from_slice(nonce), sealed)
            .ok()?;
        let name = String::from_utf8(plain).ok()?;
        // Never let a stored name turn into a path.
        (!name.is_empty() && name != "." && name != ".." && !name.contains('/')).then_some(name)
    }
}

pub fn is_scrambled(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

/// Longest real name that still fits a 255-byte file name once scrambled,
/// so MEGA's own apps can still download it.
pub const MAX_NAME: usize = (255 - PREFIX.len()) * 3 / 4 - NONCE - TAG;

/// `~/.config/beefile/mega-names`: holds `scramble` while scrambling is on.
/// A file rather than memory, so the MCP server follows the window.
fn setting_file() -> PathBuf {
    crate::fsops::config_dir().join("mega-names")
}

pub fn scramble_on() -> bool {
    std::fs::read_to_string(setting_file()).is_ok_and(|text| text.trim() == "scramble")
}

pub fn set_scramble(on: bool) -> Result<(), String> {
    let path = setting_file();
    if !on {
        return match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(crate::fsops::config_dir()).map_err(|err| err.to_string())?;
    std::fs::write(&path, "scramble\n").map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        let key = NameKey::new(&NameKey::derive("correct horse").unwrap());
        for name in ["a.jpg", "Holiday 2024", "é ü 日本.mkv", &"x".repeat(MAX_NAME)] {
            let stored = key.seal(name).unwrap();
            assert!(is_scrambled(&stored));
            assert!(!stored.contains(name));
            assert!(stored.len() <= 255, "{} for {}", stored.len(), name.len());
            assert_eq!(key.open(&stored).as_deref(), Some(name));
            // Random nonce: the same name looks different each time.
            assert_ne!(key.seal(name).unwrap(), stored);
        }
    }

    #[test]
    fn foreign_names_stay_as_they_are() {
        let key = NameKey::new(&NameKey::derive("correct horse").unwrap());
        let other = NameKey::new(&NameKey::derive("another one").unwrap());
        let stored = key.seal("secret.txt").unwrap();
        assert_eq!(other.open(&stored), None);
        assert_eq!(key.open("plain.txt"), None);
        assert_eq!(key.open("~bf~"), None);
        assert_eq!(key.open("~bf~not base64!"), None);
        let mut changed = stored.clone().into_bytes();
        let last = changed.len() - 1;
        changed[last] = if changed[last] == b'A' { b'B' } else { b'A' };
        assert_eq!(key.open(&String::from_utf8(changed).unwrap()), None);
        // A name with a slash is refused even if it opens.
        assert_eq!(key.open(&key.seal("a/b").unwrap()), None);
    }
}
