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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_order_survives_the_configuration() -> Result<()> {
        let order = proto::Order { number: 7, files: vec![vec![0, 255, 1]], ..Default::default() };
        let config = Config { trust: vec!["ab".into()], order: None }.ordering(&order);
        let read: Config = serde_json::from_str(&serde_json::to_string(&config)?)?;
        assert_eq!(read.order()?, Some(order));
        assert_eq!(serde_json::from_str::<Config>(r#"{"trust":[]}"#)?.order()?, None);
        Ok(())
    }
}
