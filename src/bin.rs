use std::env;
use cfg_if::cfg_if;

use realm::cmd;
use realm::conf::{CmdOverride, Config, FullConf, LogConf, DnsConf};
use realm::manager::{self, Manager};
use realm::ENV_CONFIG;

cfg_if! {
    if #[cfg(feature = "mi-malloc")] {
        use mimalloc::MiMalloc;
        #[global_allocator]
        static GLOBAL: MiMalloc = MiMalloc;
    } else if #[cfg(all(feature = "jemalloc", not(target_env = "msvc")))] {
        use jemallocator::Jemalloc;
        #[global_allocator]
        static GLOBAL: Jemalloc = Jemalloc;
    } else if #[cfg(all(feature = "page-alloc", unix))] {
        use mmap_allocator::MmapAllocator;
        #[global_allocator]
        static GLOBAL: MmapAllocator = MmapAllocator::new();
    }
}

fn main() {
    // the config file (or directory) is reloaded at runtime, others are not
    let (conf, conf_path, opts) = 'blk: {
        if let Ok(conf_str) = env::var(ENV_CONFIG) {
            if let Ok(conf) = FullConf::from_conf_str(&conf_str) {
                break 'blk (conf, None, CmdOverride::default());
            }
        };

        use cmd::CmdInput;
        match cmd::scan() {
            CmdInput::Endpoint(ep, opts) => {
                let mut conf = FullConf::default();
                conf.add_endpoint(ep);
                (conf, None, opts)
            }
            CmdInput::Config(path, opts) => (FullConf::from_conf_file(&path), Some(path), opts),
            CmdInput::None => std::process::exit(0),
        }
    };

    start_from_conf(conf, conf_path, opts);
}

fn start_from_conf(full: FullConf, conf_path: Option<String>, opts: CmdOverride) {
    let mut log_conf = full.log.clone();
    log_conf.rst_field(&opts.log);
    let mut dns_conf = full.dns.clone();
    dns_conf.rst_field(&opts.dns);

    setup_log(log_conf);
    setup_dns(dns_conf);
    setup_transport();

    let prepared = manager::prepare(full, &opts).unwrap_or_else(|e| {
        eprintln!("invalid config: {}", e);
        std::process::exit(1)
    });

    execute(async move {
        let mut manager = Manager::new(conf_path, opts);
        manager.start(prepared).await;
        manager.run().await;
    });
}

fn setup_log(log: LogConf) {
    println!("log: {}", log);

    let (level, output) = log.build();
    fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "{}[{}][{}]{}",
                chrono::Local::now().format("[%Y-%m-%d][%H:%M:%S]"),
                record.target(),
                record.level(),
                message
            ))
        })
        .level(level)
        .chain(output)
        .apply()
        .unwrap_or_else(|e| panic!("failed to setup logger: {}", e))
}

fn setup_dns(dns: DnsConf) {
    println!("dns: {}", dns);

    let (conf, opts) = dns.build();
    realm::core::dns::build_lazy(conf, opts);
}

fn setup_transport() {
    #[cfg(feature = "transport")]
    {
        realm::core::kaminari::install_tls_provider();
    }
}

fn execute(fut: impl std::future::Future<Output = ()>) {
    #[cfg(feature = "multi-thread")]
    {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    #[cfg(not(feature = "multi-thread"))]
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }
}
