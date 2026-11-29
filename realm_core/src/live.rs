//! Live endpoint, whose routes can be replaced at runtime.
//!
//! Every connection or udp association holds a token derived from the route it
//! belongs to (and the remote ip it connects to). Replacing a route cancels only
//! the connections of that route, others are left untouched.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, RwLock};

use crate::cancel::Token;
use crate::endpoint::{Endpoint, RemoteAddr};
use crate::sni::SniRoute;

/// Runtime state of a route.
pub struct RouteState {
    token: Token,
    by_ip: Mutex<HashMap<IpAddr, Token>>,
}

impl RouteState {
    pub fn new(parent: &Token) -> Arc<Self> {
        Arc::new(Self {
            token: parent.child(),
            by_ip: Mutex::new(HashMap::new()),
        })
    }

    /// Token of a connection to the given remote ip.
    pub fn token_for(&self, ip: IpAddr) -> Token {
        let mut by_ip = self.by_ip.lock().unwrap();
        by_ip.entry(ip).or_insert_with(|| self.token.child()).clone()
    }

    /// Close connections to the given remote ip, returns whether any token existed.
    pub fn cancel_ip(&self, ip: IpAddr) -> bool {
        let token = self.by_ip.lock().unwrap().remove(&ip);
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Close all connections of this route.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
}

/// An immutable view of the endpoint routes.
pub struct Snapshot {
    pub endpoint: Endpoint,
    pub default_route: Arc<RouteState>,
    /// Same order as `endpoint.sni.routes`.
    pub sni_routes: Vec<Arc<RouteState>>,
}

/// A selected route of a snapshot.
pub struct Route<'a> {
    /// Sni route name, `None` for the default route.
    pub name: Option<&'a str>,
    pub raddr: &'a RemoteAddr,
    pub sni: Option<&'a SniRoute>,
    pub state: &'a Arc<RouteState>,
}

impl Snapshot {
    /// Find a sni route by its configured name (exact).
    pub fn route_index(&self, name: &str) -> Option<usize> {
        self.endpoint
            .sni
            .as_ref()?
            .routes
            .iter()
            .position(|x| x.server_name == name)
    }

    /// Select the route by index, `None` selects the default route.
    pub fn route(&self, idx: Option<usize>) -> Route<'_> {
        match idx.and_then(|i| Some((self.endpoint.sni.as_ref()?.routes.get(i)?, &self.sni_routes[i]))) {
            Some((sni, state)) => Route {
                name: Some(&sni.server_name),
                raddr: &sni.raddr,
                sni: Some(sni),
                state,
            },
            None => Route {
                name: None,
                raddr: &self.endpoint.raddr,
                sni: None,
                state: &self.default_route,
            },
        }
    }

    /// Select the route by name, `None` selects the default route.
    /// Returns `None` if the named route no longer exists.
    pub fn route_by_name(&self, name: Option<&str>) -> Option<Route<'_>> {
        match name {
            None => Some(self.route(None)),
            Some(name) => self.route_index(name).map(|i| self.route(Some(i))),
        }
    }

    /// Iterate all routes, the default route comes first.
    pub fn routes(&self) -> impl Iterator<Item = Route<'_>> {
        let n = self.sni_routes.len();
        std::iter::once(None)
            .chain((0..n).map(Some))
            .map(move |i| self.route(i))
    }
}

/// An endpoint whose routes can be replaced at runtime.
pub struct LiveEndpoint {
    /// Cancelled when the endpoint is stopped.
    pub token: Token,
    current: RwLock<Arc<Snapshot>>,
}

impl LiveEndpoint {
    pub fn new(endpoint: Endpoint) -> Arc<Self> {
        let token = Token::new();
        let default_route = RouteState::new(&token);
        let sni_routes = Self::sni_names(&endpoint)
            .map(|_| RouteState::new(&token))
            .collect();

        Arc::new(Self {
            current: RwLock::new(Arc::new(Snapshot {
                endpoint,
                default_route,
                sni_routes,
            })),
            token,
        })
    }

    fn sni_names(endpoint: &Endpoint) -> impl Iterator<Item = &str> {
        endpoint
            .sni
            .iter()
            .flat_map(|x| x.routes.iter())
            .map(|x| x.server_name.as_str())
    }

    /// Get the current snapshot.
    pub fn load(&self) -> Arc<Snapshot> {
        self.current.read().unwrap().clone()
    }

    /// Replace routes of this endpoint. Non-route options (listen address,
    /// network options..) must be the same as before.
    ///
    /// Routes not marked as changed keep their connections. Changed and
    /// removed routes have their connections closed.
    pub fn update(&self, endpoint: Endpoint, default_changed: bool, changed: impl Fn(&str) -> bool) {
        let old = self.load();

        let default_route = if default_changed {
            RouteState::new(&self.token)
        } else {
            old.default_route.clone()
        };

        let sni_routes: Vec<Arc<RouteState>> = Self::sni_names(&endpoint)
            .map(|name| match old.route_index(name) {
                Some(i) if !changed(name) => old.sni_routes[i].clone(),
                _ => RouteState::new(&self.token),
            })
            .collect();

        let new = Arc::new(Snapshot {
            endpoint,
            default_route,
            sni_routes,
        });

        *self.current.write().unwrap() = new.clone();

        // close connections of replaced routes, after the new routes are visible
        for state in old.routes().map(|x| x.state) {
            if !new.routes().any(|x| Arc::ptr_eq(x.state, state)) {
                state.cancel();
            }
        }
    }

    /// Stop the endpoint, closing its listener and all connections.
    pub fn stop(&self) {
        self.token.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::{BindOpts, ConnectOpts};
    use crate::sni::SniRoutes;

    fn endpoint(routes: &[(&str, &str)]) -> Endpoint {
        Endpoint {
            laddr: "127.0.0.1:0".parse().unwrap(),
            raddr: RemoteAddr::SocketAddr("127.0.0.1:1".parse().unwrap()),
            bind_opts: BindOpts::default(),
            conn_opts: ConnectOpts::default(),
            extra_raddrs: Vec::new(),
            sni: Some(SniRoutes {
                routes: routes
                    .iter()
                    .map(|(name, addr)| SniRoute {
                        server_name: name.to_string(),
                        raddr: RemoteAddr::SocketAddr(addr.parse().unwrap()),
                        resolver: None,
                        bind_interface: None,
                        bind_address: None,
                    })
                    .collect(),
                timeout: 5,
            }),
        }
    }

    #[test]
    fn update_cancels_only_changed_routes() {
        let live = LiveEndpoint::new(endpoint(&[("a", "127.0.0.1:2"), ("b", "127.0.0.1:3"), ("c", "127.0.0.1:4")]));
        let old = live.load();
        let ip = "127.0.0.1".parse().unwrap();
        let ta = old.route(Some(0)).state.token_for(ip);
        let tb = old.route(Some(1)).state.token_for(ip);
        let tc = old.route(Some(2)).state.token_for(ip);
        let td = old.route(None).state.token_for(ip);

        // b changed, c removed, d added
        live.update(
            endpoint(&[("a", "127.0.0.1:2"), ("b", "127.0.0.1:9"), ("d", "127.0.0.1:5")]),
            false,
            |name| name == "b",
        );

        assert!(!ta.is_cancelled());
        assert!(tb.is_cancelled());
        assert!(tc.is_cancelled());
        assert!(!td.is_cancelled());

        let new = live.load();
        assert!(Arc::ptr_eq(new.route(Some(0)).state, old.route(Some(0)).state));
        assert_eq!(new.route_by_name(Some("b")).unwrap().raddr.to_string(), "127.0.0.1:9");
        assert!(new.route_by_name(Some("c")).is_none());
    }

    #[test]
    fn cancel_ip_only_affects_that_ip() {
        let live = LiveEndpoint::new(endpoint(&[]));
        let snap = live.load();
        let state = snap.route(None).state;
        let a = state.token_for("10.0.0.1".parse().unwrap());
        let b = state.token_for("10.0.0.2".parse().unwrap());

        assert!(state.cancel_ip("10.0.0.1".parse().unwrap()));
        assert!(a.is_cancelled());
        assert!(!b.is_cancelled());

        // new connections to the same ip get a fresh token
        assert!(!state.token_for("10.0.0.1".parse().unwrap()).is_cancelled());
    }

    #[test]
    fn stop_cancels_everything() {
        let live = LiveEndpoint::new(endpoint(&[("a", "127.0.0.1:2")]));
        let t = live.load().route(Some(0)).state.token_for("127.0.0.1".parse().unwrap());
        live.stop();
        assert!(t.is_cancelled());
    }
}
