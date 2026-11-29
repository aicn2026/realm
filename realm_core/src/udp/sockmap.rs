use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::collections::HashMap;

use tokio::net::UdpSocket;

pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|x| x.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct Assoc {
    socket: Arc<UdpSocket>,
    raddr: SocketAddr,
    activity: Arc<AtomicU64>,
    replied: Arc<AtomicBool>,
}

pub struct SockMap(RwLock<HashMap<SocketAddr, Assoc>>);

impl SockMap {
    pub fn new() -> Self {
        Self(RwLock::new(HashMap::new()))
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.read().unwrap().len()
    }

    #[inline]
    pub fn find(&self, addr: &SocketAddr) -> Option<(Arc<UdpSocket>, SocketAddr, Arc<AtomicBool>)> {
        let sockmap = self.0.read().unwrap();

        sockmap
            .get(addr)
            .map(|x| (x.socket.clone(), x.raddr, x.replied.clone()))
    }

    #[inline]
    pub fn insert(
        &self,
        addr: SocketAddr,
        socket: Arc<UdpSocket>,
        raddr: SocketAddr,
    ) -> (Arc<AtomicU64>, Arc<AtomicBool>) {
        let mut sockmap = self.0.write().unwrap();

        let activity = Arc::new(AtomicU64::new(now_millis()));
        let replied = Arc::new(AtomicBool::new(false));

        let _ = sockmap.insert(
            addr,
            Assoc {
                socket,
                raddr,
                activity: activity.clone(),
                replied: replied.clone(),
            },
        );

        (activity, replied)
    }

    /// Mark client activity of an association.
    #[inline]
    pub fn touch(&self, addr: &SocketAddr) {
        let sockmap = self.0.read().unwrap();

        if let Some(x) = sockmap.get(addr) {
            x.activity.store(now_millis(), Ordering::Relaxed);
        }
    }

    /// Mark that the remote side has replied at least once.
    #[inline]
    pub fn mark_replied(&self, addr: &SocketAddr) {
        let sockmap = self.0.read().unwrap();

        if let Some(x) = sockmap.get(addr) {
            x.replied.store(true, Ordering::Relaxed);
        }
    }

    /// Remove the association of `addr`, only if it still uses `socket`.
    #[inline]
    pub fn remove(&self, addr: &SocketAddr, socket: &Arc<UdpSocket>) {
        let mut sockmap = self.0.write().unwrap();

        if sockmap.get(addr).is_some_and(|x| Arc::ptr_eq(&x.socket, socket)) {
            let _ = sockmap.remove(addr);
        }
    }
}
