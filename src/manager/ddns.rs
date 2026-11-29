//! Watch domain remotes, closing connections to stale ips once the record changes.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use futures::future::join_all;

use realm_core::dns::resolve_ip_with;
use realm_core::endpoint::RemoteAddr;
use realm_core::live::LiveEndpoint;

use super::journal::Journal;
use super::label;

struct Record {
    remote: String,
    ips: Vec<IpAddr>,
    failed: bool,
}

/// Key of a route: listen address and sni route name.
type Key = (SocketAddr, Option<String>);

#[derive(Default)]
pub struct DdnsWatch {
    records: HashMap<Key, Record>,
}

impl DdnsWatch {
    pub async fn check(
        &mut self,
        endpoints: impl Iterator<Item = (SocketAddr, Arc<LiveEndpoint>)>,
        change_log: &mut Journal,
        ddns_log: &mut Journal,
    ) {
        // collect domain routes of the current snapshots
        let mut jobs = Vec::new();
        for (laddr, live) in endpoints {
            let snap = live.load();
            let sni = snap.endpoint.sni.is_some();
            for route in snap.routes() {
                let RemoteAddr::DomainName(host, port) = route.raddr else {
                    continue;
                };
                // the fallback of sni routing is usually a cdn domain, whose ips rotate
                if sni && route.name.is_none() {
                    continue;
                }
                let resolver = route
                    .sni
                    .and_then(|x| x.resolver.clone())
                    .or_else(|| snap.endpoint.conn_opts.resolver.clone());

                let key = (laddr, route.name.map(String::from));
                jobs.push((key, host.clone(), *port, resolver, live.clone()));
            }
        }

        let results = join_all(jobs.iter().map(|(_, host, _, resolver, _)| async move {
            resolve_ip_with(host, resolver.as_ref()).await.map(|x| {
                let mut ips: Vec<IpAddr> = x.iter().collect();
                ips.sort();
                ips.dedup();
                ips
            })
        }))
        .await;

        let mut seen = Vec::with_capacity(jobs.len());
        for ((key, host, port, _, live), result) in jobs.into_iter().zip(results) {
            let remote = format!("{}:{}", host, port);
            let what = route_label(&key);

            let record = self.records.get_mut(&key).filter(|x| x.remote == remote);
            match (record, result) {
                // first seen, or the rule changed
                (None, Ok(ips)) => {
                    self.records.insert(key.clone(), Record { remote, ips, failed: false });
                }
                (None, Err(e)) => {
                    change_log.write(&format!("{} 域名 ({}) 解析失败，已跳过: {}", what, host, e));
                    self.records.insert(
                        key.clone(),
                        Record {
                            remote,
                            ips: Vec::new(),
                            failed: true,
                        },
                    );
                }
                (Some(record), Ok(ips)) => {
                    record.failed = false;
                    if !ips.is_empty() && ips != record.ips {
                        if !record.ips.is_empty() {
                            ddns_log.write(&format!(
                                "[DDNS变动] {} | 域名: {} | IP变化: {} -> {}:{}",
                                ddns_label(&key),
                                host,
                                join(&record.ips),
                                join(&ips),
                                port
                            ));
                        }

                        // close connections to the stale ips of this route
                        let snap = live.load();
                        if let Some(route) = snap.route_by_name(key.1.as_deref()) {
                            for ip in record.ips.iter().filter(|x| !ips.contains(x)) {
                                if route.state.cancel_ip(*ip) {
                                    log::info!("[ddns]{}: connections to {} closed", what, ip);
                                }
                            }
                        }
                        record.ips = ips;
                    }
                }
                (Some(record), Err(e)) => {
                    // keep the old ips, only report once
                    if !record.failed {
                        record.failed = true;
                        change_log.write(&format!("{} 域名 ({}) 解析失败，已跳过: {}", what, host, e));
                    }
                }
            }
            seen.push(key);
        }

        self.records.retain(|key, _| seen.contains(key));
    }
}

fn join(ips: &[IpAddr]) -> String {
    ips.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")
}

fn route_label((laddr, name): &Key) -> String {
    match name {
        Some(name) => format!("{} SNI {}", label(laddr), name),
        None => label(laddr),
    }
}

fn ddns_label((laddr, name): &Key) -> String {
    let port = if laddr.ip().is_unspecified() {
        format!("端口: {}", laddr.port())
    } else {
        format!("监听: {}", laddr)
    };
    match name {
        Some(name) => format!("{} | SNI: {}", port, name),
        None => port,
    }
}
