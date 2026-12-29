//! HPC Pack Linux node agent. Runs as root and executes jobs for the head node's scheduler.

mod account;
mod cgroup;
mod command;
mod config;
mod docker;
mod executor;
mod filter;
mod hosts;
mod logging;
mod monitor;
mod net;
mod run;
mod server;
mod table;

use std::process::ExitCode;
use std::sync::Arc;

use log::{error, info};

const CONFIG_FILE: &str = "nodemanager.json";
const CANNOT_LISTEN: u8 = 177;
const BAD_CONFIG: u8 = 178;

/// The product version, which the HPC Pack build writes next to the binary.
pub fn version() -> String {
    let file = std::fs::read_to_string("VERSION").unwrap_or_default();
    let version = file.lines().next().unwrap_or_default().trim();
    if version.is_empty() { concat!(env!("CARGO_PKG_VERSION"), ".0").to_owned() } else { version.to_owned() }
}

fn main() -> ExitCode {
    if std::env::args().nth(1).is_some_and(|a| a == "-v" || a == "--version") {
        println!("{}", version());
        return ExitCode::SUCCESS;
    }
    let config = match config::Config::load(CONFIG_FILE) {
        Ok(config) => Arc::new(config),
        Err(e) => {
            eprintln!("{e:#}");
            return ExitCode::from(BAD_CONFIG);
        }
    };
    logging::init(config.int("LogLevel").unwrap_or(2));
    info!("Node manager {} started", version());

    let runtime = tokio::runtime::Runtime::new().expect("cannot start the runtime");
    match runtime.block_on(start(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, e)) => {
            error!("{e:#}");
            ExitCode::from(code)
        }
    }
}

async fn start(config: Arc<config::Config>) -> Result<(), (u8, anyhow::Error)> {
    let bad_config = |e| (BAD_CONFIG, e);
    let node = monitor::node_name().map_err(bad_config)?;
    let net = Arc::new(net::Net::new(config.clone()).map_err(bad_config)?);
    // Before anything is cleaned up or reported, in case another instance is running.
    let endpoint = server::Endpoint::open(&config).await.map_err(|e| (CANNOT_LISTEN, e))?;
    let executor = executor::Executor::start(node.clone(), config.clone(), net.clone()).await;
    server::Server::new(node, config, net, executor).serve(endpoint).await.map_err(|e| (CANNOT_LISTEN, e))
}
