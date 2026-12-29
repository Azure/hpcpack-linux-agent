//! The HTTP(S) endpoint for the scheduler: `POST /api/<node>/<operation>`.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use log::{debug, error, info, warn};
use openssl::ssl::{Ssl, SslContext, SslFiletype, SslMethod, SslVersion};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_openssl::SslStream;

use crate::config::Config;
use crate::executor::Executor;
use crate::filter::FilterError;
use crate::net::{AUTH_HEADER, CALLBACK_HEADER, Net};

const MAX_BODY: usize = 32 * 1024 * 1024;
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(15);
/// Longer than .NET keeps idle connections, so that the head node never reuses one that is being closed here.
const IDLE_LIMIT: Duration = Duration::from_secs(150);

type Reply = Response<Full<Bytes>>;

pub struct Server {
    node: String,
    config: Arc<Config>,
    net: Arc<Net>,
    executor: Arc<Executor>,
}

pub struct Endpoint {
    listener: TcpListener,
    tls: Option<SslContext>,
}

impl Endpoint {
    pub async fn open(config: &Config) -> Result<Self> {
        let uri = config.str("ListeningUri");
        let (tls, address) = match uri.split_once("://") {
            Some(("https", rest)) => (Some(tls_context(config)?), rest),
            Some(("http", rest)) => (None, rest),
            _ => bail!("invalid ListeningUri {uri:?}"),
        };
        let listener = TcpListener::bind(address.trim_end_matches('/')).await;
        let listener = listener.with_context(|| format!("cannot listen on {uri}"))?;
        info!("Listening on {uri}");
        Ok(Self { listener, tls })
    }
}

fn tls_context(config: &Config) -> Result<SslContext> {
    let (chain, key) = (config.str("CertificateChainFile"), config.str("PrivateKeyFile"));
    // Cipher suites and everything else are left to the policy of the operating system.
    let mut tls = SslContext::builder(SslMethod::tls_server())?;
    tls.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    tls.set_certificate_chain_file(&chain).with_context(|| format!("cannot use the certificates in {chain}"))?;
    tls.set_private_key_file(&key, SslFiletype::PEM).with_context(|| format!("cannot use the private key in {key}"))?;
    tls.check_private_key().context("the private key does not belong to the certificate")?;
    Ok(tls.build())
}

async fn accept(tls: &SslContext, stream: TcpStream) -> Result<SslStream<TcpStream>> {
    let mut stream = SslStream::new(Ssl::new(tls)?, stream)?;
    Pin::new(&mut stream).accept().await?;
    Ok(stream)
}

impl Server {
    pub fn new(node: String, config: Arc<Config>, net: Arc<Net>, executor: Arc<Executor>) -> Arc<Self> {
        if config.str("ClusterAuthenticationKey").is_empty() {
            warn!("ClusterAuthenticationKey is not set: anyone who can reach this port can run commands as root");
        }
        Arc::new(Self { node, config, net, executor })
    }

    pub async fn serve(self: Arc<Self>, endpoint: Endpoint) -> Result<()> {
        loop {
            let stream = match endpoint.listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    warn!("Cannot accept a connection: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let (this, tls) = (self.clone(), endpoint.tls.clone());
            tokio::spawn(async move {
                let Some(tls) = tls else { return this.connection(stream).await };
                match timeout(HANDSHAKE_LIMIT, accept(&tls, stream)).await {
                    Ok(Ok(stream)) => this.connection(stream).await,
                    Ok(Err(e)) => warn!("TLS handshake failed: {e}"),
                    Err(_) => warn!("TLS handshake timed out"),
                }
            });
        }
    }

    async fn connection(self: Arc<Self>, stream: impl AsyncRead + AsyncWrite + Unpin) {
        let service = service_fn(|request| {
            let this = self.clone();
            async move { Ok::<_, Infallible>(this.handle(request).await) }
        });
        let mut http = http1::Builder::new();
        http.timer(TokioTimer::new()).header_read_timeout(IDLE_LIMIT);
        if let Err(e) = http.serve_connection(TokioIo::new(stream), service).await {
            debug!("Connection closed: {e}");
        }
    }

    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Reply {
        let path = request.uri().path().to_owned();
        info!("{} {path}", request.method());
        if request.method() == Method::GET && self.config.bool("Debug") {
            return reply(StatusCode::OK, json!({ "status": "node manager working" }));
        }
        if request.method() != Method::POST {
            return text(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
        }
        let header = |name: &str| request.headers().get(name).map(HeaderValue::as_bytes).unwrap_or_default().to_vec();
        if !same(&header(AUTH_HEADER), self.config.str("ClusterAuthenticationKey").as_bytes()) {
            warn!("Authentication key validation failed");
            return text(StatusCode::UNAUTHORIZED, "");
        }
        let callback = String::from_utf8_lossy(&header(CALLBACK_HEADER)).into_owned();
        let parts: Vec<String> = path.split('/').skip(1).map(str::to_owned).collect();
        let [api, node, operation] = &parts[..] else { return text(StatusCode::NOT_FOUND, "Not found") };
        if api != "api" {
            return text(StatusCode::NOT_FOUND, "Not found");
        }

        let body = match Limited::new(request.into_body(), MAX_BODY).collect().await {
            Ok(body) => body.to_bytes(),
            Err(e) => return text(StatusCode::BAD_REQUEST, &format!("Cannot read the request: {e}")),
        };
        let body = match serde_json::from_slice(&body) {
            Ok(body) => body,
            Err(_) if body.is_empty() => Value::Null,
            Err(e) => return text(StatusCode::BAD_REQUEST, &format!("The request is not valid JSON: {e}")),
        };

        let (node, operation) = (node.to_uppercase(), operation.clone());
        // Runs to completion even if the head node gives up waiting and closes the connection.
        let task = tokio::spawn(async move {
            if node != self.node && node != "LOCALHOST" {
                return self.forward(&node, &path, &body, &callback).await;
            }
            self.dispatch(&operation, body, callback).await
        });
        task.await.unwrap_or_else(|e| text(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
    }

    async fn dispatch(&self, operation: &str, body: Value, callback: String) -> Reply {
        let e = &self.executor;
        let result = match operation {
            "startjobandtask" => e.start_job_and_task(body, callback).await,
            "starttask" => e.start_task(body, callback).await,
            "endjob" => e.end_job(body).await,
            "endtask" => e.end_task(body, callback).await,
            "ping" => e.ping(callback).await,
            "metric" => e.metric(callback).await,
            "metricconfig" => e.metric_config(body, callback).await,
            "peektaskoutput" => e.peek_task_output(body).await,
            _ => return text(StatusCode::NOT_FOUND, "Cannot find the method"),
        };
        match result {
            Ok(body) => reply(StatusCode::OK, body),
            Err(e) => {
                error!("{operation} failed: {e:#}");
                let refused = e.downcast_ref::<FilterError>().is_some();
                let status = if refused { 550 } else { 500 };
                text(StatusCode::from_u16(status).expect("valid status code"), &format!("{e:#}"))
            }
        }
    }

    /// A head node that cannot reach every compute node sends requests through one that can.
    async fn forward(&self, node: &str, path: &str, body: &Value, callback: &str) -> Reply {
        let listening = self.config.str("ListeningUri");
        let (scheme, port) = (listening.split("://").next(), listening.rsplit(':').next());
        let uri =
            format!("{}://{node}:{}{path}", scheme.unwrap_or("https"), port.unwrap_or("40002").trim_end_matches('/'));
        info!("Forwarding to {uri}");
        let result = async {
            let response = self.net.post(&uri, body)?.header(CALLBACK_HEADER, callback).send().await?;
            let status = response.status();
            anyhow::Ok((status, response.bytes().await?))
        };
        match result.await {
            Ok((status, body)) => raw(status, "application/json", body),
            Err(e) => {
                error!("Cannot forward to {uri}: {e:#}");
                text(StatusCode::INTERNAL_SERVER_ERROR, &format!("{e:#}"))
            }
        }
    }
}

/// Compares in constant time for a given length.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

fn raw(status: StatusCode, content_type: &'static str, body: Bytes) -> Reply {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn reply(status: StatusCode, body: Value) -> Reply {
    raw(status, "application/json", body.to_string().into())
}

fn text(status: StatusCode, message: &str) -> Reply {
    raw(status, "text/plain; charset=utf-8", message.to_owned().into())
}
