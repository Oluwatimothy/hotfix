//! What runs inside each machine, and the protocol it is spoken to in.

#[cfg(feature = "service")]
mod disk;
#[cfg(feature = "service")]
pub mod engine;
#[cfg(feature = "service")]
pub mod keeper;
#[cfg(feature = "service")]
pub mod kernel;
#[cfg(feature = "service")]
pub mod log;
#[cfg(feature = "service")]
mod many;

#[cfg(feature = "service")]
use anyhow::{Context, Result};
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

/// Where virtax puts an order for a machine that does not run: a file that is a secret of the cluster, written before
/// anything in the machine goes on. So it is there when the agent is told of the wake, and virtax waits for the agent.
pub const ORDERED: &str = "/run/hotfix/order";

/// What a machine's agent is configured with.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The public keys of who may sign a fix.
    pub trust: Vec<String>,
}

/// What an order is like: goes up when an agent of before would misunderstand one.
pub const SPEAKS: u32 = 1;

/// The most that the files of one order may come to.
#[cfg(feature = "service")]
const MOST: u64 = 128 << 20;
#[cfg(feature = "service")]
const MOST_FILES: usize = 10_000;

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
        anyhow::ensure!(length > 0 && files.len() < MOST_FILES, "the order's files are no files");
        let mut file = Vec::new();
        let there = unpacked.by_ref().take(length).read_to_end(&mut file)?;
        anyhow::ensure!(there as u64 == length, "the order's files are cut short");
        files.push(file);
    }
    Ok(files)
}

#[cfg(all(test, feature = "service"))]
mod tests {
    use super::*;

    #[test]
    fn only_whole_files_are_unpacked() -> Result<()> {
        let pack = |raw: &[u8]| zstd::encode_all(raw, 3);
        assert!(unpack(&[])?.is_empty());
        assert_eq!(unpack(&pack(b"\x02\0\0\0ab\x01\0\0\0c")?)?, [b"ab".to_vec(), b"c".to_vec()]);
        for cut in [&b"\x02\0\0\0a"[..], b"\x02\0", b"\xff\xff\xff\xffab", b"\0\0\0\0"] {
            assert!(unpack(&pack(cut)?).is_err());
        }
        assert!(unpack(b"ab").is_err());
        Ok(())
    }
}
