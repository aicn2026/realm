//! TCP relay entrance.

mod socket;
mod middle;
mod plain;

#[cfg(feature = "hook")]
mod hook;

#[cfg(feature = "proxy")]
mod proxy;

#[cfg(feature = "transport")]
mod transport;

use std::future::Future;
use std::io::{ErrorKind, Result};
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpStream;

use crate::sni;
use crate::trick::Ref;
use crate::endpoint::Endpoint;
use crate::live::{LiveEndpoint, Snapshot};

use middle::connect_and_relay;

/// Launch a tcp relay.
pub async fn run_tcp(endpoint: Endpoint) -> Result<()> {
    run_tcp_live(LiveEndpoint::new(endpoint)).await
}

/// Launch a tcp relay, whose routes can be replaced at runtime.
/// Returns when the endpoint is stopped.
pub async fn run_tcp_live(live: Arc<LiveEndpoint>) -> Result<()> {
    serve_tcp(live)?.await
}

/// Bind the listener, then return the relay future.
pub fn serve_tcp(live: Arc<LiveEndpoint>) -> Result<impl Future<Output = Result<()>> + Send> {
    let (lis, keepalive) = {
        let snap = live.load();
        let ep = &snap.endpoint;
        let lis = socket::bind(&ep.laddr, ep.bind_opts.clone())?;
        (lis, socket::keepalive::build(&ep.conn_opts))
    };

    Ok(accept_loop(live, lis, keepalive))
}

async fn accept_loop(
    live: Arc<LiveEndpoint>,
    lis: tokio::net::TcpListener,
    keepalive: Option<socket::keepalive::TcpKeepalive>,
) -> Result<()> {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = live.token.cancelled() => break,
            x = lis.accept() => x,
        };

        let (local, addr) = match accepted {
            Ok(x) => x,
            Err(e) if e.kind() == ErrorKind::ConnectionAborted => {
                log::warn!("[tcp]failed to accept: {}", e);
                continue;
            }
            Err(e) => {
                log::error!("[tcp]failed to accept: {}", e);
                break;
            }
        };

        // ignore error
        let _ = local.set_nodelay(true);
        // set tcp_keepalive
        if let Some(kpa) = &keepalive {
            use socket::keepalive::SockRef;
            let _ = SockRef::from(&local).set_tcp_keepalive(kpa);
        }

        // the snapshot is owned by the task, so are the references derived from it
        let snap = live.load();
        tokio::spawn(handle(local, addr, snap));
    }

    Ok(())
}

async fn handle(mut local: TcpStream, addr: SocketAddr, snap: Arc<Snapshot>) {
    let ep = &snap.endpoint;
    let conn_opts = Ref::new(&ep.conn_opts);
    let extra_raddrs = Ref::new(&ep.extra_raddrs);

    let Some(routes) = ep.sni.as_ref() else {
        let route = snap.route(None);
        return match connect_and_relay(local, Ref::new(route.raddr), conn_opts, extra_raddrs, None, route.state).await
        {
            Ok(..) => log::debug!("[tcp]{} => {}, finish", addr, route.raddr),
            Err(e) => log::error!("[tcp]{} => {}, error: {}", addr, route.raddr, e),
        };
    };

    // sniff tls client hello, then select the route by server name
    let sniffed = match sni::sniff(&mut local, routes.timeout).await {
        Ok(x) => x,
        Err(e) => return log::warn!("[tcp]{} failed to sniff client hello: {}", addr, e),
    };

    let idx = sniffed.server_name.as_deref().and_then(|name| routes.find_index(name));
    let route = snap.route(idx);
    match route.name {
        Some(_) => log::debug!("[tcp]{} sni {:?} => {}", addr, sniffed.server_name, route.raddr),
        None => log::debug!("[tcp]{} sni {:?} => default {}", addr, sniffed.server_name, route.raddr),
    }

    // route-specific connection options (dns resolver / interface / source address)
    let opts = route.sni.filter(|x| x.has_conn_overrides()).map(|x| {
        let mut opts = ep.conn_opts.clone();
        x.apply_conn_opts(&mut opts);
        opts
    });
    let opts = opts.as_ref().map(Ref::new).unwrap_or(conn_opts);

    match connect_and_relay(
        local,
        Ref::new(route.raddr),
        opts,
        extra_raddrs,
        Some(sniffed.prefix),
        route.state,
    )
    .await
    {
        Ok(..) => log::debug!("[tcp]{} => {}, finish", addr, route.raddr),
        Err(e) => log::error!("[tcp]{} => {}, error: {}", addr, route.raddr, e),
    }
}
