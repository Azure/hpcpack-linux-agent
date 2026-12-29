//! Node metrics and the hardware description sent at registration.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::config::Config;
use crate::net::{Net, expect_ok, json as read_json};
use crate::table::Table;

const INTERVAL: u32 = 1;
/// Interfaces are only needed for registration, so they are refreshed less often than metrics.
const SLOW_TICKS: u64 = 30;
const PACKET_SIZE: usize = 1024;
const PACKET_COUNTERS: usize = 80;

const NETWORK_METRIC: &str = r"\Network Interface\Bytes Total/sec";
const GPU_METRICS: &str = r"\GPU\";

#[derive(Clone, Debug, Default)]
struct Gpu {
    name: String,
    uuid: String,
    bus_id: String,
    total_mb: f32,
    max_clock: f32,
    fan: f32,
    used_mb: f32,
    power: f32,
    clock: f32,
    temperature: f32,
    utilization: f32,
}

#[derive(Default)]
struct Sample {
    time: String,
    cpu: f32,
    available_mb: f32,
    total_mb: f32,
    free_space: f32,
    queue_length: f32,
    pages: f32,
    context_switches: f32,
    disk_bytes: f32,
    network: BTreeMap<String, u64>,
    interfaces: Vec<Value>,
    gpus: Vec<Gpu>,
}

#[derive(Clone, Debug, PartialEq)]
struct Counter {
    path: String,
    metric: u16,
    instance: u16,
    name: String,
}

pub struct Monitor {
    node: String,
    config: Arc<Config>,
    net: Arc<Net>,
    table: Arc<Table>,
    sample: Mutex<Option<Sample>>,
    metadata: Mutex<String>,
    counters: Arc<Mutex<Vec<Counter>>>,
    lookup: Mutex<Option<JoinHandle<()>>>,
}

impl Monitor {
    pub fn start(node: String, config: Arc<Config>, net: Arc<Net>, table: Arc<Table>) -> Arc<Self> {
        let this = Arc::new(Self {
            node,
            config,
            net,
            table,
            sample: Mutex::default(),
            metadata: Mutex::default(),
            counters: Arc::default(),
            lookup: Mutex::default(),
        });
        let collector = this.clone();
        std::thread::spawn(move || collector.collect_loop());
        tokio::spawn(this.clone().metadata_loop());
        this
    }

    fn collect_loop(&self) {
        let has_gpu = output("nvidia-smi", &["-pm", "1"]).is_some();
        info!("GPU metrics are {}", if has_gpu { "enabled" } else { "not available" });
        let mut last = Totals::read();
        let mut interfaces = Vec::new();
        for tick in (0..SLOW_TICKS).cycle() {
            if tick == 0 {
                interfaces = parse_interfaces(&output("ip", &["addr"]).unwrap_or_default());
            }
            let gpus = if has_gpu { query_gpus() } else { Vec::new() };
            let now = Totals::read();
            let mut sample = now.since(&last, INTERVAL as f32);
            last = now;
            sample.time = chrono::Local::now().format("%a %b %e %H:%M:%S %Y\n").to_string();
            sample.interfaces.clone_from(&interfaces);
            sample.gpus = gpus;
            *self.sample.lock().unwrap() = Some(sample);
            std::thread::sleep(Duration::from_secs(INTERVAL.into()));
        }
    }

    async fn metadata_loop(self: Arc<Self>) {
        let mut uri = self.config.str("AzureInstanceMetaDataUri");
        if uri.is_empty() {
            uri = "http://169.254.169.254/metadata/instance?api-version=2017-08-01".to_owned();
        }
        let mut attempts = 5;
        while attempts > 0 {
            let request = self.net.get_anonymous(&uri).header("metadata", "true").timeout(Duration::from_secs(1));
            let result = async { anyhow::Ok(expect_ok(request.send().await?)?.text().await?) };
            match result.await {
                Ok(text) => {
                    *self.metadata.lock().unwrap() = text;
                    attempts = 5;
                }
                Err(e) => {
                    attempts -= 1;
                    debug!("No Azure instance metadata, {attempts} attempts left: {e:#}");
                }
            }
            sleep(Duration::from_secs(30)).await;
        }
    }

    pub fn registration(&self) -> Option<Value> {
        let sample = self.sample.lock().unwrap();
        let sample = sample.as_ref()?;
        let gpus = sample.gpus.iter().map(|g| {
            json!({
                "Name": g.name,
                "Uuid": g.uuid,
                "PciBusDevice": pci_bus_device(&g.bus_id),
                "PciBusId": g.bus_id,
                "TotalMemory": g.total_mb,
                "MaxSMClock": g.max_clock,
            })
        });
        let (cores, sockets) = cpu_topology();
        let mut body = json!({
            "NodeName": self.node,
            "Time": sample.time,
            "IpAddress": "",
            "CoreCount": cores,
            "SocketCount": sockets,
            "MemoryMegabytes": sample.total_mb as i64,
            "DistroInfo": fs::read_to_string("/proc/version").unwrap_or_default(),
            "NetworksInfo": sample.interfaces,
            "GpuInfo": gpus.collect::<Vec<_>>(),
            "CcpVersion": crate::version(),
            "CustomProperties": "",
        });
        let metadata = self.metadata.lock().unwrap();
        if !metadata.is_empty() {
            body["AzureInstanceMetadata"] = metadata.as_str().into();
        }
        Some(body)
    }

    /// Replaces the set of metrics to report.
    pub fn configure(&self, body: &Value) {
        let requested: Vec<Counter> =
            body["MetricCounters"].as_array().into_iter().flatten().filter_map(parse_counter).collect();
        let (names, has_gpu) = {
            let sample = self.sample.lock().unwrap();
            let sample = sample.as_ref();
            let gpus = sample.map(|s| s.gpus.iter().enumerate().map(|(i, g)| format!("{}({i})", g.name)).collect());
            let networks = sample.map(|s| {
                let interfaces = s.interfaces.iter().filter_map(|i| i["Name"].as_str().map(str::to_owned));
                infiniband().into_keys().chain(interfaces).collect()
            });
            let gpus: Vec<String> = gpus.unwrap_or_default();
            let has_gpu = !gpus.is_empty();
            ((networks.unwrap_or_default(), gpus), has_gpu)
        };

        let (networks, gpus): (Vec<String>, Vec<String>) = names;
        let mut direct = Vec::new();
        let mut lookups = Vec::new();
        for counter in requested {
            let is_gpu = counter.path.starts_with(GPU_METRICS);
            if is_gpu && !has_gpu || !is_gpu && self.value(&Sample::default(), &counter).is_none() {
                debug!("Metric {} is not supported", counter.path);
                continue;
            }
            let instances = match counter.path.as_str() {
                NETWORK_METRIC => &networks,
                _ if is_gpu => &gpus,
                _ => {
                    direct.push(counter);
                    continue;
                }
            };
            let matching: Vec<String> = instances.iter().filter(|n| matches(n, &counter.name)).cloned().collect();
            if matching.is_empty() { direct.push(counter) } else { lookups.push((counter, matching)) }
        }

        let mut lookup = self.lookup.lock().unwrap();
        if let Some(previous) = lookup.take() {
            previous.abort();
        }
        *self.counters.lock().unwrap() = direct;
        let (config, net, counters) = (self.config.clone(), self.net.clone(), self.counters.clone());
        *lookup = Some(tokio::spawn(async move {
            for (counter, names) in lookups {
                match instance_ids(&config, &net, &names).await {
                    Ok(ids) => {
                        counters.lock().unwrap().extend(ids.into_iter().zip(names).map(|(instance, name)| Counter {
                            instance,
                            name,
                            ..counter.clone()
                        }))
                    }
                    Err(e) => {
                        error!("Cannot get instance IDs for {}: {e:#}", counter.path);
                        net.invalidate();
                    }
                }
            }
        }));
    }

    fn value(&self, sample: &Sample, counter: &Counter) -> Option<f32> {
        Some(match counter.path.as_str() {
            r"\Processor\% Processor Time" => sample.cpu,
            r"\Memory\Pages/sec" => sample.pages,
            r"\Memory\Available MBytes" => sample.available_mb,
            r"\System\Context switches/sec" => sample.context_switches,
            r"\System\System Calls/sec" => 0.0,
            r"\PhysicalDisk\Disk Bytes/sec" => sample.disk_bytes,
            r"\LogicalDisk\Avg. Disk Queue Length" => sample.queue_length,
            r"\LogicalDisk\% Free Space" => sample.free_space,
            r"\Node Manager\Number of Cores in use" => self.table.cores_in_use(core_count()) as f32,
            r"\Node Manager\Number of Running Jobs" => self.table.job_count() as f32,
            r"\Node Manager\Number of Running Tasks" => self.table.all().len() as f32,
            NETWORK_METRIC if is_total(&counter.name) => sample.network.values().sum::<u64>() as f32,
            NETWORK_METRIC => {
                // Virtual interfaces are listed as "eth0@if2", but counted as "eth0".
                let short = counter.name.split('@').next().unwrap_or_default();
                let usage = sample.network.get(&counter.name).or_else(|| sample.network.get(short));
                usage.copied().unwrap_or(0) as f32
            }
            path => gpu_value(&sample.gpus, path.strip_prefix(GPU_METRICS)?, &counter.name)?,
        })
    }

    fn packets(&self, node_id: &[u8; 16]) -> Vec<Vec<u8>> {
        let sample = self.sample.lock().unwrap();
        let Some(sample) = sample.as_ref() else { return Vec::new() };
        let counters = self.counters.lock().unwrap().clone();
        let values: Vec<(u16, u16, f32)> =
            counters.iter().filter_map(|c| Some((c.metric, c.instance, self.value(sample, c)?))).collect();
        values.chunks(PACKET_COUNTERS).map(|chunk| packet(node_id, chunk)).collect()
    }

    /// `uri` looks like `udp://{0}:9894/api/<node ID>/metricreported`.
    pub async fn report_loop(self: Arc<Self>, uri: String) {
        let node_id = match uri.split('/').nth(4).context("no node ID").and_then(parse_guid) {
            Ok(id) => id,
            Err(e) => return error!("Cannot report metrics to {uri}: {e:#}"),
        };
        let mut socket = None;
        loop {
            if socket.is_none() {
                match self.connect(&uri).await {
                    Ok(s) => socket = Some(s),
                    Err(e) => {
                        warn!("Cannot report metrics to {uri}: {e:#}");
                        self.net.invalidate();
                    }
                }
            }
            if let Some(s) = &socket {
                for packet in self.packets(&node_id) {
                    if let Err(e) = s.send(&packet).await {
                        warn!("Cannot send metrics to {uri}: {e}");
                        self.net.invalidate();
                        socket = None;
                        break;
                    }
                }
            }
            sleep(Duration::from_secs(INTERVAL.into())).await;
        }
    }

    async fn connect(&self, uri: &str) -> Result<UdpSocket> {
        let uri = self.net.resolve(uri, "UdpMetricServiceName").await?;
        let endpoint = uri.split('/').nth(2).context("no host")?.to_owned();
        let address = tokio::net::lookup_host(&endpoint).await?.find(SocketAddr::is_ipv4);
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket.connect(address.with_context(|| format!("{endpoint} has no IPv4 address"))?).await?;
        info!("Sending metrics to {endpoint}");
        Ok(socket)
    }
}

async fn instance_ids(config: &Config, net: &Net, names: &[String]) -> Result<Vec<u16>> {
    let uri = net.resolve(&config.str("MetricInstanceIdsUri"), "DefaultServiceName").await?;
    let reply = read_json(expect_ok(net.post(&uri, &json!(names))?.send().await?)?).await?;
    let ids = reply.as_array().context("the response is not a list")?.iter();
    let ids: Vec<u16> = ids.filter_map(|v| v.as_i64().map(|i| i as u16)).collect();
    if ids.len() != names.len() {
        bail!("got {} IDs for {} instances", ids.len(), names.len());
    }
    Ok(ids)
}

fn parse_counter(v: &Value) -> Option<Counter> {
    Some(Counter {
        path: v["Path"].as_str()?.to_owned(),
        metric: v["MetricId"].as_i64()? as u16,
        instance: v["InstanceId"].as_i64()? as u16,
        name: v["InstanceName"].as_str().unwrap_or_default().to_owned(),
    })
}

fn is_total(instance: &str) -> bool {
    matches!(instance, "" | "_Total")
}

fn gpu_value(gpus: &[Gpu], metric: &str, instance: &str) -> Option<f32> {
    let percent_used = |g: &Gpu| if g.total_mb > 0.0 { 100.0 * g.used_mb / g.total_mb } else { 0.0 };
    let get = |g: &Gpu| {
        Some(match metric {
            "GPU Time (%)" => g.utilization,
            "GPU Fan Speed (%)" => g.fan,
            "GPU Memory Usage (%)" => percent_used(g),
            "GPU Memory Used (MB)" => g.used_mb,
            "GPU Power Usage (Watts)" => g.power,
            "GPU SM Clock (MHz)" => g.clock,
            "GPU Temperature (degrees C)" => g.temperature,
            _ => return None,
        })
    };
    if !is_total(instance) {
        // Instances are named "<model>(<index>)".
        let index = instance.trim_end_matches(')').rsplit('(').next()?.parse::<usize>().ok()?;
        return get(gpus.get(index)?);
    }
    let sum = gpus.iter().map(get).sum::<Option<f32>>()?;
    Some(match metric {
        "GPU Memory Used (MB)" | "GPU Power Usage (Watts)" => sum,
        _ => sum / gpus.len().max(1) as f32,
    })
}

/// Matches `*` wildcards; an empty pattern matches everything.
fn matches(text: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let Some((prefix, rest)) = pattern.split_once('*') else { return text == pattern };
    let Some(mut text) = text.strip_prefix(prefix) else { return false };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let suffix = parts.pop().unwrap_or_default();
    for part in parts {
        match text.find(part) {
            Some(at) => text = &text[at + part.len()..],
            None => return false,
        }
    }
    text.ends_with(suffix)
}

/// The fixed layout the monitoring service reads: version, node ID, count, seconds, metric IDs, then values.
fn packet(node_id: &[u8; 16], values: &[(u16, u16, f32)]) -> Vec<u8> {
    let mut data = Vec::with_capacity(PACKET_SIZE);
    data.extend(1i32.to_le_bytes());
    data.extend(node_id);
    data.extend((values.len() as i32).to_le_bytes());
    data.extend((INTERVAL as i32).to_le_bytes());
    for (metric, instance, _) in values {
        data.extend(metric.to_le_bytes());
        data.extend(instance.to_le_bytes());
    }
    data.resize(28 + PACKET_COUNTERS * 4, 0);
    for (_, _, value) in values {
        data.extend(value.to_le_bytes());
    }
    data.resize(PACKET_SIZE, 0);
    data
}

/// Parses a GUID into its Windows memory layout, in which the first three groups are little-endian.
fn parse_guid(text: &str) -> Result<[u8; 16]> {
    let digits: String = text.chars().filter(|c| *c != '-').collect();
    if digits.len() != 32 {
        bail!("invalid node ID {text:?}");
    }
    let mut id = u128::from_str_radix(&digits, 16).with_context(|| format!("invalid node ID {text:?}"))?.to_be_bytes();
    id[..4].reverse();
    id[4..6].reverse();
    id[6..8].reverse();
    Ok(id)
}

/// Counters that only grow; metrics are the difference between two readings.
#[derive(Default)]
struct Totals {
    cpu: u64,
    idle: u64,
    context_switches: u64,
    swapped: u64,
    disk_sectors: u64,
    disk_wait_ms: u64,
    network: BTreeMap<String, u64>,
}

impl Totals {
    fn read() -> Self {
        let read = |file: &str| fs::read_to_string(file).unwrap_or_default();
        let mut this = Self { network: network_totals(&read("/proc/net/dev")), ..Self::default() };
        this.network.extend(infiniband());
        for line in read("/proc/stat").lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let number = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok()).unwrap_or(0);
            match fields.first() {
                Some(&"cpu") => (this.cpu, this.idle) = ((1..=7).map(number).sum(), number(4)),
                Some(&"ctxt") => this.context_switches = number(1),
                _ => {}
            }
        }
        for line in read("/proc/vmstat").lines() {
            if let Some((_, n)) = line.split_once(' ').filter(|(k, _)| matches!(*k, "pswpin" | "pswpout")) {
                this.swapped += n.parse::<u64>().unwrap_or(0);
            }
        }
        let disks: HashSet<String> = fs::read_dir("/sys/block")
            .into_iter()
            .flatten()
            .flatten()
            // Leaves out virtual devices such as loop and dm, whose traffic is counted at the disk below.
            .filter(|e| e.path().join("device").exists())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        for line in read("/proc/diskstats").lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let number = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok()).unwrap_or(0);
            if fields.get(2).is_some_and(|name| disks.contains(*name)) {
                this.disk_sectors += number(5) + number(9);
                this.disk_wait_ms += number(13);
            }
        }
        this
    }

    fn since(&self, last: &Self, seconds: f32) -> Sample {
        let rate = |now: u64, last: u64| now.saturating_sub(last) as f32 / seconds;
        let (cpu, idle) = (rate(self.cpu, last.cpu), rate(self.idle, last.idle));
        let memory = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let megabytes = |name: &str| {
            let line = memory.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':'));
            line.and_then(|l| l.split_whitespace().next()?.parse::<f32>().ok()).unwrap_or(0.0) / 1024.0
        };
        let network = self.network.iter().map(|(name, now)| {
            let before = last.network.get(name).copied().unwrap_or(*now);
            (name.clone(), rate(*now, before) as u64)
        });
        Sample {
            cpu: if cpu > 0.0 { 100.0 * (cpu - idle) / cpu } else { 0.0 },
            available_mb: megabytes("MemFree"),
            total_mb: megabytes("MemTotal"),
            free_space: free_space("/"),
            queue_length: rate(self.disk_wait_ms, last.disk_wait_ms) / 1000.0,
            pages: rate(self.swapped, last.swapped),
            context_switches: rate(self.context_switches, last.context_switches),
            disk_bytes: rate(self.disk_sectors, last.disk_sectors) * 512.0,
            network: network.collect(),
            ..Sample::default()
        }
    }
}

fn free_space(path: &str) -> f32 {
    let Ok(s) = nix::sys::statvfs::statvfs(path) else { return 0.0 };
    // Like `df`: space reserved for root is neither used nor available.
    let used = s.blocks().saturating_sub(s.blocks_free());
    let total = used + s.blocks_available();
    if total == 0 { 0.0 } else { 100.0 * s.blocks_available() as f32 / total as f32 }
}

fn network_totals(text: &str) -> BTreeMap<String, u64> {
    let parse = |line: &str| {
        let (name, rest) = line.split_once(':')?;
        let fields: Vec<u64> = rest.split_whitespace().filter_map(|f| f.parse().ok()).collect();
        Some((name.trim().to_owned(), fields.first()? + fields.get(8)?))
    };
    text.lines().skip(2).filter_map(parse).collect()
}

fn infiniband() -> BTreeMap<String, u64> {
    let mut usage = BTreeMap::new();
    for device in fs::read_dir("/sys/class/infiniband").into_iter().flatten().flatten() {
        let counters = device.path().join("ports/1/counters");
        let read = |name: &str| fs::read_to_string(counters.join(name)).ok()?.trim().parse::<u64>().ok();
        if let (Some(received), Some(sent)) = (read("port_rcv_data"), read("port_xmit_data")) {
            // The hardware counts units of four bytes.
            usage.insert(device.file_name().to_string_lossy().into_owned(), (received + sent) * 4);
        }
    }
    usage
}

fn parse_interfaces(text: &str) -> Vec<Value> {
    let mut interfaces: Vec<Value> = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let (Some(first), Some(second)) = (words.next(), words.next()) else { continue };
        if line.starts_with(|c: char| c.is_ascii_digit()) {
            let name = second.trim_end_matches(':');
            interfaces.push(json!({ "Name": name, "MacAddress": "", "IpV4": "", "IpV6": "", "IsIB": name == "ib0" }));
        } else if let Some(interface) = interfaces.last_mut() {
            let field = match first {
                "inet" => "IpV4",
                "inet6" => "IpV6",
                _ if first.starts_with("link") => "MacAddress",
                _ => continue,
            };
            interface[field] = second.into();
        }
    }
    interfaces
}

fn cpu_topology() -> (usize, usize) {
    let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let values = |wanted: &'static str| {
        text.lines().filter_map(move |l| l.split_once(':').filter(|(k, _)| k.trim() == wanted).map(|(_, v)| v.trim()))
    };
    let sockets: HashSet<&str> = values("physical id").collect();
    (values("processor").count(), sockets.len().max(1))
}

pub fn core_count() -> usize {
    cpu_topology().0
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(program).args(args).env("LC_ALL", "C").stdin(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn query_gpus() -> Vec<Gpu> {
    const FIELDS: &str = "--query-gpu=name,uuid,pci.bus_id,memory.total,clocks.max.sm,fan.speed,memory.used,power.draw,\
                          clocks.current.sm,temperature.gpu,utilization.gpu";
    let text = output("nvidia-smi", &["--format=csv,noheader", FIELDS]).unwrap_or_default();
    text.lines().filter_map(parse_gpu).collect()
}

fn parse_gpu(line: &str) -> Option<Gpu> {
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    let [name, uuid, bus_id, rest @ ..] = f.as_slice() else { return None };
    // Values carry a unit, or are "[N/A]" when the hardware does not support them.
    let number = |i: usize| rest.get(i).and_then(|v| v.split_whitespace().next()?.parse().ok()).unwrap_or(0.0);
    (rest.len() == 8).then(|| Gpu {
        name: (*name).to_owned(),
        uuid: (*uuid).to_owned(),
        bus_id: (*bus_id).to_owned(),
        total_mb: number(0),
        max_clock: number(1),
        fan: number(2),
        used_mb: number(3),
        power: number(4),
        clock: number(5),
        temperature: number(6),
        utilization: number(7),
    })
}

/// `00:01` for `0000B174:00:01.0`.
fn pci_bus_device(bus_id: &str) -> String {
    let device = bus_id.split('.').next().unwrap_or_default();
    device.split_once(':').map(|(_, rest)| rest.to_owned()).unwrap_or_default()
}

pub fn node_name() -> Result<String> {
    let name = nix::unistd::gethostname()?.to_string_lossy().to_uppercase();
    Ok(name.split('.').next().unwrap_or_default().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_packets_like_the_windows_structure() {
        let id = parse_guid("39355b92-3f7e-4e0e-8915-07589991ba83").unwrap();
        assert_eq!(id, [0x92, 0x5b, 0x35, 0x39, 0x7e, 0x3f, 0x0e, 0x4e, 0x89, 0x15, 7, 0x58, 0x99, 0x91, 0xba, 0x83]);
        let p = packet(&id, &[(3, 4, 1.5), (5, 6, 2.0)]);
        assert_eq!(p.len(), 1024);
        assert_eq!(p[..4], [1, 0, 0, 0]);
        assert_eq!(p[4..20], id);
        assert_eq!(p[20..28], [2, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(p[28..36], [3, 0, 4, 0, 5, 0, 6, 0]);
        assert_eq!(p[348..356], [1.5f32.to_le_bytes(), 2f32.to_le_bytes()].concat());
        assert!(parse_guid("nonsense").is_err());
    }

    #[test]
    fn matches_wildcards() {
        for (text, pattern, expected) in [
            ("eth0", "", true),
            ("eth0", "eth0", true),
            ("eth0", "eth", false),
            ("eth0", "*", true),
            ("eth0", "eth*", true),
            ("eth0", "*0", true),
            ("eth0", "e*h*", true),
            ("eth0", "x*", false),
            ("aba", "ab*ba", false),
        ] {
            assert_eq!(matches(text, pattern), expected, "{text} {pattern}");
        }
    }

    #[test]
    fn parses_interfaces() {
        let text = "1: lo: <LOOPBACK,UP> mtu 65536\n    link/loopback 00:00:00:00:00:00 brd 00:00:00:00:00:00\n    \
                    inet 127.0.0.1/8 scope host lo\n2: eth0@if7: <UP> mtu 1500\n    link/ether 02:42:ac:11:00:02 brd ff\n    \
                    inet 172.17.0.2/16 brd 172.17.255.255 scope global eth0\n       valid_lft forever preferred_lft forever\n";
        let found = parse_interfaces(text);
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[1],
            json!({ "Name": "eth0@if7", "MacAddress": "02:42:ac:11:00:02", "IpV4": "172.17.0.2/16", "IpV6": "", "IsIB": false })
        );
    }

    #[test]
    fn reads_gpus() {
        let line = "Tesla K80, GPU-1, 0000B174:00:01.0, 100 MiB, 875 MHz, [N/A], 25 MiB, 27.5 W, 324 MHz, 40, 7 %";
        let (a, b) = (parse_gpu(line).unwrap(), Gpu { used_mb: 75.0, ..parse_gpu(line).unwrap() });
        assert_eq!((a.fan, a.power, a.utilization), (0.0, 27.5, 7.0));
        assert_eq!(pci_bus_device(&a.bus_id), "00:01");
        let gpus = [a, b];
        assert_eq!(gpu_value(&gpus, "GPU Memory Used (MB)", "Tesla K80(1)"), Some(75.0));
        assert_eq!(gpu_value(&gpus, "GPU Memory Used (MB)", "_Total"), Some(100.0));
        assert_eq!(gpu_value(&gpus, "GPU Memory Usage (%)", ""), Some(50.0));
        assert_eq!(gpu_value(&gpus, "Other", ""), None);
        assert!(parse_gpu("No devices were found").is_none());
    }

    #[test]
    fn sums_network_traffic() {
        let text = "Inter-|   Receive  |  Transmit\n face |bytes packets\n  eth0: 10 1 0 0 0 0 0 0 5 1 0 0 0 0 0 0\n";
        assert_eq!(network_totals(text), BTreeMap::from([("eth0".to_owned(), 15)]));
    }
}
