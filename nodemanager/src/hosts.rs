//! Keeps the `#HPC` entries of `/etc/hosts` in step with the head node.

use std::fs;
use std::net::IpAddr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use log::{info, warn};
use reqwest::StatusCode;
use serde_json::Value;
use tokio::time::sleep;

use crate::net::{Net, json};
use crate::node::Node;
use crate::reports::Pace;

const HOSTS_FILE: &str = "/etc/hosts";
const UPDATE_ID: &str = "UpdateId";
const DEFAULT_INTERVAL: u64 = 300;
const MIN_INTERVAL: u64 = 30;

pub async fn run(node: Arc<Node>) {
    let uri = node.config.str("HostsFileUri");
    if uri.is_empty() {
        return info!("HostsFileUri is not configured, /etc/hosts is not managed");
    }
    let interval =
        node.config.int("HostsFetchInterval").and_then(|i| u64::try_from(i).ok()).unwrap_or(DEFAULT_INTERVAL);
    let mut pace = Pace::new(interval.max(MIN_INTERVAL), 1);
    let mut update_id = String::new();
    loop {
        let delay = match update(&node.net, &uri, &mut update_id).await {
            Ok(()) => pace.succeeded(),
            Err(e) => {
                warn!("Cannot update {HOSTS_FILE}: {e:#}");
                node.net.invalidate();
                pace.failed()
            }
        };
        sleep(delay).await;
    }
}

async fn update(net: &Net, uri: &str, update_id: &mut String) -> Result<()> {
    let uri = net.resolve(uri, "DefaultServiceName").await?;
    let mut request = net.get(&uri)?;
    if !update_id.is_empty() {
        request = request.header(UPDATE_ID, update_id.as_str());
    }
    let response = request.send().await?;
    match response.status() {
        StatusCode::NO_CONTENT => return Ok(()),
        StatusCode::OK => {}
        status => bail!("status code {status}"),
    }
    let id = response.headers().get(UPDATE_ID).and_then(|v| v.to_str().ok()).context("no update ID")?.to_owned();
    let entries = json(response).await?;
    let old = fs::read_to_string(HOSTS_FILE)?;
    let new = merge(&old, entries.as_array().context("the response is not a list")?);
    if new != old {
        // Written in place, as the file is often a mount point in containers.
        fs::write(HOSTS_FILE, new)?;
        info!("Updated {HOSTS_FILE}, update ID {id}");
    }
    *update_id = id;
    Ok(())
}

fn is_managed(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    matches!(words[..], [address, name, "#HPC"] if address.parse::<IpAddr>().is_ok() && !name.contains('#'))
}

fn merge(old: &str, entries: &[Value]) -> String {
    let mut lines: Vec<String> = old.lines().filter(|l| !is_managed(l)).map(str::to_owned).collect();
    let valid = entries.iter().filter_map(|e| {
        let (name, address) = (e["Name"].as_str()?, e["Address"].as_str()?);
        let plain = !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || c.is_control() || c == '#');
        (plain && address.parse::<IpAddr>().is_ok()).then_some((name, address))
    });
    // Names such as `Enterprise.NODE1` come last, so that a reverse lookup finds the plain name.
    let (qualified, plain): (Vec<_>, Vec<_>) = valid.partition(|(name, _)| name.contains('.'));
    lines.extend(plain.iter().chain(&qualified).map(|(name, address)| format!("{address:<24}{name:<30}#HPC")));
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replaces_managed_entries_only() {
        let old = "127.0.0.1 localhost\n10.0.0.9                OLD                           #HPC\n# comment #HPC\n";
        let entries = [
            json!({ "Name": "Enterprise.N1", "Address": "10.0.0.1" }),
            json!({ "Name": "N1", "Address": "10.0.0.1" }),
            json!({ "Name": "evil\n1.1.1.1 github.com", "Address": "10.0.0.2" }),
            json!({ "Name": "N3", "Address": "not an address" }),
        ];
        let new = merge(old, &entries);
        let lines: Vec<&str> = new.lines().collect();
        assert_eq!(lines[..2], ["127.0.0.1 localhost", "# comment #HPC"]);
        assert_eq!(lines[2], format!("{:<24}{:<30}#HPC", "10.0.0.1", "N1"));
        assert!(lines[3].contains("Enterprise.N1"));
        assert_eq!(lines.len(), 4);
        assert_eq!(merge(&new, &entries), new);
    }
}
