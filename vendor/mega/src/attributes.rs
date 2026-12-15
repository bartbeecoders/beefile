use std::collections::HashMap;

use aes::Aes128;
use cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use json::Value;
use serde::{Deserialize, Serialize};

use crate::fingerprint::NodeFingerprint;
use crate::Result;

/// Represents the node's attributes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct NodeAttributes {
    /// The name of the node.
    // BeeFile: some nodes made by other MEGA clients carry no name at all
    // (`MEGA{}`). Requiring one made a whole file list read fail on them.
    #[serde(rename = "n", default)]
    pub name: String,
    /// The encoded fingerprint for the node.
    #[serde(rename = "c", skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    // BeeFile: "t" is not a time. In the official SDK it holds the node's
    // tags (comma separated); the modified time lives in the fingerprint "c".
    // Reading "t" as a number broke decoding of tagged files. It now stays
    // in `other` with everything else, so it is kept on rewrite.
    /// Catch-all for the remaining fields (if any).
    #[serde(flatten)]
    pub other: HashMap<String, Value>,
}

impl NodeAttributes {
    pub(crate) fn decrypt_and_unpack(file_key: &[u8; 16], buffer: &mut [u8]) -> Result<Self> {
        let mut cbc = cbc::Decryptor::<Aes128>::new(file_key.into(), &<_>::default());
        for chunk in buffer.chunks_exact_mut(16) {
            cbc.decrypt_block_mut(chunk.into());
        }

        // BeeFile: an error, not a crash, for attributes that do not decrypt.
        if buffer.get(..4) != Some(b"MEGA".as_slice()) {
            return Err(crate::Error::InvalidResponseType);
        }

        let len = buffer.iter().take_while(|it| **it != b'\0').count();
        let attrs = json::from_slice(&buffer[4..len])?;

        Ok(attrs)
    }

    pub(crate) fn pack_and_encrypt(&self, file_key: &[u8; 16]) -> Result<Vec<u8>> {
        let mut buffer = b"MEGA".to_vec();
        json::to_writer(&mut buffer, self)?;

        let padding_len = (16 - buffer.len() % 16) % 16;
        buffer.extend(std::iter::repeat(b'\0').take(padding_len));

        let mut cbc = cbc::Encryptor::<Aes128>::new(file_key.into(), &<_>::default());
        for chunk in buffer.chunks_exact_mut(16) {
            cbc.encrypt_block_mut(chunk.into());
        }

        Ok(buffer)
    }

    pub(crate) fn extract_fingerprint(&self) -> Option<NodeFingerprint> {
        let checksum = self.fingerprint.as_deref()?;
        NodeFingerprint::deserialize(checksum)
    }
}

#[cfg(test)]
mod beefile_tests {
    use super::*;

    fn sealed(key: &[u8; 16], plain: &[u8]) -> Vec<u8> {
        let mut buffer = plain.to_vec();
        buffer.extend(std::iter::repeat(0).take((16 - buffer.len() % 16) % 16));
        let mut cbc = cbc::Encryptor::<Aes128>::new(key.into(), &<_>::default());
        for chunk in buffer.chunks_exact_mut(16) {
            cbc.encrypt_block_mut(chunk.into());
        }
        buffer
    }

    #[test]
    fn a_node_without_a_name_reads_with_an_empty_one() {
        let key = [7u8; 16];
        let attrs = NodeAttributes::decrypt_and_unpack(&key, &mut sealed(&key, b"MEGA{}")).unwrap();
        assert_eq!(attrs.name, "");
        let attrs =
            NodeAttributes::decrypt_and_unpack(&key, &mut sealed(&key, br#"MEGA{"n":"a.jpg","lbl":1}"#)).unwrap();
        assert_eq!(attrs.name, "a.jpg");
    }

    #[test]
    fn attributes_that_do_not_decrypt_are_an_error() {
        let key = [7u8; 16];
        let mut wrong = sealed(&[8u8; 16], b"MEGA{}");
        assert!(NodeAttributes::decrypt_and_unpack(&key, &mut wrong).is_err());
        assert!(NodeAttributes::decrypt_and_unpack(&key, &mut []).is_err());
    }
}
