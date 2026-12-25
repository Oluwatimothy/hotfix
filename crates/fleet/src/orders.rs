//! Orders for machines that do not run. Such a machine cannot be told anything, and nothing reaches it as it wakes
//! before virtax shows it as running, but for what virtax itself puts there. That includes files that are secrets of the
//! cluster: they are written before anything in the machine goes on. So an order is kept as a secret, once for all
//! machines it is for, and each of them only refers to it. The order goes into the machine's memory, and only there.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use hotfix_agent::ORDERED;
use prost::Message;
use virtax::{Error, Machine, MachineId, SecretFile, SecretRef, StoreId};

use crate::machine::number;
use crate::{Fleet, Wanted};

const STORE: &str = "hotfix orders";
/// On the store that they are in.
const LABEL: &str = "hotfix.orders";
/// An order that no machine refers to is of no use after this long. Before, somebody may be about to refer to it.
const KEPT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Default)]
pub(crate) struct Orders {
    store: Option<StoreId>,
    /// The number of the last order there is of each mark.
    last: BTreeMap<String, u64>,
}

/// An order by its name: what it has a machine have, and its number. A name is given to one order only.
fn read(name: &str) -> Option<(&str, u64)> {
    let (mark, number) = name.rsplit_once('-')?;
    Some((mark, number.parse().ok()?))
}

/// The order that a machine finds as it wakes or starts.
pub(crate) fn ready_for(machine: &Machine) -> Option<(&str, u64)> {
    let file = machine.inside.as_ref()?.environment.files.iter().find(|file| file.path == ORDERED)?;
    /* Whatever else is put there is in our place, and gives way. */
    Some(read(&file.secret.name).unwrap_or_default())
}

impl Fleet {
    async fn store(&self, orders: &mut Orders) -> Result<StoreId> {
        if let Some(store) = &orders.store {
            return Ok(store.clone());
        }
        let there = self.client.secrets().list_stores().label(LABEL, "all").await?;
        let store = match there.into_iter().map(|store| store.id).min() {
            Some(store) => store,
            None => self.client.secrets().create_store().name(STORE).label(LABEL, "all").await?.id,
        };
        Ok(orders.store.insert(store).clone())
    }

    /// The secret that is the order to have what is wanted on `kernels`, and is not older than the one numbered `after`.
    pub(crate) async fn kept(
        &self,
        wanted: &Wanted,
        mark: &str,
        kernels: &BTreeSet<&str>,
        after: u64,
    ) -> Result<(SecretRef, u64)> {
        /* Whoever wants the same one meanwhile waits for it here, and does not make another. */
        let mut orders = self.orders.lock().await;
        let store = self.store(&mut orders).await?;
        let secret = |number| SecretRef::new(store.clone(), format!("{mark}-{number}"));
        if let Some(&last) = orders.last.get(mark).filter(|&&last| last >= after) {
            return Ok((secret(last), last));
        }
        let there = self.client.store(&store).get().await?.secrets;
        let there = there.iter().filter_map(|name| read(name)).filter(|(of, _)| *of == mark).map(|(_, number)| number).max();
        let number = match there.filter(|&there| there >= after) {
            Some(there) => there,
            None => {
                let number = number(orders.last.values().copied().max().unwrap_or(0).max(after));
                let order = wanted.order(number, |kernel| kernels.contains(kernel), |_| false).encode_to_vec();
                let size = order.len();
                let set = self.client.store(&store).set(secret(number).name, order).await;
                set.with_context(|| format!("the order for machines that do not run, of {size} bytes, cannot be kept"))?;
                number
            }
        };
        orders.last.insert(mark.to_owned(), number);
        Ok((secret(number), number))
    }

    /// The order of this mark is gone: another run of ours took it for one that is of no use any more.
    pub(crate) async fn is_gone(&self, mark: &str) {
        let mut orders = self.orders.lock().await;
        orders.last.remove(mark);
        orders.store = None;
    }

    /// Puts an order where the machine finds it, or takes away the one that is there. Everything else that the machine is
    /// given stays, as it is by now.
    pub(crate) async fn lay(&self, machine: &MachineId, order: Option<SecretRef>) -> Result<Machine, Error> {
        let handle = self.client.machine(machine);
        let now = handle.get().await?;
        let Some(inside) = &now.inside else { return Ok(now) };
        let mut environment = inside.environment.clone();
        environment.files.retain(|file| file.path != ORDERED);
        environment.files.extend(order.map(|secret| SecretFile::new(ORDERED, secret).mode(0o400)));
        if environment == inside.environment { Ok(now) } else { handle.set_environment(environment).await }
    }

    /// Takes away the orders that nothing refers to any more.
    ///
    /// # Errors
    ///
    /// When the cluster does not answer.
    pub async fn forget_orders(&self) -> Result<()> {
        let mut orders = self.orders.lock().await;
        let there = self.client.secrets().list_stores().label(LABEL, "all").await?;
        let now = SystemTime::now();
        let is_old = |set: Option<SystemTime>| set.and_then(|set| now.duration_since(set).ok()).is_some_and(|age| age > KEPT);
        for store in there {
            let mut old = self.client.secrets().list(&store.id).await?;
            old.retain(|secret| secret.used_by.is_empty() && is_old(secret.set));
            if old.is_empty() {
                continue;
            }
            /* virtax does not count the points of a machine that referred to one, though a machine made from such a point
             * refers to it again. No machine does now, so none of the points that are still to come does either. */
            let points = self.client.points().list().await?;
            let files = points.iter().filter_map(|point| point.inside.as_ref()).flat_map(|inside| &inside.environment.files);
            let kept = files.map(|file| &file.secret).filter(|secret| secret.store == store.id);
            let kept = kept.map(|secret| secret.name.as_str()).collect::<BTreeSet<_>>();
            for secret in old.iter().filter(|secret| !kept.contains(secret.name.as_str())) {
                if self.client.store(&store.id).remove(&secret.name).await.is_ok()
                    && let Some((mark, _)) = read(&secret.name)
                {
                    orders.last.remove(mark);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_order_is_told_by_its_name() {
        assert_eq!(read("00ff-1700000000000"), Some(("00ff", 1_700_000_000_000)));
        assert_eq!(read("00ff"), None);
        assert_eq!(read("00-ff"), None);
    }
}
