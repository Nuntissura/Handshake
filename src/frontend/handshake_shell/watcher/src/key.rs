//! The key with which the backend seals the secret that it gives this window for its watcher, and the use of that secret.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use curve25519_dalek::montgomery::MontgomeryPoint;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Lives in this window only. The watcher and the backend get the public half.
pub struct TransportKey(Zeroizing<[u8; 32]>);

/// The secret of the watcher, as the backend sends it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sealed {
    server_public_key: String,
    nonce: String,
    ciphertext: String,
}

pub(crate) type Secret = Zeroizing<[u8; 32]>;

impl TransportKey {
    pub fn new() -> Self {
        Self(Zeroizing::new(rand::random()))
    }

    pub fn public(&self) -> [u8; 32] {
        *MontgomeryPoint::mul_base_clamped(*self.0).as_bytes()
    }

    pub(crate) fn open(&self, sealed: &Sealed, session: Uuid, launch: Uuid) -> Result<Secret, &'static str> {
        const BROKEN: &str = "the secret for the crash watcher cannot be opened";
        let (mut server, mut nonce) = ([0; 32], [0; 12]);
        hex::decode_to_slice(&sealed.server_public_key, &mut server).map_err(|_| BROKEN)?;
        hex::decode_to_slice(&sealed.nonce, &mut nonce).map_err(|_| BROKEN)?;
        let mut text = Zeroizing::new(hex::decode(&sealed.ciphertext).map_err(|_| BROKEN)?);
        let shared = Zeroizing::new(MontgomeryPoint(server).mul_clamped(*self.0).to_bytes());
        let mut digest = Sha256::new();
        digest.update(b"hsk.palmistry.transport-key@1\0");
        digest.update(*shared);
        digest.update(session.as_bytes());
        digest.update(launch.as_bytes());
        let key: Zeroizing<[u8; 32]> = Zeroizing::new(digest.finalize().into());
        let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| BROKEN)?;
        let belongs_to = [*session.as_bytes(), *launch.as_bytes()].concat();
        cipher.decrypt_in_place(Nonce::from_slice(&nonce), &belongs_to, &mut *text).map_err(|_| BROKEN)?;
        let mut secret = Zeroizing::new([0; 32]);
        if text.len() != secret.len() {
            return Err(BROKEN);
        }
        secret.copy_from_slice(&text);
        Ok(secret)
    }
}

impl Default for TransportKey {
    fn default() -> Self {
        Self::new()
    }
}

/// Shows the backend that this window holds the secret. Each value goes in with its length.
pub(crate) fn proof(secret: &Secret, values: &[String]) -> Option<String> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_ref()).ok()?;
    for value in values {
        mac.update(&(value.len() as u64).to_le_bytes());
        mac.update(value.as_bytes());
    }
    Some(hex::encode(mac.finalize().into_bytes()))
}
