use std::io::Result;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::net::UdpSocket;

use super::SockMap;
use super::sockmap::now_millis;
use super::{socket, batched};

use crate::cancel::Token;
use crate::time::timeoutfut;
use crate::dns::resolve_addr_with;
use crate::endpoint::{RemoteAddr, ConnectOpts};
use crate::live::{LiveEndpoint, Snapshot};

#[cfg(feature = "quic-sni")]
use sni_flow::{CidTable, PendingFlow, StickyCache};

use batched::{Packet, SockAddrStore};
use registry::Registry;
mod registry {
    use super::*;
    type Range = std::ops::Range<u16>;

    pub struct Registry {
        pkts: Box<[Packet]>,
        groups: Vec<Range>,
        cursor: u16,
    }

    impl Registry {
        pub fn new(npkts: usize) -> Self {
            debug_assert!(npkts <= batched::MAX_PACKETS);
            Self {
                pkts: vec![Packet::new(); npkts].into_boxed_slice(),
                groups: Vec::with_capacity(npkts),
                cursor: 0u16,
            }
        }

        pub async fn batched_recv_on(&mut self, sock: &UdpSocket) -> Result<()> {
            let n = batched::recv_some(sock, &mut self.pkts).await?;
            self.cursor = n as u16;
            Ok(())
        }

        pub fn group_by_addr(&mut self) {
            let n = self.cursor as usize;
            self.groups.clear();
            group_by_inner(&mut self.pkts[..n], &mut self.groups, |a, b| a.addr == b.addr);
        }

        pub fn group_iter(&self) -> GroupIter<'_> {
            GroupIter {
                pkts: &self.pkts,
                ranges: self.groups.iter(),
            }
        }

        pub fn iter(&self) -> std::slice::Iter<'_, Packet> {
            self.pkts[..self.cursor as usize].iter()
        }

        pub const fn count(&self) -> usize {
            self.cursor as usize
        }
    }

    use std::slice::Iter;
    use std::iter::Iterator;
    pub struct GroupIter<'a> {
        pkts: &'a [Packet],
        ranges: Iter<'a, Range>,
    }

    impl<'a> Iterator for GroupIter<'a> {
        type Item = &'a [Packet];

        fn next(&mut self) -> Option<Self::Item> {
            self.ranges
                .next()
                .map(|Range { start, end }| &self.pkts[*start as usize..*end as usize])
        }
    }

    fn group_by_inner<T, F>(data: &mut [T], groups: &mut Vec<Range>, eq: F)
    where
        F: Fn(&T, &T) -> bool,
    {
        let maxn = data.len();
        let (mut beg, mut end) = (0, 1);
        while end < maxn {
            // go ahead if addr is same
            if eq(&data[end], &data[beg]) {
                end += 1;
                continue;
            }
            // pick packets afterwards
            let mut probe = end + 1;
            while probe < maxn {
                if eq(&data[probe], &data[beg]) {
                    data.swap(probe, end);
                    end += 1;
                }
                probe += 1;
            }
            groups.push(beg as _..end as _);
            (beg, end) = (end, end + 1);
        }
        groups.push(beg as _..end as _);
    }
}

/// Max udp associations of an endpoint, new clients are dropped beyond it.
pub const MAX_ASSOCIATIONS: usize = 32768;

/// State shared by the entry loop and association tasks.
pub struct Shared {
    pub lis: UdpSocket,
    pub sockmap: SockMap,
    #[cfg(feature = "quic-sni")]
    cids: CidTable,
}

impl Shared {
    pub fn new(lis: UdpSocket) -> Self {
        Self {
            lis,
            sockmap: SockMap::new(),
            #[cfg(feature = "quic-sni")]
            cids: CidTable::new(),
        }
    }
}

/// Where an association goes, remembered to route the same client (or the
/// same quic connection) again.
#[derive(Clone)]
pub struct Target {
    /// Sni route name, `None` for the default route.
    #[cfg_attr(not(feature = "quic-sni"), allow(unused))]
    pub route: Option<String>,
    pub addr: SocketAddr,
    /// Cancelled once the route is replaced or its remote ip changes.
    pub token: Token,
}

impl Target {
    fn valid(&self) -> bool {
        !self.token.is_cancelled()
    }
}

/// Entry loop of an udp endpoint. Its state outlives a single failure of `run`.
pub struct Relay {
    live: Arc<LiveEndpoint>,
    shared: Arc<Shared>,
    registry: Registry,
    local_addr: SocketAddr,
    cap_warned_at: u64,
    #[cfg(feature = "quic-sni")]
    pending: std::collections::HashMap<SocketAddr, PendingFlow>,
    #[cfg(feature = "quic-sni")]
    sticky: StickyCache,
}

impl Relay {
    pub fn new(live: Arc<LiveEndpoint>, shared: Arc<Shared>) -> Result<Self> {
        let local_addr = shared.lis.local_addr()?;
        Ok(Self {
            live,
            shared,
            registry: Registry::new(batched::MAX_PACKETS),
            local_addr,
            cap_warned_at: 0,
            #[cfg(feature = "quic-sni")]
            pending: Default::default(),
            #[cfg(feature = "quic-sni")]
            sticky: StickyCache::new(),
        })
    }

    /// Relay datagrams, only returns on a listener error.
    pub async fn run(&mut self) -> Result<()> {
        loop {
            self.recv().await?;
            log::debug!("[udp]entry batched recvfrom[{}]", self.registry.count());

            let snap = self.live.load();
            self.dispatch(&snap).await;
        }
    }

    #[cfg(not(feature = "quic-sni"))]
    async fn recv(&mut self) -> Result<()> {
        self.registry.batched_recv_on(&self.shared.lis).await
    }

    /// Wait for datagrams, flushing timed out pending flows meanwhile.
    #[cfg(feature = "quic-sni")]
    async fn recv(&mut self) -> Result<()> {
        loop {
            let deadline = self.pending.values().filter_map(|flow| flow.deadline).min();
            let recv = self.registry.batched_recv_on(&self.shared.lis);

            let timed_out = match deadline {
                Some(deadline) => tokio::select! {
                    x = recv => { x?; false }
                    _ = tokio::time::sleep_until(deadline) => true,
                },
                None => {
                    recv.await?;
                    false
                }
            };

            if !timed_out {
                return Ok(());
            }

            let snap = self.live.load();
            self.flush_pending(&snap).await;
        }
    }

    async fn dispatch(&mut self, snap: &Arc<Snapshot>) {
        let ep = &snap.endpoint;

        #[cfg(feature = "quic-sni")]
        let sni = ep.sni.is_some();
        #[cfg(not(feature = "quic-sni"))]
        let sni = false;

        // default route, only resolved when the endpoint is not sni-routed
        let default_addr = if sni {
            None
        } else {
            match resolve(&ep.raddr, &ep.conn_opts).await {
                Ok(addr) => {
                    log::debug!("[udp]{} resolved as {}", ep.raddr, addr);
                    Some(addr)
                }
                Err(e) => {
                    log::warn!("[udp]failed to resolve {}: {}, {} datagrams dropped", ep.raddr, e, self.registry.count());
                    return;
                }
            }
        };

        self.registry.group_by_addr();

        let Self {
            registry,
            shared,
            local_addr,
            cap_warned_at,
            #[cfg(feature = "quic-sni")]
            pending,
            #[cfg(feature = "quic-sni")]
            sticky,
            ..
        } = self;
        let local_addr = *local_addr;

        for pkts in registry.group_iter() {
            let laddr: SocketAddr = pkts[0].addr.clone().into();

            // mark client activity, used by the association idle timeout
            shared.sockmap.touch(&laddr);

            #[cfg(feature = "quic-sni")]
            if sni {
                // keep the sticky route fresh while the association is alive
                sticky.touch(&laddr);
            }

            // existing association
            if let Some((rsock, target, replied)) = shared.sockmap.find(&laddr) {
                if let Err(e) = send_packets(&rsock, pkts, target, &ep.conn_opts, laddr, local_addr, &replied).await {
                    log::warn!("[udp]{} => {}, failed to send: {}", laddr, target, e);
                }
                continue;
            }

            if shared.sockmap.len() >= MAX_ASSOCIATIONS {
                let now = now_millis();
                if now.saturating_sub(*cap_warned_at) > 10_000 {
                    *cap_warned_at = now;
                    log::warn!("[udp]too many associations (max {}), new clients dropped", MAX_ASSOCIATIONS);
                }
                continue;
            }

            // new flow, routed by quic sni
            #[cfg(feature = "quic-sni")]
            if sni {
                sni_flow::handle_new(snap, shared, pending, sticky, laddr, pkts, local_addr).await;
                continue;
            }

            // plain route
            let route = snap.route(None);
            let raddr = default_addr.unwrap();
            let target = Target {
                route: None,
                addr: raddr,
                token: route.state.token_for(raddr.ip()),
            };

            match open_association(shared, snap, laddr, &target, &ep.conn_opts, false) {
                Ok((rsock, replied)) => {
                    log::info!("[udp]new association {} => {} as {}", laddr, ep.raddr, raddr);
                    if let Err(e) = send_packets(&rsock, pkts, raddr, &ep.conn_opts, laddr, local_addr, &replied).await {
                        log::warn!("[udp]{} => {}, failed to send: {}", laddr, raddr, e);
                    }
                }
                Err(e) => log::error!("[udp]{} => {}, failed to associate: {}", laddr, raddr, e),
            }
        }
    }

    #[cfg(feature = "quic-sni")]
    async fn flush_pending(&mut self, snap: &Arc<Snapshot>) {
        let now = tokio::time::Instant::now();

        let expired: Vec<SocketAddr> = self
            .pending
            .iter()
            .filter(|(_, flow)| flow.deadline.is_some_and(|deadline| deadline <= now))
            .map(|(laddr, _)| *laddr)
            .collect();

        for laddr in expired {
            if let Some(flow) = self.pending.remove(&laddr) {
                log::debug!("[udp]quic sniff timeout for {}", laddr);
                sni_flow::relay_flow(snap, &self.shared, &mut self.sticky, flow, laddr, None, None, false, self.local_addr)
                    .await;
            }
        }
    }
}

async fn resolve(raddr: &RemoteAddr, opts: &ConnectOpts) -> Result<SocketAddr> {
    resolve_addr_with(raddr, opts.resolver.as_ref())
        .await?
        .iter()
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "could not resolve remote address"))
}

/// Open an association towards `target`, and spawn its receiving task.
/// `client_lifetime`: expire by client inactivity (sni routed) instead of remote inactivity.
fn open_association(
    shared: &Arc<Shared>,
    snap: &Arc<Snapshot>,
    laddr: SocketAddr,
    target: &Target,
    opts: &ConnectOpts,
    client_lifetime: bool,
) -> Result<(Arc<UdpSocket>, Arc<AtomicBool>)> {
    let s = Arc::new(socket::associate(&target.addr, opts)?);
    let (activity, replied) = shared.sockmap.insert(laddr, s.clone(), target.addr);

    let conn_opts = &snap.endpoint.conn_opts;
    tokio::spawn(send_back(
        shared.clone(),
        laddr,
        s.clone(),
        BackOpts {
            associate_timeout: conn_opts.associate_timeout,
            udp_idle_timeout: conn_opts.udp_idle_timeout,
            activity: client_lifetime.then_some(activity),
            learn_cids: client_lifetime,
        },
        target.clone(),
    ));

    Ok((s, replied))
}

#[cfg_attr(not(feature = "proxy"), allow(unused_variables))]
async fn send_packets(
    rsock: &UdpSocket,
    pkts: &[Packet],
    target: SocketAddr,
    conn_opts: &ConnectOpts,
    laddr: SocketAddr,
    local_addr: SocketAddr,
    replied: &AtomicBool,
) -> Result<()> {
    let target: SockAddrStore = target.into();

    #[cfg(feature = "proxy")]
    if conn_opts.proxy_opts.send_proxy && !replied.load(Ordering::Relaxed) {
        let dst = if local_addr.ip().is_unspecified() {
            laddr
        } else {
            local_addr
        };
        let (h, n) = super::proxy::build_udp_v2_header(laddr, dst);

        // Every datagram carries the PROXY header until the remote side replies.
        // The node learns the (transport -> real client) mapping from it, then
        // maps the following headerless datagrams through lookup. Keeping the
        // header on the first few datagrams makes the mapping survive the loss
        // of an individual datagram.
        return batched::send_all_with_header(rsock, pkts.iter().map(|x| x.ref_with_addr(&target)), &h[..n]).await;
    }

    batched::send_all(rsock, pkts.iter().map(|x| x.ref_with_addr(&target))).await
}

#[cfg(feature = "quic-sni")]
#[cfg_attr(not(feature = "proxy"), allow(unused_variables))]
async fn send_buffered(
    rsock: &UdpSocket,
    target: SocketAddr,
    datagrams: &[Vec<u8>],
    conn_opts: &ConnectOpts,
    laddr: SocketAddr,
    local_addr: SocketAddr,
    replied: &AtomicBool,
) -> Result<()> {
    #[cfg(feature = "proxy")]
    let header = if conn_opts.proxy_opts.send_proxy && !replied.load(Ordering::Relaxed) {
        let dst = if local_addr.ip().is_unspecified() {
            laddr
        } else {
            local_addr
        };
        let (h, n) = super::proxy::build_udp_v2_header(laddr, dst);
        Some(h[..n].to_vec())
    } else {
        None
    };

    for datagram in datagrams.iter() {
        #[cfg(feature = "proxy")]
        if let Some(header) = &header {
            // Every buffered datagram carries the header until the remote replies.
            let mut buf = Vec::with_capacity(header.len() + datagram.len());
            buf.extend_from_slice(header);
            buf.extend_from_slice(datagram);
            rsock.send_to(&buf, target).await?;
            continue;
        }

        rsock.send_to(datagram, target).await?;
    }

    Ok(())
}

struct BackOpts {
    associate_timeout: usize,
    udp_idle_timeout: usize,
    /// Client activity, set for client-activity based lifetime.
    activity: Option<Arc<AtomicU64>>,
    /// Learn quic connection ids of the remote.
    #[cfg_attr(not(feature = "quic-sni"), allow(unused))]
    learn_cids: bool,
}

enum Wake {
    Packets,
    Recheck,
    Idle,
    Timeout,
    Failed(std::io::Error),
    Cancelled,
}

#[cfg_attr(not(feature = "quic-sni"), allow(unused_variables, unused_mut))]
async fn send_back(shared: Arc<Shared>, laddr: SocketAddr, rsock: Arc<UdpSocket>, opts: BackOpts, target: Target) {
    let mut registry = Registry::new(batched::MAX_PACKETS);
    let laddr_s: SockAddrStore = laddr.into();

    #[cfg(feature = "quic-sni")]
    let mut cids = sni_flow::LearnedCids::default();

    loop {
        let wait = async {
            let recv = registry.batched_recv_on(&rsock);
            match &opts.activity {
                // client-activity based lifetime, sni routed associations
                Some(activity) if opts.udp_idle_timeout != 0 => {
                    let idle_ms = opts.udp_idle_timeout as u64 * 1000;
                    let elapsed = now_millis().saturating_sub(activity.load(Ordering::Relaxed));
                    if elapsed >= idle_ms {
                        return Wake::Idle;
                    }

                    let wait = (idle_ms - elapsed).div_ceil(1000);
                    match timeoutfut(recv, wait as usize).await {
                        Err(_) => Wake::Recheck,
                        Ok(Err(e)) => Wake::Failed(e),
                        Ok(Ok(())) => Wake::Packets,
                    }
                }
                Some(_) => match recv.await {
                    Err(e) => Wake::Failed(e),
                    Ok(()) => Wake::Packets,
                },
                // remote-activity based lifetime, plain udp associations
                None => match timeoutfut(recv, opts.associate_timeout).await {
                    Err(_) => Wake::Timeout,
                    Ok(Err(e)) => Wake::Failed(e),
                    Ok(Ok(())) => Wake::Packets,
                },
            }
        };

        let wake = tokio::select! {
            biased;
            _ = target.token.cancelled() => Wake::Cancelled,
            x = wait => x,
        };

        match wake {
            Wake::Packets => {}
            Wake::Recheck => continue,
            Wake::Idle => {
                log::info!(
                    "[udp]remove association for {} (idle {}s, no client traffic)",
                    laddr,
                    opts.udp_idle_timeout
                );
                break;
            }
            Wake::Timeout => {
                log::debug!("[udp]rear recvfrom timeout");
                break;
            }
            Wake::Failed(e) => {
                log::error!("[udp]rear recvfrom failed: {}", e);
                break;
            }
            Wake::Cancelled => {
                log::info!("[udp]{} => {}, closed by rule change", laddr, target.addr);
                break;
            }
        }

        log::debug!("[udp]rear batched recvfrom[{}]", registry.count());

        // the remote side replied, stop prepending the PROXY header
        shared.sockmap.mark_replied(&laddr);

        #[cfg(feature = "quic-sni")]
        if opts.learn_cids {
            cids.learn(&shared.cids, registry.iter().map(|x| x.data()), &target);
        }

        let pkts = registry.iter().map(|pkt| pkt.ref_with_addr(&laddr_s));
        if let Err(e) = batched::send_all(&shared.lis, pkts).await {
            log::error!("[udp]failed to sendto client{}: {}", laddr, e);
            break;
        }
    }

    shared.sockmap.remove(&laddr, &rsock);
    log::debug!("[udp]remove association for {}", laddr);
}

#[cfg(feature = "quic-sni")]
mod sni_flow {
    use super::*;

    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant as StdInstant};
    use tokio::time::Instant;

    use crate::quic::{self, MAX_CID_LEN};

    const MAX_PENDING_DATAGRAMS: usize = 8;
    const MAX_PENDING_BYTES: usize = 16 * 1024;
    /// Max clients whose first datagrams are being buffered.
    const MAX_PENDING_FLOWS: usize = 4096;

    /// Handle datagrams of a client without association.
    pub async fn handle_new(
        snap: &Arc<Snapshot>,
        shared: &Arc<Shared>,
        pending: &mut HashMap<SocketAddr, PendingFlow>,
        sticky: &mut StickyCache,
        laddr: SocketAddr,
        pkts: &[Packet],
        local_addr: SocketAddr,
    ) {
        let routes = snap.endpoint.sni.as_ref().unwrap();

        if !pending.contains_key(&laddr) {
            let first = pkts[0].data();

            // a quic connection already established, whose client address changed
            // (nat rebinding, network switch), or whose association has expired
            if quic::is_short_header(first) {
                let found = shared.cids.lookup(first).map(|x| (x, "cid")).or_else(|| {
                    sticky.get(&laddr).map(|x| (x, "client address"))
                });

                match found {
                    Some((target, by)) => {
                        let flow = PendingFlow::from_packets(pkts);
                        log::debug!("[udp]{} short header, matched by {}", laddr, by);
                        relay_to(snap, shared, sticky, flow, laddr, target, local_addr).await;
                    }
                    None => log::debug!(
                        "[udp]{} short header of an unknown quic connection, {} datagrams dropped",
                        laddr,
                        pkts.len()
                    ),
                }
                return;
            }

            if pending.len() >= MAX_PENDING_FLOWS {
                log::debug!("[udp]too many pending flows, {} dropped", laddr);
                return;
            }
        }

        let flow = pending
            .entry(laddr)
            .or_insert_with(|| PendingFlow::new(routes.timeout));

        for pkt in pkts.iter() {
            flow.push(pkt.data());
        }

        let decision = flow.decision();
        let Some(decision) = decision else {
            return;
        };

        let flow = pending.remove(&laddr).unwrap();
        match decision {
            Decision::Sniffed(server_name) => {
                let idx = server_name.as_deref().and_then(|x| routes.find_index(x));
                relay_flow(snap, shared, sticky, flow, laddr, idx, server_name, true, local_addr).await;
            }
            Decision::Fallback => match sticky.get(&laddr) {
                Some(target) => relay_to(snap, shared, sticky, flow, laddr, target, local_addr).await,
                None => relay_flow(snap, shared, sticky, flow, laddr, None, None, false, local_addr).await,
            },
        }
    }

    /// Relay a flow to the route `idx` of the snapshot (`None` for the default route).
    #[allow(clippy::too_many_arguments)]
    pub async fn relay_flow(
        snap: &Arc<Snapshot>,
        shared: &Arc<Shared>,
        sticky: &mut StickyCache,
        flow: PendingFlow,
        laddr: SocketAddr,
        idx: Option<usize>,
        server_name: Option<String>,
        cacheable: bool,
        local_addr: SocketAddr,
    ) {
        let route = snap.route(idx);
        let opts = route_opts(snap, route.sni);

        let addr = match resolve(route.raddr, &opts).await {
            Ok(x) => x,
            Err(e) => {
                return log::warn!(
                    "[udp]{} => {}, failed to resolve: {}, {} datagrams dropped",
                    laddr,
                    route.raddr,
                    e,
                    flow.datagrams.len()
                )
            }
        };

        let target = Target {
            route: route.name.map(String::from),
            addr,
            token: route.state.token_for(addr.ip()),
        };

        log::info!(
            "[udp]new association {} => {} (sni: {}{}) as {}, buffered {} datagrams",
            laddr,
            route.raddr,
            server_name.as_deref().unwrap_or("none"),
            if route.name.is_none() { ", default" } else { "" },
            addr,
            flow.datagrams.len()
        );

        if cacheable {
            sticky.put(&laddr, target.clone());
        }

        send_flow(snap, shared, flow, laddr, &target, &opts, local_addr).await;
    }

    /// Relay a flow to a remembered target.
    async fn relay_to(
        snap: &Arc<Snapshot>,
        shared: &Arc<Shared>,
        sticky: &mut StickyCache,
        flow: PendingFlow,
        laddr: SocketAddr,
        target: Target,
        local_addr: SocketAddr,
    ) {
        // the route may be gone after a reload
        let Some(route) = snap.route_by_name(target.route.as_deref()) else {
            return;
        };
        let opts = route_opts(snap, route.sni);

        log::info!(
            "[udp]new association {} => {} (route: {}) as {}, resumed",
            laddr,
            route.raddr,
            target.route.as_deref().unwrap_or("default"),
            target.addr
        );

        sticky.put(&laddr, target.clone());
        send_flow(snap, shared, flow, laddr, &target, &opts, local_addr).await;
    }

    async fn send_flow(
        snap: &Arc<Snapshot>,
        shared: &Arc<Shared>,
        flow: PendingFlow,
        laddr: SocketAddr,
        target: &Target,
        opts: &ConnectOpts,
        local_addr: SocketAddr,
    ) {
        let (rsock, replied) = match open_association(shared, snap, laddr, target, opts, true) {
            Ok(x) => x,
            Err(e) => return log::error!("[udp]{} => {}, failed to associate: {}", laddr, target.addr, e),
        };

        if let Err(e) = send_buffered(&rsock, target.addr, &flow.datagrams, opts, laddr, local_addr, &replied).await {
            log::warn!("[udp]{} => {}, failed to send: {}", laddr, target.addr, e);
        }
    }

    /// Endpoint connection options with route overrides.
    fn route_opts(snap: &Snapshot, sni: Option<&crate::sni::SniRoute>) -> ConnectOpts {
        let mut opts = snap.endpoint.conn_opts.clone();
        if let Some(sni) = sni {
            sni.apply_conn_opts(&mut opts);
        }
        opts
    }

    pub enum Decision {
        Sniffed(Option<String>),
        /// Not sniffable: the sticky route, or the default route.
        Fallback,
    }

    pub struct PendingFlow {
        pub deadline: Option<Instant>,
        pub datagrams: Vec<Vec<u8>>,
        bytes: usize,
        overflowed: bool,
        sniffer: quic::Sniffer,
        state: quic::Sniff,
    }

    impl PendingFlow {
        pub fn new(timeout: usize) -> Self {
            Self {
                deadline: match timeout {
                    0 => None,
                    x => Some(Instant::now() + Duration::from_secs(x as u64)),
                },
                datagrams: Vec::new(),
                bytes: 0,
                overflowed: false,
                sniffer: quic::Sniffer::new(),
                state: quic::Sniff::Pending,
            }
        }

        fn from_packets(pkts: &[Packet]) -> Self {
            let mut flow = Self::new(0);
            flow.datagrams = pkts.iter().map(|x| x.data().to_vec()).collect();
            flow
        }

        fn push(&mut self, datagram: &[u8]) {
            if self.overflowed && self.datagrams.len() > MAX_PENDING_DATAGRAMS {
                return;
            }

            if self.datagrams.len() >= MAX_PENDING_DATAGRAMS || self.bytes + datagram.len() > MAX_PENDING_BYTES {
                self.overflowed = true;
            }

            self.datagrams.push(datagram.to_vec());
            self.bytes += datagram.len();

            if self.state == quic::Sniff::Pending {
                self.state = self.sniffer.feed(datagram);
            }
        }

        fn decision(&self) -> Option<Decision> {
            match &self.state {
                quic::Sniff::Complete(server_name) => Some(Decision::Sniffed(server_name.clone())),
                quic::Sniff::NotQuic => Some(Decision::Fallback),
                quic::Sniff::Pending if self.overflowed => Some(Decision::Fallback),
                quic::Sniff::Pending => None,
            }
        }
    }

    const STICKY_TTL: Duration = Duration::from_secs(600);
    const STICKY_CAP: usize = 65536;

    /// Target selected by sni sniffing, kept sticky per client address.
    pub struct StickyCache {
        map: HashMap<SocketAddr, (Target, StdInstant)>,
    }

    impl StickyCache {
        pub fn new() -> Self {
            Self { map: HashMap::new() }
        }

        pub fn get(&mut self, addr: &SocketAddr) -> Option<Target> {
            let now = StdInstant::now();

            match self.map.get_mut(addr) {
                Some((target, seen)) if now.duration_since(*seen) < STICKY_TTL && target.valid() => {
                    *seen = now;
                    Some(target.clone())
                }
                Some(_) => {
                    self.map.remove(addr);
                    None
                }
                None => None,
            }
        }

        pub fn touch(&mut self, addr: &SocketAddr) {
            if let Some((_, seen)) = self.map.get_mut(addr) {
                *seen = StdInstant::now();
            }
        }

        pub fn put(&mut self, addr: &SocketAddr, target: Target) {
            let now = StdInstant::now();

            if self.map.len() >= STICKY_CAP && !self.map.contains_key(addr) {
                self.map
                    .retain(|_, (target, seen)| now.duration_since(*seen) < STICKY_TTL && target.valid());

                while self.map.len() >= STICKY_CAP {
                    let Some(victim) = self.map.keys().next().copied() else {
                        break;
                    };
                    self.map.remove(&victim);
                }
            }

            self.map.insert(*addr, (target, now));
        }
    }

    const CID_TTL: Duration = Duration::from_secs(900);
    const CID_REFRESH: Duration = Duration::from_secs(60);
    const CID_CAP: usize = 131072;

    /// Quic connection ids chosen by remotes, mapped to the remote. Lets a
    /// client keep its connection when its address changes.
    pub struct CidTable(Mutex<CidInner>);

    struct CidInner {
        map: HashMap<Box<[u8]>, (Target, StdInstant)>,
        lens: [bool; MAX_CID_LEN + 1],
    }

    impl CidTable {
        pub fn new() -> Self {
            Self(Mutex::new(CidInner {
                map: HashMap::new(),
                lens: [false; MAX_CID_LEN + 1],
            }))
        }

        fn insert(&self, cid: &[u8], target: &Target) {
            let now = StdInstant::now();
            let mut inner = self.0.lock().unwrap();

            if inner.map.len() >= CID_CAP && !inner.map.contains_key(cid) {
                inner
                    .map
                    .retain(|_, (target, seen)| now.duration_since(*seen) < CID_TTL && target.valid());
                if inner.map.len() >= CID_CAP {
                    return;
                }
            }

            inner.lens[cid.len()] = true;
            inner.map.insert(cid.into(), (target.clone(), now));
        }

        fn refresh<'a>(&self, cids: impl Iterator<Item = &'a [u8]>) {
            let now = StdInstant::now();
            let mut inner = self.0.lock().unwrap();
            for cid in cids {
                if let Some((_, seen)) = inner.map.get_mut(cid) {
                    *seen = now;
                }
            }
        }

        /// Find the remote of a short header packet by its destination connection id.
        pub fn lookup(&self, datagram: &[u8]) -> Option<Target> {
            let now = StdInstant::now();
            let inner = self.0.lock().unwrap();

            (1..=MAX_CID_LEN)
                .filter(|&len| inner.lens[len] && datagram.len() > len)
                .find_map(|len| {
                    let (target, seen) = inner.map.get(&datagram[1..1 + len])?;
                    (now.duration_since(*seen) < CID_TTL && target.valid()).then(|| target.clone())
                })
        }
    }

    /// Connection ids learned by one association.
    #[derive(Default)]
    pub struct LearnedCids {
        cids: Vec<Box<[u8]>>,
        refreshed: Option<StdInstant>,
    }

    impl LearnedCids {
        const MAX: usize = 8;

        pub fn learn<'a>(&mut self, table: &CidTable, datagrams: impl Iterator<Item = &'a [u8]>, target: &Target) {
            for scid in datagrams.filter_map(quic::long_header_scid) {
                if self.cids.iter().any(|x| &x[..] == scid) || self.cids.len() >= Self::MAX {
                    continue;
                }
                table.insert(scid, target);
                self.cids.push(scid.into());
            }

            // keep the ids alive while the connection is active
            let now = StdInstant::now();
            if self.refreshed.is_none_or(|x| now.duration_since(x) >= CID_REFRESH) {
                self.refreshed = Some(now);
                table.refresh(self.cids.iter().map(|x| &x[..]));
            }
        }
    }
}
