use std::fmt;

use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::{hex, unhex};

/// The secret a fix is signed with. Its [`fmt::Debug`] never shows it.
#[derive(Clone)]
pub struct Key(SigningKey);

/// Whose fixes are taken: the public halves of the keys that may sign one.
#[derive(Clone, Debug, Default)]
pub struct Trust(Vec<VerifyingKey>);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Key({})", self.public())
    }
}

impl Key {
    #[must_use]
    pub fn from_bytes(secret: [u8; 32]) -> Self {
        Self(SigningKey::from_bytes(&secret))
    }

    /// The key as it is kept in a file.
    ///
    /// # Errors
    ///
    /// When `text` is not 32 bytes in hexadecimal.
    pub fn read(text: &str) -> Result<Self> {
        let secret = unhex(text.trim())?;
        Ok(Self::from_bytes(secret.try_into().ok().context("a key is 32 bytes")?))
    }

    #[must_use]
    pub fn public(&self) -> String {
        hex(self.0.verifying_key().as_bytes())
    }

    #[must_use]
    pub fn trust(&self) -> Trust {
        Trust(vec![self.0.verifying_key()])
    }

    pub(crate) fn sign(&self, bytes: &[u8]) -> [u8; 64] {
        self.0.sign(bytes).to_bytes()
    }
}

impl Trust {
    /// Trust in the public keys given, each in hexadecimal.
    ///
    /// # Errors
    ///
    /// When one of them is no ed25519 public key.
    pub fn read<'key>(keys: impl IntoIterator<Item = &'key str>) -> Result<Self> {
        keys.into_iter()
            .map(|text| {
                let bytes: [u8; 32] = unhex(text.trim())?.try_into().ok().context("a public key is 32 bytes")?;
                VerifyingKey::from_bytes(&bytes).with_context(|| format!("{text} is no public key"))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    pub(crate) fn check(&self, signed: &[u8], signature: &[u8]) -> Result<()> {
        let signature = Signature::from_slice(signature).context("the signature is not one")?;
        ensure!(
            self.0.iter().any(|key| key.verify_strict(signed, &signature).is_ok()),
            "nobody trusted here signed this fix"
        );
        Ok(())
    }
}
