//! What all parts of the agent share.

use std::sync::Arc;

use anyhow::Result;
use log::{info, warn};

use crate::cgroup::Hierarchy;
use crate::config::Config;
use crate::jobs::Jobs;
use crate::net::Net;

pub struct Node {
    /// The host name in upper case, as the head node knows it.
    pub name: String,
    pub config: Arc<Config>,
    pub net: Net,
    pub hierarchy: Hierarchy,
    pub jobs: Jobs,
}

impl Node {
    pub fn new(config: Arc<Config>) -> Result<Self> {
        let host = nix::unistd::gethostname()?.to_string_lossy().to_uppercase();
        let hierarchy = Hierarchy::detect();
        match &hierarchy {
            Hierarchy::V2(root) => info!("Using cgroup v2 at {}", root.display()),
            Hierarchy::V1(_) => info!("Using cgroup v1"),
            Hierarchy::None => warn!("No usable cgroup hierarchy, tasks are tracked by their process tree"),
        }
        Ok(Self {
            name: host.split('.').next().unwrap_or_default().to_owned(),
            net: Net::new(config.clone())?,
            config,
            hierarchy,
            jobs: Jobs::new(),
        })
    }
}
