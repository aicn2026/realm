use serde::{Serialize, Deserialize};

#[cfg(unix)]
const DEFAULT_CHANGE_LOG: &str = "/var/log/realm/change.log";
#[cfg(unix)]
const DEFAULT_DDNS_LOG: &str = "/var/log/realm/ddns_change.log";
#[cfg(not(unix))]
const DEFAULT_CHANGE_LOG: &str = "realm_change.log";
#[cfg(not(unix))]
const DEFAULT_DDNS_LOG: &str = "realm_ddns_change.log";

const DEFAULT_WATCH_INTERVAL: u64 = 2;
const DEFAULT_DDNS_INTERVAL: u64 = 60;

/// Hot reload, change log and ddns watch options.
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ReloadConf {
    /// Seconds between config file checks, 0 disables automatic reload
    /// (SIGHUP still works).
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_interval: Option<u64>,

    /// Seconds between re-resolving domain remotes, 0 disables the ddns watch.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ddns_interval: Option<u64>,

    /// Rule change log, "off" to disable.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_log: Option<String>,

    /// Ddns change log, "off" to disable.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ddns_log: Option<String>,
}

impl ReloadConf {
    pub fn is_empty(&self) -> bool {
        crate::empty![self => watch_interval, ddns_interval, change_log, ddns_log]
    }

    pub fn watch_interval(&self) -> u64 {
        self.watch_interval.unwrap_or(DEFAULT_WATCH_INTERVAL)
    }

    pub fn ddns_interval(&self) -> u64 {
        self.ddns_interval.unwrap_or(DEFAULT_DDNS_INTERVAL)
    }

    pub fn change_log(&self) -> Option<&str> {
        Self::path(&self.change_log, DEFAULT_CHANGE_LOG)
    }

    pub fn ddns_log(&self) -> Option<&str> {
        Self::path(&self.ddns_log, DEFAULT_DDNS_LOG)
    }

    fn path<'a>(x: &'a Option<String>, default: &'a str) -> Option<&'a str> {
        match x.as_deref() {
            Some("off") => None,
            Some(x) => Some(x),
            None => Some(default),
        }
    }

    pub fn take_field(&mut self, other: &Self) {
        use crate::take;
        let other = other.clone();
        take!(self, watch_interval, other);
        take!(self, ddns_interval, other);
        take!(self, change_log, other);
        take!(self, ddns_log, other);
    }
}
