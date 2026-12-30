//! Outgoing HTTP to the head nodes, and resolution of the `{0}` placeholder through the naming service.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use log::{debug, info, warn};
use reqwest::header::{CONTENT_TYPE, HeaderValue};
use reqwest::tls::Version;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;

use crate::config::Config;

pub const AUTH_HEADER: &str = "AuthenticationKey";
pub const CALLBACK_HEADER: &str = "CallbackUri";

pub struct Net {
    config: Arc<Config>,
    client: Client,
    locations: Mutex<HashMap<String, String>>,
}

impl Net {
    pub fn new(config: Arc<Config>) -> Result<Self> {
        let timeout = config.int("HttpRequestTimeoutSeconds").filter(|s| *s > 0).unwrap_or(10);
        let client = Client::builder()
            // Cluster certificates are normally self-signed and not issued to the host name.
            .tls_danger_accept_invalid_certs(true)
            // Windows asks for a client certificate after the handshake. With TLS 1.3, it closes the connection if the
            // client has not announced support for that, which native-tls cannot do.
            .tls_version_max(Version::TLS_1_2)
            // A redirect must not carry the cluster key to another host.
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(timeout as u64))
            .build()?;
        Ok(Self { config, client, locations: Mutex::default() })
    }

    fn authenticated(&self, request: RequestBuilder) -> Result<RequestBuilder> {
        let mut key = HeaderValue::from_str(&self.config.str("ClusterAuthenticationKey"))
            .context("ClusterAuthenticationKey is not a valid header value")?;
        key.set_sensitive(true);
        Ok(request.header(AUTH_HEADER, key))
    }

    pub fn get(&self, uri: &str) -> Result<RequestBuilder> {
        self.authenticated(self.client.get(uri))
    }

    /// For endpoints that are not head node services and so must not see the cluster key.
    pub fn get_anonymous(&self, uri: &str) -> RequestBuilder {
        self.client.get(uri)
    }

    pub fn post(&self, uri: &str, body: &Value) -> Result<RequestBuilder> {
        self.authenticated(self.post_anonymous(uri, body))
    }

    /// Streamed task output goes to a URL chosen by the job, so it must not carry the cluster key.
    pub fn post_anonymous(&self, uri: &str, body: &Value) -> RequestBuilder {
        self.client.post(uri).header(CONTENT_TYPE, "application/json").body(body.to_string())
    }

    pub fn invalidate(&self) {
        self.locations.lock().unwrap().clear();
    }

    /// Replaces `{0}` in `uri` with the head node currently hosting the service named by `service_setting`.
    pub async fn resolve(&self, uri: &str, service_setting: &str) -> Result<String> {
        if !uri.contains("{0}") {
            return Ok(uri.to_owned());
        }
        let location = self.service_location(&self.config.str(service_setting)).await?;
        Ok(uri.replacen("{0}", &location, 1))
    }

    async fn service_location(&self, service: &str) -> Result<String> {
        if let Some(found) = self.locations.lock().unwrap().get(service) {
            return Ok(found.clone());
        }
        let servers = self.config.list("NamingServiceUri");
        if servers.is_empty() {
            bail!("NamingServiceUri is not configured");
        }
        let start = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos() as usize).unwrap_or(0);
        let mut delay = 1;
        for server in servers.iter().cycle().skip(start % servers.len()) {
            let uri = format!("{server}{service}");
            match self.fetch_location(&uri).await {
                Ok(location) => {
                    info!("Resolved {service} to {location} from {uri}");
                    self.locations.lock().unwrap().insert(service.to_owned(), location.clone());
                    return Ok(location);
                }
                Err(e) => warn!("Cannot resolve {service} from {uri}: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
        unreachable!("the server list is cycled forever")
    }

    async fn fetch_location(&self, uri: &str) -> Result<String> {
        let response = self.get(uri)?.send().await?;
        debug!("{uri} returned {}", response.status());
        let body = json(expect_ok(response)?).await?;
        body.as_str().filter(|s| !s.is_empty()).map(str::to_owned).context("the response is not a host name")
    }
}

pub fn expect_ok(response: Response) -> Result<Response> {
    if response.status() != StatusCode::OK {
        bail!("status code {}", response.status());
    }
    Ok(response)
}

pub async fn json(response: Response) -> Result<Value> {
    Ok(serde_json::from_slice(&response.bytes().await?)?)
}
