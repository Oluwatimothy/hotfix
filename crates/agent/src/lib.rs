//! What runs inside each machine, and the protocol it is spoken to in.

#[cfg(feature = "service")]
pub mod engine;
#[cfg(feature = "service")]
pub mod keeper;
#[cfg(feature = "service")]
pub mod kernel;

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use prost::Message;
use serde::{Deserialize, Serialize};

/// The generated messages and services.
#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod proto {
    tonic::include_proto!("hotfix.agent");

    /// What virtax's init says to a guest service.
    pub mod init {
        tonic::include_proto!("virtax.init");
    }
}

/// What a machine's agent is configured with, as virtax hands it over: a sleeping machine gets it as it wakes, before
/// anything can call the agent, so an order that cannot wait is in it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The public keys of who may sign a fix.
    pub trust: Vec<String>,
    /// An encoded [`proto::Order`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
}

impl Config {
    #[must_use]
    pub fn ordering(mut self, order: &proto::Order) -> Self {
        self.order = Some(STANDARD.encode(order.encode_to_vec()));
        self
    }

    /// The order it brings, if any.
    ///
    /// # Errors
    ///
    /// When it cannot be read.
    pub fn order(&self) -> Result<Option<proto::Order>> {
        let Some(text) = &self.order else { return Ok(None) };
        let bytes = STANDARD.decode(text).context("the order is not base64")?;
        Ok(Some(proto::Order::decode(&*bytes).context("the order is not understood")?))
    }
}

/// What an order is like: goes up when an agent of before would misunderstand one.
pub const SPEAKS: u32 = 1;

/// The most that the files of one order may come to.
#[cfg(feature = "service")]
const MOST: u64 = 128 << 20;

/// The files of an order.
///
/// # Errors
///
/// When they are not packed as an order's files are.
#[cfg(feature = "service")]
pub fn unpack(packed: &[u8]) -> Result<Vec<Vec<u8>>> {
    use std::io::Read;

    let mut files = Vec::new();
    if packed.is_empty() {
        return Ok(files);
    }
    let mut unpacked = ruzstd::decoding::StreamingDecoder::new(packed).context("the order's files are not packed")?.take(MOST);
    let mut length = [0; 4];
    while unpacked.read(&mut length[..1])? == 1 {
        unpacked.read_exact(&mut length[1..]).context("the order's files are cut short")?;
        let length = u64::from(u32::from_le_bytes(length));
        let mut file = Vec::new();
        let there = unpacked.by_ref().take(length).read_to_end(&mut file)?;
        anyhow::ensure!(there as u64 == length, "the order's files are cut short");
        files.push(file);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_files_are_unpacked() -> Result<()> {
        let pack = |raw: &[u8]| zstd::encode_all(raw, 3);
        assert!(unpack(&[])?.is_empty());
        assert_eq!(unpack(&pack(b"\x02\0\0\0ab\0\0\0\0\x01\0\0\0c")?)?, [b"ab".to_vec(), Vec::new(), b"c".to_vec()]);
        for cut in [&b"\x02\0\0\0a"[..], b"\x02\0", b"\xff\xff\xff\xffab"] {
            assert!(unpack(&pack(cut)?).is_err());
        }
        assert!(unpack(b"ab").is_err());
        Ok(())
    }

    #[test]
    fn an_order_survives_the_configuration() -> Result<()> {
        let order = proto::Order { number: 7, files: vec![0, 255, 1], ..Default::default() };
        let config = Config { trust: vec!["ab".into()], order: None }.ordering(&order);
        let read: Config = serde_json::from_str(&serde_json::to_string(&config)?)?;
        assert_eq!(read.order()?, Some(order));
        assert_eq!(serde_json::from_str::<Config>(r#"{"trust":[]}"#)?.order()?, None);
        Ok(())
    }
}
