//! The reports that the head node gets regularly.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use log::{debug, warn};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::sleep;

use crate::monitor::Monitor;
use crate::net::expect_ok;
use crate::node::Node;

const HEARTBEAT_SECONDS: u64 = 30;
const REGISTER_SECONDS: u64 = 300;
/// After this many failures in a row, the scheduler may have given up on this node.
const TOLERATED_FAILURES: u32 = 3;

/// `due` triggers the next heartbeat immediately, instead of one that is still being sent.
pub async fn send_heartbeats(node: Arc<Node>, due: Arc<Notify>) {
    let mut pace = Pace::new(HEARTBEAT_SECONDS, 2);
    loop {
        let (body, resync) = node.jobs.heartbeat(&node.name);
        let result = tokio::select! {
            result = send(&node, "HeartbeatUri", &body, &mut pace) => Some(result),
            () = due.notified() => None,
        };
        if resync && !matches!(result, Some(Ok(()))) {
            node.jobs.request_resync();
        }
        let Some(result) = result else { continue };
        let delay = next(&node, &mut pace, "heartbeat", result);
        tokio::select! {
            () = sleep(delay) => {}
            () = due.notified() => {}
        }
    }
}

pub async fn register(node: Arc<Node>, monitor: Arc<Monitor>) {
    let mut pace = Pace::new(REGISTER_SECONDS, 2);
    sleep(Duration::from_secs(3)).await;
    loop {
        let result = match monitor.registration().context("no data collected yet") {
            Ok(body) => send(&node, "RegisterUri", &body, &mut pace).await,
            Err(e) => Err(e),
        };
        sleep(next(&node, &mut pace, "registration", result)).await;
    }
}

/// The response is the number of milliseconds until the next report, if positive.
async fn send(node: &Node, setting: &str, body: &Value, pace: &mut Pace) -> Result<()> {
    let uri = node.net.resolve(&node.config.str(setting), "DefaultServiceName").await?;
    debug!("Reporting to {uri}: {body}");
    let reply = expect_ok(node.net.post(&uri, body)?.send().await?)?.text().await?;
    if let Ok(milliseconds @ 1..) = reply.trim().parse::<i64>() {
        pace.interval = (milliseconds as u64 / 1000).max(1);
    }
    Ok(())
}

fn next(node: &Node, pace: &mut Pace, what: &str, result: Result<()>) -> Duration {
    let Err(e) = result else { return pace.succeeded() };
    warn!("The {what} report failed: {e:#}");
    node.net.invalidate();
    let delay = pace.failed();
    if pace.failures > TOLERATED_FAILURES {
        node.jobs.request_resync();
    }
    delay
}

/// Time between reports: the regular interval, or a growing but never longer delay after failures.
pub struct Pace {
    interval: u64,
    factor: u64,
    failures: u32,
}

impl Pace {
    pub fn new(interval: u64, factor: u64) -> Self {
        Self { interval, factor, failures: 0 }
    }

    pub fn succeeded(&mut self) -> Duration {
        self.failures = 0;
        Duration::from_secs(self.interval)
    }

    pub fn failed(&mut self) -> Duration {
        self.failures = self.failures.saturating_add(1);
        let delay = self.factor.saturating_pow(self.failures).saturating_mul(2);
        Duration::from_secs(delay.min(self.interval))
    }
}
