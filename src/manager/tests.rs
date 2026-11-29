use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::diff::{diff, Change, RouteChange};
use super::*;

fn parse(conf: &str) -> BTreeMap<SocketAddr, EndpointConf> {
    let mut full = FullConf::from_conf_str(conf).unwrap();
    full.apply_global_opts();
    full.endpoints
        .into_iter()
        .map(|x| (x.listen_addr().unwrap(), x))
        .collect()
}

fn changes(old: &str, new: &str) -> Vec<Change> {
    let (old, new) = (parse(old), parse(new));
    diff(
        &old.iter().map(|(k, v)| (*k, v)).collect(),
        &new.iter().map(|(k, v)| (*k, v)).collect(),
    )
}

#[test]
fn diff_rules() {
    let base = r#"
[[endpoints]]
listen = "0.0.0.0:1001"
remote = "1.1.1.1:1001"

[[endpoints]]
listen = "0.0.0.0:1002"
remote = "2.2.2.2:1002"

[[endpoints]]
listen = "0.0.0.0:443"
remote = "meeting.tencent.com:443"
[endpoints.sni]
"a.test" = "10.0.0.1:1"
"b.test" = "10.0.0.2:2"
"c.test" = "10.0.0.3:3"
"#;

    // unchanged
    assert!(changes(base, base).is_empty());

    let new = r#"
[[endpoints]]
listen = "0.0.0.0:1001"
remote = "1.1.1.1:1001"

[[endpoints]]
listen = "0.0.0.0:1002"
remote = "9.9.9.9:1002"

[[endpoints]]
listen = "0.0.0.0:1003"
remote = "3.3.3.3:1003"

[[endpoints]]
listen = "0.0.0.0:443"
remote = "meeting.tencent.com:443"
sni_timeout = 3
[endpoints.sni]
"A.test" = "10.0.0.1:1"
"b.test" = { remote = "10.0.0.2:2", through = "10.0.0.9" }
"d.test" = "10.0.0.4:4"
"#;

    let p = |port: u16| -> SocketAddr { format!("0.0.0.0:{}", port).parse().unwrap() };
    assert_eq!(
        changes(base, new),
        vec![
            Change::Update {
                laddr: p(443),
                routes: vec![
                    RouteChange::Changed {
                        name: "b.test".into(),
                        old: "10.0.0.2:2".into(),
                        new: "10.0.0.2:2".into()
                    },
                    RouteChange::Added {
                        name: "d.test".into(),
                        new: "10.0.0.4:4".into()
                    },
                    RouteChange::Removed {
                        name: "c.test".into(),
                        old: "10.0.0.3:3".into()
                    },
                    RouteChange::Timeout { old: 5, new: 3 },
                ]
            },
            Change::Update {
                laddr: p(1002),
                routes: vec![RouteChange::Default {
                    old: "2.2.2.2:1002".into(),
                    new: "9.9.9.9:1002".into()
                }]
            },
            Change::Add(p(1003)),
        ]
    );

    // non-route options restart the endpoint, removed endpoints come first
    let new = r#"
[[endpoints]]
listen = "0.0.0.0:1001"
remote = "1.1.1.1:1001"
[endpoints.network]
use_udp = true

[[endpoints]]
listen = "0.0.0.0:443"
remote = "meeting.tencent.com:443"
[endpoints.sni]
"a.test" = "10.0.0.1:1"
"b.test" = "10.0.0.2:2"
"c.test" = "10.0.0.3:3"
"#;
    assert_eq!(
        changes(base, new),
        vec![Change::Remove(p(1002)), Change::Restart(p(1001))]
    );

    // global options apply to every endpoint
    let new = format!("[network]\ntcp_timeout = 9\n{}", base);
    assert_eq!(changes(base, &new).len(), 3);
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("realm-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn tcp_backend(id: u8) -> SocketAddr {
    let lis = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = lis.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let (mut stream, _) = lis.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 || stream.write_all(&[id]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    addr
}

async fn ask(stream: &mut TcpStream) -> std::io::Result<u8> {
    stream.write_all(b"x").await?;
    let mut buf = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await??;
    if n == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(buf[0])
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(dir: &TempDir, rules: &[(u16, SocketAddr)]) -> String {
    let mut conf = format!(
        "[reload]\nwatch_interval = 0\nddns_interval = 0\nchange_log = {:?}\nddns_log = \"off\"\n",
        dir.0.join("change.log").to_string_lossy()
    );
    for (port, remote) in rules {
        conf += &format!(
            "\n[[endpoints]]\nlisten = \"127.0.0.1:{}\"\nremote = \"{}\"\n",
            port, remote
        );
    }
    conf
}

#[tokio::test]
async fn reload_touches_only_changed_rules() {
    let dir = TempDir::new("reload");
    let path = dir.0.join("config.toml");

    let (b1, b2, b3) = (tcp_backend(1).await, tcp_backend(2).await, tcp_backend(3).await);
    let (p1, p2, p3) = (free_port(), free_port(), free_port());
    let addr = |port: u16| -> SocketAddr { format!("127.0.0.1:{}", port).parse().unwrap() };

    std::fs::write(&path, config(&dir, &[(p1, b1), (p2, b2)])).unwrap();

    let path_s = path.to_string_lossy().into_owned();
    let mut manager = Manager::new(Some(path_s.clone()), CmdOverride::default());
    let prepared = prepare(FullConf::try_from_conf_file(&path_s).unwrap(), &CmdOverride::default()).unwrap();
    manager.start(prepared).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut c1 = TcpStream::connect(addr(p1)).await.unwrap();
    let mut c2 = TcpStream::connect(addr(p2)).await.unwrap();
    assert_eq!(ask(&mut c1).await.unwrap(), 1);
    assert_eq!(ask(&mut c2).await.unwrap(), 2);

    // change port 2, add port 3
    std::fs::write(&path, config(&dir, &[(p1, b1), (p2, b3), (p3, b3)])).unwrap();
    manager.reload_now().await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(ask(&mut c1).await.unwrap(), 1, "unchanged rule must keep its connection");
    assert!(ask(&mut c2).await.is_err(), "changed rule must close its connection");
    let mut c2 = TcpStream::connect(addr(p2)).await.unwrap();
    assert_eq!(ask(&mut c2).await.unwrap(), 3);
    let mut c3 = TcpStream::connect(addr(p3)).await.unwrap();
    assert_eq!(ask(&mut c3).await.unwrap(), 3);

    // an invalid config is not applied
    std::fs::write(&path, "[[endpoints]]\nlisten = \"oops\"\nremote = \"1.1.1.1:1\"\n").unwrap();
    manager.reload_now().await;
    assert_eq!(ask(&mut c1).await.unwrap(), 1);

    // remove port 2: only its connections are closed, the port is released
    std::fs::write(&path, config(&dir, &[(p1, b1), (p3, b3)])).unwrap();
    manager.reload_now().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(ask(&mut c1).await.unwrap(), 1);
    assert_eq!(ask(&mut c3).await.unwrap(), 3);
    assert!(ask(&mut c2).await.is_err());
    TcpListener::bind(addr(p2)).await.unwrap();

    // reload without changes
    manager.reload_now().await;

    let log = std::fs::read_to_string(dir.0.join("change.log")).unwrap();
    let lines: Vec<&str> = log.lines().map(|x| x.split_once("] ").unwrap().1).collect();
    assert_eq!(
        lines,
        vec![
            format!("监听 127.0.0.1:{} 规则变化 (无 -> {})，已更新", p1, b1),
            format!("监听 127.0.0.1:{} 规则变化 (无 -> {})，已更新", p2, b2),
            "realm 启动，共加载 2 个端口规则".to_string(),
            format!("监听 127.0.0.1:{} 规则变化 ({} -> {})，已更新", p2, b2, b3),
            format!("监听 127.0.0.1:{} 规则变化 (无 -> {})，已更新", p3, b3),
            "配置文件有误，未生效，保留旧配置: 监听地址无效: oops".to_string(),
            format!("监听 127.0.0.1:{} 规则失效，已清除", p2),
            "手动重载：规则无变化".to_string(),
        ]
    );
}

#[tokio::test]
async fn watch_applies_stable_content() {
    let dir = TempDir::new("watch");
    let path = dir.0.join("config.toml");

    let (b1, b2) = (tcp_backend(1).await, tcp_backend(2).await);
    let p1 = free_port();
    let addr: SocketAddr = format!("127.0.0.1:{}", p1).parse().unwrap();

    std::fs::write(&path, config(&dir, &[(p1, b1)])).unwrap();
    let path_s = path.to_string_lossy().into_owned();
    let mut manager = Manager::new(Some(path_s.clone()), CmdOverride::default());
    let prepared = prepare(FullConf::try_from_conf_file(&path_s).unwrap(), &CmdOverride::default()).unwrap();
    manager.start(prepared).await;

    std::fs::write(&path, config(&dir, &[(p1, b2)])).unwrap();

    // the first check only notices the change
    manager.watch().await;
    let mut c = TcpStream::connect(addr).await.unwrap();
    assert_eq!(ask(&mut c).await.unwrap(), 1);

    // applied once the content is unchanged on the next check
    manager.watch().await;
    let mut c = TcpStream::connect(addr).await.unwrap();
    assert_eq!(ask(&mut c).await.unwrap(), 2);
}
