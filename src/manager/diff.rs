//! Compare endpoint configs, rule by rule.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use serde_json::Value;

use realm_core::sni::DEFAULT_TIMEOUT;

use crate::conf::EndpointConf;

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Add(SocketAddr),
    Remove(SocketAddr),
    /// Non-route options changed, the endpoint is restarted.
    Restart(SocketAddr),
    /// Only routes changed, replaced in place.
    Update { laddr: SocketAddr, routes: Vec<RouteChange> },
}

#[derive(Debug, PartialEq, Eq)]
pub enum RouteChange {
    Default { old: String, new: String },
    /// An sni route whose target (or its options) changed.
    Changed { name: String, old: String, new: String },
    Added { name: String, new: String },
    Removed { name: String, old: String },
    Timeout { old: usize, new: usize },
}

impl RouteChange {
    /// A change log line, `what` describes the endpoint.
    pub fn describe(&self, what: &str) -> String {
        match self {
            RouteChange::Default { old, new } => format!("{} 规则变化 ({} -> {})，已更新", what, old, new),
            RouteChange::Changed { name, old, new } if old == new => {
                format!("{} SNI {} 参数变化 ({})，已更新", what, name, new)
            }
            RouteChange::Changed { name, old, new } => {
                format!("{} SNI {} 规则变化 ({} -> {})，已更新", what, name, old, new)
            }
            RouteChange::Added { name, new } => {
                format!("{} SNI {} 规则变化 (无 -> {})，已更新", what, name, new)
            }
            RouteChange::Removed { name, .. } => format!("{} SNI {} 规则失效，已清除", what, name),
            RouteChange::Timeout { old, new } => {
                format!("{} sni_timeout 变化 ({}s -> {}s)，已更新", what, old, new)
            }
        }
    }
}

pub fn diff(old: &BTreeMap<SocketAddr, &EndpointConf>, new: &BTreeMap<SocketAddr, &EndpointConf>) -> Vec<Change> {
    let mut changes: Vec<Change> = old
        .keys()
        .filter(|x| !new.contains_key(x))
        .map(|x| Change::Remove(*x))
        .collect();

    for (laddr, new) in new {
        let Some(old) = old.get(laddr) else {
            changes.push(Change::Add(*laddr));
            continue;
        };

        if static_part(old) != static_part(new) {
            changes.push(Change::Restart(*laddr));
            continue;
        }

        let routes = route_changes(old, new);
        if !routes.is_empty() {
            changes.push(Change::Update { laddr: *laddr, routes });
        }
    }

    changes
}

/// Options that require restarting the endpoint when changed.
fn static_part(conf: &EndpointConf) -> Value {
    let mut value = serde_json::to_value(conf).unwrap_or_default();
    if let Some(map) = value.as_object_mut() {
        map.remove("listen");
        map.remove("remote");
        map.remove("sni");
        map.remove("sni_timeout");
        // switching sni routing on or off changes how connections are handled
        map.insert("sni_enabled".into(), Value::Bool(conf.sni.is_some()));
    }
    value
}

/// Sni routes by lowercase name: (remote, full target).
fn sni_routes(conf: &EndpointConf) -> BTreeMap<String, (String, Value)> {
    conf.sni
        .iter()
        .flatten()
        .map(|(name, target)| {
            let full = serde_json::to_value(target).unwrap_or_default();
            (name.to_ascii_lowercase(), (target.remote().to_string(), full))
        })
        .collect()
}

fn route_changes(old: &EndpointConf, new: &EndpointConf) -> Vec<RouteChange> {
    let mut changes = Vec::new();

    if old.remote != new.remote {
        changes.push(RouteChange::Default {
            old: old.remote.clone(),
            new: new.remote.clone(),
        });
    }

    let (old_routes, new_routes) = (sni_routes(old), sni_routes(new));

    for (name, (remote, full)) in new_routes.iter() {
        match old_routes.get(name) {
            None => changes.push(RouteChange::Added {
                name: name.clone(),
                new: remote.clone(),
            }),
            Some((old_remote, old_full)) if old_full != full => changes.push(RouteChange::Changed {
                name: name.clone(),
                old: old_remote.clone(),
                new: remote.clone(),
            }),
            Some(_) => {}
        }
    }

    for (name, (remote, _)) in old_routes.iter() {
        if !new_routes.contains_key(name) {
            changes.push(RouteChange::Removed {
                name: name.clone(),
                old: remote.clone(),
            });
        }
    }

    let timeout = |x: &EndpointConf| x.sni_timeout.unwrap_or(DEFAULT_TIMEOUT);
    if timeout(old) != timeout(new) {
        changes.push(RouteChange::Timeout {
            old: timeout(old),
            new: timeout(new),
        });
    }

    changes
}
