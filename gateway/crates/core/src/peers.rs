//! Proxies that share a state database tell their agents about each other. Each one that
//! advertises an address records it in `gateway.proxies` every round, and every one reads the
//! list back and passes it to its agents, which then keep a tunnel to every proxy on it. A row
//! not refreshed for more than two rounds belongs to a proxy that stopped, and is deleted.

use std::sync::Arc;
use std::time::Duration;

use crate::agents::Agents;
use crate::event;
use crate::state::StateDb;

/// How often a proxy refreshes its row and reads the list again.
pub const ROUND: Duration = Duration::from_secs(15);

/// Advertises `address` for the proxy `proxy` (when there is an address) and keeps `agents`
/// told of every proxy, one round every `round`, until the task is aborted.
pub fn spawn(
    store: Arc<StateDb>,
    agents: Arc<Agents>,
    address: Option<String>,
    proxy: String,
    round: Duration,
) -> tokio::task::JoinHandle<()> {
    agents.set_address(address.clone());
    // Two rounds and a half: a row one round late is not yet taken for a proxy that stopped.
    let fresh = round * 5 / 2;
    tokio::spawn(async move {
        loop {
            if let Some(address) = &address
                && let Err(e) = store.advertise(address, &proxy).await
            {
                event!(Error, "state_error", { error: e.to_string() }, "state database: cannot advertise {address}: {e}");
            }
            match store.proxies(fresh).await {
                Ok(list) => agents.set_proxies(list),
                Err(e) => event!(
                    Error, "state_error", { error: e.to_string() },
                    "state database: cannot read the proxies: {e}"
                ),
            }
            tokio::time::sleep(round).await;
        }
    })
}
