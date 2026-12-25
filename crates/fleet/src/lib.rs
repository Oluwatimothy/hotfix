//! Keeps the kernels of a virtax cluster's machines as a directory of fixes says.

mod agent;
pub mod machine;
mod roll;
mod wanted;

use anyhow::{Context, Result};
use virtax::Client;

pub use machine::{Go, Seen, Standing};
pub use roll::Rolled;
pub use virtax::Phase;
pub use wanted::Wanted;

/// The machines of a cluster, and how to reach the agent in each.
#[derive(Clone, Debug)]
pub struct Fleet {
    pub client: Client,
    /// The name that the cluster's configuration has the agent under.
    pub service: String,
    /// The public keys of who may sign a fix.
    pub trust: Vec<String>,
}

impl Fleet {
    /// The cluster that `VIRTAX_API` and `VIRTAX_API_KEY` name.
    ///
    /// # Errors
    ///
    /// When it cannot be reached, or its configuration does not have the agent.
    pub async fn from_env(service: &str, trust: Vec<String>) -> Result<Self> {
        let client = Client::from_env().await.context("the cluster cannot be reached")?;
        client
            .guest_services()
            .get(service)
            .await
            .with_context(|| format!("the cluster's configuration has no guest service {service:?}: see the README"))?;
        Ok(Self { client, service: service.to_owned(), trust })
    }
}
