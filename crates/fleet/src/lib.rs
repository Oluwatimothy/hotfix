//! Keeps the kernels of a virtax cluster's machines as a directory of fixes says.

mod agent;
mod copy;
#[cfg(test)]
mod fake;
pub mod keep;
pub mod machine;
mod orders;
mod rehearse;
mod roll;
#[cfg(test)]
mod tests;
mod wanted;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;
use virtax::{Arrival, Arriving, Client, Machine, NodeName};

pub use machine::{Go, Seen, Standing};
pub use rehearse::Rehearsed;
pub use roll::{Halt, Leave, Manner, Rolled, Said, Tried};
pub use virtax::{Phase, Point};
pub use wanted::Wanted;

use orders::Orders;

/// Machines that are seen to at the same time.
const AT_ONCE: usize = 64;
/// The longest that a machine is waited for on its way from one phase to another.
const ARRIVES_WITHIN: Duration = Duration::from_secs(60);

/// The machines of a cluster, and how to reach the agent in each.
#[derive(Clone, Debug)]
pub struct Fleet {
    pub client: Client,
    /// The name that the cluster's configuration has the agent under.
    pub service: String,
    /// The public keys of who may sign a fix.
    pub trust: Vec<String>,
    /// What tells the copies of this run from those of another.
    run: String,
    orders: Arc<Mutex<Orders>>,
    turns: Turns,
}

/// Whose turn it is on each worker, whatever it is that sees to its machines.
#[derive(Clone, Debug, Default)]
struct Turns(Arc<std::sync::Mutex<BTreeMap<Option<NodeName>, Arc<Semaphore>>>>);

impl Turns {
    fn on(&self, worker: Option<&NodeName>) -> Arc<Semaphore> {
        let mut turns = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        turns.entry(worker.cloned()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone()
    }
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
        let begun = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let run = format!("{begun:x}-{}", std::process::id());
        Ok(Self { client, service: service.to_owned(), trust, run, orders: Arc::default(), turns: Turns::default() })
    }
}

/// Does the same with each of many, so many at a time.
pub(crate) async fn each<Item, Done, Work>(items: impl IntoIterator<Item = Item>, work: impl Fn(Item) -> Work) -> Vec<Done>
where
    Done: Send + 'static,
    Work: Future<Output = Done> + Send + 'static,
{
    let (slots, mut at_work) = (Arc::new(Semaphore::new(AT_ONCE)), JoinSet::new());
    for item in items {
        let (slots, work) = (slots.clone(), work(item));
        at_work.spawn(async move {
            let _slot = slots.acquire().await;
            work.await
        });
    }
    at_work.join_all().await
}

/// What `work` comes to, unless it takes longer than `most`: a cluster that lost a worker may leave a call without an
/// answer for ever.
fn within<Done, Error: Into<anyhow::Error>>(
    most: Duration,
    what: &str,
    work: impl Future<Output = Result<Done, Error>>,
) -> impl Future<Output = Result<Done>> {
    /* One within another within another would fill a thread's stack. */
    let work = Box::pin(work);
    async move {
        match timeout(most, work).await {
            Ok(done) => done.map_err(Into::into).with_context(|| what.to_owned()),
            Err(_) => bail!("{what}: not within {most:?}"),
        }
    }
}

/// The machine once it is where it was asked to be.
async fn arrived(what: &str, arriving: Arriving) -> Result<Machine> {
    match within(ARRIVES_WITHIN, what, arriving).await? {
        Arrival::Arrived(machine) => Ok(machine),
        Arrival::CalledOff { why, .. } => bail!("{what}: {why}"),
        _ => bail!("{what}: somebody asked something else of it"),
    }
}
