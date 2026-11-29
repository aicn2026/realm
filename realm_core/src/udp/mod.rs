//! UDP relay entrance.

mod socket;
mod sockmap;
mod middle;
mod batched;

#[cfg(feature = "proxy")]
mod proxy;

use std::future::Future;
use std::io::Result;
use std::sync::Arc;
use std::time::Duration;

use crate::endpoint::Endpoint;
use crate::live::LiveEndpoint;

use sockmap::SockMap;
use middle::{Relay, Shared};

pub use middle::MAX_ASSOCIATIONS;

/// Launch a udp relay.
pub async fn run_udp(endpoint: Endpoint) -> Result<()> {
    run_udp_live(LiveEndpoint::new(endpoint)).await
}

/// Launch a udp relay, whose routes can be replaced at runtime.
/// Returns when the endpoint is stopped.
pub async fn run_udp_live(live: Arc<LiveEndpoint>) -> Result<()> {
    serve_udp(live)?.await
}

/// Bind the listener, then return the relay future.
pub fn serve_udp(live: Arc<LiveEndpoint>) -> Result<impl Future<Output = Result<()>> + Send> {
    let lis = {
        let snap = live.load();
        socket::bind(&snap.endpoint.laddr, snap.endpoint.bind_opts.clone())?
    };

    // associations hold the shared state (and the listener) until they finish
    let shared = Arc::new(Shared::new(lis));
    let relay = Relay::new(live.clone(), shared.clone())?;

    Ok(relay_loop(live, shared, relay))
}

async fn relay_loop(live: Arc<LiveEndpoint>, shared: Arc<Shared>, mut relay: Relay) -> Result<()> {
    loop {
        let res = tokio::select! {
            biased;
            _ = live.token.cancelled() => break,
            x = relay.run() => x,
        };

        if let Err(e) = res {
            log::error!("[udp]error: {}", e);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // associations are cancelled together with the endpoint, wait for them to
    // release the listener, so that the address can be bound again
    drop(relay);
    for _ in 0..200 {
        if Arc::strong_count(&shared) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    Ok(())
}
