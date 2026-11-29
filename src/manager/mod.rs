//! Endpoint manager: starts endpoints, reloads the config file in place
//! (only changed rules are touched), and watches domain remotes.

mod ddns;
mod diff;
mod journal;

use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::{interval, Interval, MissedTickBehavior};

use realm_core::live::LiveEndpoint;
use realm_core::tcp::serve_tcp;
use realm_core::udp::serve_udp;

use crate::conf::{CmdOverride, Config, EndpointConf, EndpointInfo, FullConf, ReloadConf};

use ddns::DdnsWatch;
use diff::{Change, RouteChange};
use journal::Journal;

/// Describe a listen address: `端口 443`, or `监听 1.2.3.4:443`.
pub(crate) fn label(laddr: &SocketAddr) -> String {
    if laddr.ip().is_unspecified() {
        format!("端口 {}", laddr.port())
    } else {
        format!("监听 {}", laddr)
    }
}

/// Describe the remote(s) of an endpoint config.
fn describe(conf: &EndpointConf) -> String {
    match &conf.sni {
        Some(sni) => format!("SNI 分流 {} 条，兜底 {}", sni.len(), conf.remote),
        None => conf.remote.clone(),
    }
}

struct Entry {
    conf: EndpointConf,
    live: Arc<LiveEndpoint>,
    workers: Vec<JoinHandle<std::io::Result<()>>>,
    /// Failed to start, retried later.
    failed: bool,
}

impl Entry {
    async fn stop(&mut self) {
        self.live.stop();
        for worker in self.workers.drain(..) {
            let abort = worker.abort_handle();
            if tokio::time::timeout(Duration::from_secs(3), worker).await.is_err() {
                abort.abort();
            }
        }
    }

    fn died(&self) -> bool {
        !self.failed && self.workers.iter().any(|x| x.is_finished())
    }
}

/// A validated config: merged endpoint configs and their built endpoints.
pub struct Prepared {
    reload: ReloadConf,
    log: String,
    endpoints: BTreeMap<SocketAddr, (EndpointConf, EndpointInfo)>,
}

/// Merge global options into endpoints, then validate and build them.
pub fn prepare(mut conf: FullConf, cmd_opts: &CmdOverride) -> Result<Prepared, String> {
    conf.apply_global_opts().apply_cmd_opts(cmd_opts.clone());

    let mut endpoints = BTreeMap::new();
    for ep in conf.endpoints {
        let laddr = ep
            .listen_addr()
            .ok_or_else(|| format!("监听地址无效: {}", ep.listen))?;
        if endpoints.contains_key(&laddr) {
            return Err(format!("监听地址重复: {}", ep.listen));
        }

        let built = catch_unwind(AssertUnwindSafe(|| ep.clone().build()))
            .map_err(|e| format!("{} 配置无效: {}", label(&laddr), panic_message(&e)))?;
        endpoints.insert(laddr, (ep, built));
    }

    Ok(Prepared {
        reload: conf.reload,
        log: serde_json::to_string(&conf.log).unwrap_or_default(),
        endpoints,
    })
}

fn panic_message(e: &Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<String>()
        .cloned()
        .or_else(|| e.downcast_ref::<&str>().map(|x| x.to_string()))
        .unwrap_or_else(|| "unknown error".to_string())
}

fn start(info: EndpointInfo) -> Result<(Arc<LiveEndpoint>, Vec<JoinHandle<std::io::Result<()>>>), String> {
    let EndpointInfo {
        no_tcp,
        use_udp,
        endpoint,
    } = info;
    let live = LiveEndpoint::new(endpoint);
    let mut workers = Vec::new();

    let fail = |live: &LiveEndpoint, workers: &mut Vec<JoinHandle<_>>, what: &str, e: std::io::Error| {
        live.stop();
        workers.iter().for_each(JoinHandle::abort);
        format!("{} 绑定失败: {}", what, e)
    };

    if use_udp {
        match serve_udp(live.clone()) {
            Ok(x) => workers.push(tokio::spawn(x)),
            Err(e) => return Err(fail(&live, &mut workers, "UDP", e)),
        }
    }

    if !no_tcp {
        match serve_tcp(live.clone()) {
            Ok(x) => workers.push(tokio::spawn(x)),
            Err(e) => return Err(fail(&live, &mut workers, "TCP", e)),
        }
    }

    Ok((live, workers))
}

pub struct Manager {
    conf_path: Option<String>,
    cmd_opts: CmdOverride,
    endpoints: BTreeMap<SocketAddr, Entry>,
    reload: ReloadConf,
    log: String,
    /// Hash of the applied config files.
    applied: u64,
    /// Hash of changed config files, applied once stable.
    candidate: Option<u64>,
    change_log: Journal,
    ddns_log: Journal,
    ddns: DdnsWatch,
}

impl Manager {
    /// `conf_path`: the config file (or directory) to reload, `None` disables reloading.
    pub fn new(conf_path: Option<String>, cmd_opts: CmdOverride) -> Self {
        Self {
            conf_path,
            cmd_opts,
            endpoints: BTreeMap::new(),
            reload: ReloadConf::default(),
            log: String::new(),
            applied: 0,
            candidate: None,
            change_log: Journal::new(None),
            ddns_log: Journal::new(None),
            ddns: DdnsWatch::default(),
        }
    }

    fn set_reload_conf(&mut self, reload: ReloadConf) {
        self.change_log.set_path(reload.change_log());
        self.ddns_log.set_path(reload.ddns_log());
        self.reload = reload;
    }

    /// Start all endpoints of the initial config.
    pub async fn start(&mut self, prepared: Prepared) {
        self.applied = self.read_files().map_or(0, |(hash, _)| hash);
        self.set_reload_conf(prepared.reload.clone());
        self.log = prepared.log.clone();

        let total = prepared.endpoints.len();
        let mut failed = 0;
        for (laddr, (conf, info)) in prepared.endpoints {
            println!("inited: {}", info.endpoint);
            if !self.add(laddr, conf, info, true) {
                failed += 1;
            }
        }

        let msg = match failed {
            0 => format!("realm 启动，共加载 {} 个端口规则", total),
            n => format!("realm 启动，共加载 {} 个端口规则，其中 {} 个启动失败", total, n),
        };
        self.change_log.write(&msg);
    }

    /// Start an endpoint, returns whether it succeeded.
    ///
    /// When `log_added` is true, write iptables-style lines:
    /// `端口 X 规则变化 (无 -> target)，已更新`
    fn add(&mut self, laddr: SocketAddr, conf: EndpointConf, info: EndpointInfo, log_added: bool) -> bool {
        let what = label(&laddr);
        let endpoint = info.endpoint.clone();

        let (entry, ok) = match start(info) {
            Ok((live, workers)) => {
                if log_added {
                    self.log_rule_added(&what, &conf);
                }
                (
                    Entry {
                        conf,
                        live,
                        workers,
                        failed: false,
                    },
                    true,
                )
            }
            Err(e) => {
                self.change_log.write(&format!("{} 启动失败 ({})，将自动重试", what, e));
                (
                    Entry {
                        conf,
                        live: LiveEndpoint::new(endpoint),
                        workers: Vec::new(),
                        failed: true,
                    },
                    false,
                )
            }
        };

        self.endpoints.insert(laddr, entry);
        ok
    }

    /// First load / newly added rules, same wording as the old iptables script.
    fn log_rule_added(&mut self, what: &str, conf: &EndpointConf) {
        match &conf.sni {
            None => {
                self.change_log
                    .write(&format!("{} 规则变化 (无 -> {})，已更新", what, conf.remote));
            }
            Some(sni) => {
                self.change_log
                    .write(&format!("{} 规则变化 (无 -> 兜底 {})，已更新", what, conf.remote));
                for (name, target) in sni {
                    self.change_log.write(&format!(
                        "{} SNI {} 规则变化 (无 -> {})，已更新",
                        what,
                        name.to_ascii_lowercase(),
                        target.remote()
                    ));
                }
            }
        }
    }

    /// Restart an endpoint in place, returns whether it succeeded.
    async fn restart(&mut self, laddr: SocketAddr, conf: EndpointConf, info: EndpointInfo) -> Result<(), String> {
        if let Some(mut old) = self.endpoints.remove(&laddr) {
            old.stop().await;
        }

        let endpoint = info.endpoint.clone();
        match start(info) {
            Ok((live, workers)) => {
                self.endpoints.insert(
                    laddr,
                    Entry {
                        conf,
                        live,
                        workers,
                        failed: false,
                    },
                );
                Ok(())
            }
            Err(e) => {
                self.endpoints.insert(
                    laddr,
                    Entry {
                        conf,
                        live: LiveEndpoint::new(endpoint),
                        workers: Vec::new(),
                        failed: true,
                    },
                );
                Err(e)
            }
        }
    }

    fn read_files(&self) -> Option<(u64, Vec<(String, String)>)> {
        let path = self.conf_path.as_deref()?;
        let files = FullConf::read_conf_files(path).ok()?;

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        files.hash(&mut hasher);
        Some((hasher.finish(), files))
    }

    /// Check the config files, applying them once the content is stable
    /// (unchanged between two checks, so a half-written file is not applied).
    async fn watch(&mut self) {
        let Some((hash, files)) = self.read_files() else {
            return;
        };

        if hash == self.applied {
            self.candidate = None;
            return;
        }

        if self.candidate != Some(hash) {
            self.candidate = Some(hash);
            return;
        }

        self.candidate = None;
        self.applied = hash;
        self.apply(&files, false).await;
    }

    /// Reload now, requested by SIGHUP.
    pub async fn reload_now(&mut self) {
        let Some(path) = self.conf_path.clone() else {
            return self.change_log.write("手动重载：realm 不是通过配置文件启动的，无法重载");
        };

        let Some((hash, files)) = self.read_files() else {
            return self
                .change_log
                .write(&format!("手动重载：读取配置文件 {} 失败，保留旧配置", path));
        };

        self.candidate = None;
        self.applied = hash;
        self.apply(&files, true).await;
    }

    async fn apply(&mut self, files: &[(String, String)], manual: bool) {
        let prepared = FullConf::from_conf_files(files)
            .map_err(|e| e.to_string())
            .and_then(|conf| prepare(conf, &self.cmd_opts));

        let prepared = match prepared {
            Ok(x) => x,
            Err(e) => {
                return self
                    .change_log
                    .write(&format!("配置文件有误，未生效，保留旧配置: {}", e))
            }
        };

        if prepared.log != self.log {
            self.log = prepared.log.clone();
            self.change_log.write("[log] 日志设置的修改需要重启 realm 才能生效");
        }
        if prepared.reload != self.reload {
            self.set_reload_conf(prepared.reload.clone());
        }

        let changed = self.apply_endpoints(prepared).await;
        if manual && changed == 0 {
            self.change_log.write("手动重载：规则无变化");
        }
    }

    /// Apply endpoint changes, returns the number of changes.
    async fn apply_endpoints(&mut self, prepared: Prepared) -> usize {
        let old: BTreeMap<SocketAddr, &EndpointConf> = self.endpoints.iter().map(|(k, v)| (*k, &v.conf)).collect();
        let new: BTreeMap<SocketAddr, &EndpointConf> =
            prepared.endpoints.iter().map(|(k, (conf, _))| (*k, conf)).collect();
        let changes = diff::diff(&old, &new);
        let count = changes.len();

        let mut prepared = prepared.endpoints;

        // stop removed endpoints first, so that their addresses can be reused
        for change in changes.iter() {
            if let Change::Remove(laddr) = change {
                if let Some(mut entry) = self.endpoints.remove(laddr) {
                    entry.stop().await;
                }
                self.change_log.write(&format!("{} 规则失效，已清除", label(laddr)));
            }
        }

        for change in changes {
            match change {
                Change::Remove(_) => {}
                Change::Add(laddr) => {
                    let (conf, info) = prepared.remove(&laddr).unwrap();
                    self.add(laddr, conf, info, true);
                }
                Change::Restart(laddr) => {
                    let (conf, info) = prepared.remove(&laddr).unwrap();
                    let desc = describe(&conf);
                    match self.restart(laddr, conf, info).await {
                        Ok(()) => self
                            .change_log
                            .write(&format!("{} 参数变化 ({})，已重启该端口", label(&laddr), desc)),
                        Err(e) => self
                            .change_log
                            .write(&format!("{} 参数变化，重启失败 ({})，将自动重试", label(&laddr), e)),
                    }
                }
                Change::Update { laddr, routes } => {
                    let (conf, info) = prepared.remove(&laddr).unwrap();
                    let entry = self.endpoints.get_mut(&laddr).unwrap();

                    let default_changed = routes.iter().any(|x| matches!(x, RouteChange::Default { .. }));
                    let names: HashSet<String> = routes
                        .iter()
                        .filter_map(|x| match x {
                            RouteChange::Changed { name, .. } => Some(name.clone()),
                            _ => None,
                        })
                        .collect();

                    entry.live.update(info.endpoint, default_changed, |x| names.contains(x));
                    entry.conf = conf;

                    let what = label(&laddr);
                    for route in routes {
                        self.change_log.write(&route.describe(&what));
                    }
                }
            }
        }

        count
    }

    /// Restart endpoints that failed to start, or stopped unexpectedly.
    async fn heal(&mut self) {
        let broken: Vec<SocketAddr> = self
            .endpoints
            .iter()
            .filter(|(_, x)| x.failed || x.died())
            .map(|(k, _)| *k)
            .collect();

        for laddr in broken {
            let entry = self.endpoints.get(&laddr).unwrap();
            let was_failed = entry.failed;
            let conf = entry.conf.clone();

            let info = match catch_unwind(AssertUnwindSafe(|| conf.clone().build())) {
                Ok(x) => x,
                Err(_) => continue,
            };

            let res = self.restart(laddr, conf, info).await;
            match (was_failed, res) {
                (true, Ok(())) => self.change_log.write(&format!("{} 启动成功", label(&laddr))),
                (true, Err(_)) => {}
                (false, Ok(())) => self
                    .change_log
                    .write(&format!("{} 意外停止，已自动重启", label(&laddr))),
                (false, Err(e)) => self
                    .change_log
                    .write(&format!("{} 意外停止，重启失败 ({})，将自动重试", label(&laddr), e)),
            }
        }
    }

    async fn check_ddns(&mut self) {
        let endpoints: Vec<_> = self
            .endpoints
            .iter()
            .filter(|(_, x)| !x.failed)
            .map(|(k, v)| (*k, v.live.clone()))
            .collect();

        self.ddns
            .check(endpoints.into_iter(), &mut self.change_log, &mut self.ddns_log)
            .await;
    }

    /// Run forever: watch the config file, SIGHUP and domain remotes.
    pub async fn run(mut self) {
        #[cfg(unix)]
        let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .map_err(|e| eprintln!("failed to listen SIGHUP: {}", e))
            .ok();

        let mut watch = ticker(self.reload.watch_interval());
        let mut ddns = ticker(self.reload.ddns_interval());
        let mut heal = ticker(HEAL_INTERVAL);
        let mut intervals = (self.reload.watch_interval(), self.reload.ddns_interval());

        loop {
            #[cfg(unix)]
            let hangup = async {
                match sighup.as_mut() {
                    Some(x) => x.recv().await,
                    None => std::future::pending().await,
                }
            };
            #[cfg(not(unix))]
            let hangup = std::future::pending::<Option<()>>();

            tokio::select! {
                _ = hangup => self.reload_now().await,
                _ = tick(&mut watch) => self.watch().await,
                _ = tick(&mut heal) => self.heal().await,
                _ = tick(&mut ddns) => self.check_ddns().await,
            }

            let now = (self.reload.watch_interval(), self.reload.ddns_interval());
            if now != intervals {
                intervals = now;
                watch = ticker(now.0);
                ddns = ticker(now.1);
            }
        }
    }
}

/// Seconds between retrying failed (or unexpectedly stopped) endpoints.
const HEAL_INTERVAL: u64 = 5;

/// An interval of `secs`, `None` if disabled.
fn ticker(secs: u64) -> Option<Interval> {
    (secs > 0).then(|| {
        let mut x = interval(Duration::from_secs(secs));
        x.set_missed_tick_behavior(MissedTickBehavior::Delay);
        x
    })
}

async fn tick(x: &mut Option<Interval>) {
    match x {
        Some(x) => {
            x.tick().await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
