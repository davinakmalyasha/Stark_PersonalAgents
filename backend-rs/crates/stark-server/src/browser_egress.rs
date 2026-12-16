//! Browser attachment egress policy (upstream `plugin-browser`'s
//! `egress-policy.ts`): DNS resolution with class checks, sticky
//! hostname pins, explicit grants, reserved ports, OS hosts-file
//! loopback aliases, and policy-checked TCP connects.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::net::TcpStream;

pub const DEFAULT_MAX_PUBLIC_PINS: usize = 65_536;
pub const DEFAULT_MAX_LOCAL_PINS: usize = 4_096;
const MAX_HOSTS_FILE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressClass {
    Public,
    Loopback,
    Private,
    Metadata,
    Reserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinnableClass {
    Public,
    Loopback,
    Private,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAddress {
    pub address: String,
    pub family: u8,
}

#[derive(Clone, Debug)]
pub struct EgressError {
    pub denied: bool,
    pub message: String,
}

impl EgressError {
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            denied: true,
            message: message.into(),
        }
    }
    pub fn other(message: impl Into<String>) -> Self {
        Self {
            denied: false,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for EgressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for EgressError {}

impl From<EgressDeniedError> for EgressError {
    fn from(value: EgressDeniedError) -> Self {
        Self::denied(value.0)
    }
}

#[derive(Clone, Debug)]
pub struct EgressDeniedError(pub String);

impl std::fmt::Display for EgressDeniedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for EgressDeniedError {}

pub const BLOCKED_MANAGEMENT_PORTS: &[u16] = &[
    22, 23, 25, 111, 135, 137, 138, 139, 445, 2375, 2376, 6443, 10250,
];

const METADATA_HOSTS: &[&str] = &[
    "metadata",
    "metadata.google.internal",
    "metadata.goog",
    "instance-data",
    "instance-data.ec2.internal",
    "metadata.azure.internal",
    "metadata.packet.net",
    "metadata.platformequinix.com",
];

pub struct PinStore {
    inner: Mutex<PinInner>,
    pub max_public_pins: usize,
    pub max_local_pins: usize,
}

struct PinInner {
    public_pins: HashSet<String>,
    local_pins: HashMap<String, PinnableClass>,
}

impl PinStore {
    pub fn new(max_public_pins: usize, max_local_pins: usize) -> Self {
        Self {
            inner: Mutex::new(PinInner {
                public_pins: HashSet::new(),
                local_pins: HashMap::new(),
            }),
            max_public_pins,
            max_local_pins,
        }
    }

    fn enforce(&self, normalized: &str, class: PinnableClass) -> Result<(), EgressDeniedError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let pinned = if inner.public_pins.contains(normalized) {
            Some(PinnableClass::Public)
        } else {
            inner.local_pins.get(normalized).copied()
        };
        if let Some(existing) = pinned {
            if existing != class {
                return Err(EgressDeniedError(
                    "Target blocked by egress policy: DNS address class changed.".to_string(),
                ));
            }
            return Ok(());
        }
        match class {
            PinnableClass::Public => {
                if inner.public_pins.len() >= self.max_public_pins {
                    return Err(EgressDeniedError(
                        "Target blocked by egress policy: DNS pin capacity exceeded.".to_string(),
                    ));
                }
                inner.public_pins.insert(normalized.to_string());
            }
            other => {
                if inner.local_pins.len() >= self.max_local_pins {
                    return Err(EgressDeniedError(
                        "Target blocked by egress policy: local DNS pin capacity exceeded."
                            .to_string(),
                    ));
                }
                inner.local_pins.insert(normalized.to_string(), other);
            }
        }
        Ok(())
    }
}

impl Default for PinStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PUBLIC_PINS, DEFAULT_MAX_LOCAL_PINS)
    }
}

pub fn default_pin_store() -> Arc<PinStore> {
    static STORE: OnceLock<Arc<PinStore>> = OnceLock::new();
    STORE.get_or_init(|| Arc::new(PinStore::default())).clone()
}

pub type ResolverFuture =
    Pin<Box<dyn Future<Output = Result<Vec<ResolvedAddress>, String>> + Send>>;
pub type Resolver = Arc<dyn Fn(String) -> ResolverFuture + Send + Sync>;
pub type ReservedPortsFn = Arc<dyn Fn() -> HashSet<u16> + Send + Sync>;

#[derive(Clone, Default)]
pub struct AttachmentPolicyOptions {
    pub allow_private_lan: Option<bool>,
    pub reserved_local_ports: Option<ReservedPortsFn>,
    pub pin_store: Option<Arc<PinStore>>,
    pub hosts_file_path: Option<PathBuf>,
    pub resolver: Option<Resolver>,
}

struct PolicyInner {
    allow_private_lan: bool,
    reserved_local_ports: ReservedPortsFn,
    pin_store: Arc<PinStore>,
    hosts_file_path: PathBuf,
    resolver: Option<Resolver>,
    granted: Mutex<HashMap<String, HashSet<u16>>>,
}

#[derive(Clone)]
pub struct AttachmentPolicy {
    inner: Arc<PolicyInner>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyDecision {
    pub allowed: bool,
    pub address_class: AddressClass,
    pub reason: Option<String>,
}

pub fn read_allow_private_lan() -> bool {
    match std::env::var("OPENCODE_BROWSER_ALLOW_PRIVATE_LAN") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ),
        Err(_) => false,
    }
}

pub fn default_hosts_file_path() -> PathBuf {
    if cfg!(windows) {
        let root = std::env::var("SystemRoot")
            .or_else(|_| std::env::var("windir"))
            .unwrap_or_else(|_| "C:\\Windows".to_string());
        PathBuf::from(root)
            .join("System32")
            .join("drivers")
            .join("etc")
            .join("hosts")
    } else {
        PathBuf::from("/etc/hosts")
    }
}

pub fn make_policy(options: AttachmentPolicyOptions) -> AttachmentPolicy {
    let allow_private_lan = options
        .allow_private_lan
        .unwrap_or_else(read_allow_private_lan);
    let reserved_local_ports = options
        .reserved_local_ports
        .unwrap_or_else(|| Arc::new(HashSet::new));
    let inner = PolicyInner {
        allow_private_lan,
        reserved_local_ports,
        pin_store: options.pin_store.unwrap_or_else(default_pin_store),
        hosts_file_path: options
            .hosts_file_path
            .unwrap_or_else(default_hosts_file_path),
        resolver: options.resolver,
        granted: Mutex::new(HashMap::new()),
    };
    AttachmentPolicy {
        inner: Arc::new(inner),
    }
}

impl AttachmentPolicy {
    fn is_reserved_port(&self, port: u16) -> bool {
        BLOCKED_MANAGEMENT_PORTS.contains(&port)
            || (self.inner.reserved_local_ports)().contains(&port)
    }

    fn is_granted(&self, normalized: &str, port: u16) -> bool {
        self.inner
            .granted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(normalized)
            .is_some_and(|ports| ports.contains(&port))
    }

    /// Grants one attachment access to an explicit private preview
    /// host/port (and optional HMR ports).
    pub fn grant(&self, host: &str, port: u16, extra_ports: &[u16]) -> Result<(), String> {
        let normalized = normalize_host(host);
        if normalized.is_empty() || is_metadata_host(&normalized) {
            return Err(format!("Cannot grant reserved metadata host: {host}"));
        }
        if let Some(literal) = parse_ip_literal(&normalized) {
            let class = classify_ip(&literal.address);
            if class == AddressClass::Metadata || class == AddressClass::Reserved {
                return Err(format!("Cannot grant reserved address: {host}"));
            }
        }
        let mut ports = vec![port];
        ports.extend_from_slice(extra_ports);
        for candidate in &ports {
            if *candidate == 0 || self.is_reserved_port(*candidate) {
                return Err(format!(
                    "Cannot grant protected management port {candidate}."
                ));
            }
        }
        let mut granted = self.inner.granted.lock().unwrap_or_else(|p| p.into_inner());
        let entry = granted.entry(normalized).or_default();
        for candidate in ports {
            entry.insert(candidate);
        }
        Ok(())
    }

    pub fn evaluate_address(&self, host: &str, port: u16, address: &str) -> PolicyDecision {
        self.evaluate_address_inner(host, port, address, None)
    }

    fn evaluate_address_inner(
        &self,
        host: &str,
        port: u16,
        address: &str,
        hosts_loopback: Option<&HashSet<String>>,
    ) -> PolicyDecision {
        let normalized = normalize_host(host);
        if normalized.is_empty() || is_metadata_host(&normalized) {
            return PolicyDecision {
                allowed: false,
                address_class: AddressClass::Metadata,
                reason: Some("Target blocked by egress policy: metadata target.".to_string()),
            };
        }
        let class = classify_ip(address);
        if class == AddressClass::Metadata || class == AddressClass::Reserved {
            return PolicyDecision {
                allowed: false,
                address_class: class,
                reason: Some(
                    "Target blocked by egress policy: reserved target address.".to_string(),
                ),
            };
        }
        if is_reserved_localhost_domain(&normalized) && !is_direct_loopback_address(address) {
            return PolicyDecision {
                allowed: false,
                address_class: class,
                reason: Some(
                    "Target blocked by egress policy: .localhost must resolve to loopback."
                        .to_string(),
                ),
            };
        }
        if class == AddressClass::Loopback {
            if self.is_reserved_port(port) {
                return PolicyDecision {
                    allowed: false,
                    address_class: class,
                    reason: Some(
                        "Target blocked by egress policy: protected local port.".to_string(),
                    ),
                };
            }
            let hosts_authorized = is_direct_loopback_address(address)
                && hosts_loopback.is_some_and(|set| set.contains(&normalized));
            if is_loopback_host_name(&normalized)
                || self.is_granted(&normalized, port)
                || hosts_authorized
            {
                return PolicyDecision {
                    allowed: true,
                    address_class: class,
                    reason: None,
                };
            }
            return PolicyDecision {
                allowed: false,
                address_class: class,
                reason: Some(
                    "Target blocked by egress policy: loopback target is not authorized."
                        .to_string(),
                ),
            };
        }
        if class == AddressClass::Private {
            if self.is_reserved_port(port) {
                return PolicyDecision {
                    allowed: false,
                    address_class: class,
                    reason: Some(
                        "Target blocked by egress policy: protected private port.".to_string(),
                    ),
                };
            }
            if self.inner.allow_private_lan || self.is_granted(&normalized, port) {
                return PolicyDecision {
                    allowed: true,
                    address_class: class,
                    reason: None,
                };
            }
            return PolicyDecision {
                allowed: false,
                address_class: class,
                reason: Some(
                    "Target blocked by egress policy: private network target is not authorized."
                        .to_string(),
                ),
            };
        }
        PolicyDecision {
            allowed: true,
            address_class: AddressClass::Public,
            reason: None,
        }
    }

    /// Resolves a target once, validates every address and the uniform
    /// address class, and maintains sticky pins.
    pub async fn resolve_target(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Vec<ResolvedAddress>, EgressError> {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            return Err(EgressError::denied(
                "Target blocked by egress policy: empty target host.",
            ));
        }
        if is_metadata_host(&normalized) {
            return Err(EgressError::denied(
                "Target blocked by egress policy: metadata target.",
            ));
        }
        let literal = parse_ip_literal(&normalized);
        let resolved = if let Some(literal) = &literal {
            vec![literal.clone()]
        } else {
            self.resolve_host(&normalized, port).await?
        };
        if resolved.is_empty() {
            return Err(EgressError::other(format!(
                "Could not resolve target host: {normalized}"
            )));
        }
        let needs_hosts_check = literal.is_none()
            && !is_loopback_host_name(&normalized)
            && resolved
                .iter()
                .any(|candidate| is_direct_loopback_address(&candidate.address));
        let hosts_loopback = if needs_hosts_check {
            Some(
                load_hosts_loopback_set(&self.inner.hosts_file_path)
                    .await
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        let mut uniform_class: Option<PinnableClass> = None;
        for candidate in &resolved {
            let decision = self.evaluate_address_inner(
                &normalized,
                port,
                &candidate.address,
                hosts_loopback.as_ref(),
            );
            if !decision.allowed {
                return Err(EgressError::denied(
                    decision
                        .reason
                        .unwrap_or_else(|| "Target blocked by egress policy.".to_string()),
                ));
            }
            let class = match decision.address_class {
                AddressClass::Public => PinnableClass::Public,
                AddressClass::Loopback => PinnableClass::Loopback,
                AddressClass::Private => PinnableClass::Private,
                _ => {
                    return Err(EgressError::denied(
                        "Target blocked by egress policy: reserved target address.",
                    ));
                }
            };
            match uniform_class {
                None => uniform_class = Some(class),
                Some(existing) if existing != class => {
                    return Err(EgressError::denied(
                        "Target blocked by egress policy: mixed address classes.",
                    ));
                }
                _ => {}
            }
        }
        let uniform_class = uniform_class.ok_or_else(|| {
            EgressError::denied("Target blocked by egress policy: unclassified target.")
        })?;
        if literal.is_none() && !is_loopback_host_name(&normalized) {
            self.inner.pin_store.enforce(&normalized, uniform_class)?;
        }
        Ok(resolved)
    }

    async fn resolve_host(
        &self,
        normalized: &str,
        port: u16,
    ) -> Result<Vec<ResolvedAddress>, EgressError> {
        if let Some(resolver) = &self.inner.resolver {
            return resolver(normalized.to_string())
                .await
                .map_err(EgressError::other);
        }
        let addrs = tokio::net::lookup_host((normalized, port))
            .await
            .map_err(|error| {
                EgressError::other(format!(
                    "Could not resolve target host: {normalized}: {error}"
                ))
            })?;
        let mut out = Vec::new();
        for addr in addrs {
            let ip = addr.ip();
            let entry = ResolvedAddress {
                address: ip.to_string(),
                family: if ip.is_ipv4() { 4 } else { 6 },
            };
            if !out.iter().any(|existing: &ResolvedAddress| {
                existing.address == entry.address && existing.family == entry.family
            }) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// Resolves and connects only to verified IPs.
    pub async fn resolve_and_connect(
        &self,
        host: &str,
        port: u16,
        timeout_ms: u64,
    ) -> Result<TcpStream, EgressError> {
        let verified = self.resolve_target(host, port).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut last_error: Option<String> = None;
        for entry in verified {
            let ip: IpAddr = entry.address.parse().map_err(|_| {
                EgressError::other(format!("Could not resolve target host: {}", entry.address))
            })?;
            let addr = SocketAddr::new(ip, port);
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(EgressError::other(
                    "Browser tunnel target connection timed out.",
                ));
            }
            match tokio::time::timeout(remaining, TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Ok(Err(error)) => {
                    last_error = Some(error.to_string());
                }
                Err(_) => {
                    return Err(EgressError::other(
                        "Browser tunnel target connection timed out.",
                    ));
                }
            }
        }
        Err(EgressError::other(last_error.unwrap_or_else(|| {
            "Browser tunnel target connection failed.".to_string()
        })))
    }
}

pub fn normalize_host(host: &str) -> String {
    let trimmed = host.trim();
    let trimmed = trimmed.strip_prefix('[').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix(']').unwrap_or(trimmed);
    trimmed.trim_end_matches('.').to_ascii_lowercase()
}

pub fn is_metadata_host(host: &str) -> bool {
    let normalized = normalize_host(host);
    METADATA_HOSTS.contains(&normalized.as_str())
        || normalized.ends_with(".metadata.google.internal")
}

fn is_reserved_localhost_domain(normalized: &str) -> bool {
    normalized == "localhost" || normalized.ends_with(".localhost")
}

pub fn is_loopback_host_name(host: &str) -> bool {
    let normalized = normalize_host(host);
    if is_reserved_localhost_domain(&normalized) {
        return true;
    }
    match parse_ip_literal(&normalized) {
        Some(literal) => is_direct_loopback_address(&literal.address),
        None => false,
    }
}

/// Strict direct-loopback check (127.0.0.0/8, ::1, ::ffff:127.0.0.0/8).
pub fn is_direct_loopback_address(input: &str) -> bool {
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.contains('%') {
        return false;
    }
    let Ok(ip) = trimmed.parse::<IpAddr>() else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => v4.octets()[0] == 127,
        IpAddr::V6(v6) => {
            let g = v6_groups(v6);
            if g[0..7] == [0, 0, 0, 0, 0, 0, 0] && g[7] == 1 {
                return true;
            }
            g[0] == 0
                && g[1] == 0
                && g[2] == 0
                && g[3] == 0
                && g[4] == 0
                && g[5] == 0xffff
                && (g[6] >> 8) == 127
        }
    }
}

fn v6_groups(v6: Ipv6Addr) -> [u16; 8] {
    v6.segments()
}

/// Parses an IPv4 literal (including decimal, octal, hex, shorthand
/// WHATWG forms) or IPv6 literal.
pub fn parse_ip_literal(host: &str) -> Option<ResolvedAddress> {
    let normalized = normalize_host(host);
    if normalized.is_empty() {
        return None;
    }
    let bare = match normalized.split_once('%') {
        Some((head, _)) => head.to_string(),
        None => normalized.clone(),
    };
    if bare.parse::<Ipv4Addr>().is_ok() {
        return Some(ResolvedAddress {
            address: bare,
            family: 4,
        });
    }
    if bare.parse::<Ipv6Addr>().is_ok() {
        return Some(ResolvedAddress {
            address: bare,
            family: 6,
        });
    }
    if !bare.contains(':')
        && !bare.is_empty()
        && bare
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == 'x' || c == 'X' || c == '.')
        && let Some(ip) = parse_whatwg_ipv4(&bare)
    {
        return Some(ResolvedAddress {
            address: ip.to_string(),
            family: 4,
        });
    }
    None
}

fn parse_whatwg_ipv4(input: &str) -> Option<Ipv4Addr> {
    let mut parts: Vec<&str> = input.split('.').collect();
    if parts.last().is_some_and(|last| last.is_empty()) {
        parts.pop();
    }
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut numbers: Vec<u64> = Vec::with_capacity(parts.len());
    for part in &parts {
        if part.is_empty() {
            return None;
        }
        let (radix, digits) =
            if let Some(rest) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
                (16, rest)
            } else if part.len() > 1 && part.starts_with('0') {
                (8, &part[1..])
            } else {
                (10, *part)
            };
        if digits.is_empty() {
            numbers.push(0);
            continue;
        }
        let value = u64::from_str_radix(digits, radix).ok()?;
        numbers.push(value);
    }
    for (index, value) in numbers.iter().enumerate() {
        if index < numbers.len() - 1 && *value > 255 {
            return None;
        }
    }
    if numbers.len() == 1 {
        if numbers[0] >= (1u64 << 32) {
            return None;
        }
        return Some(Ipv4Addr::from(numbers[0] as u32));
    }
    let last = *numbers.last()?;
    let remaining = 4usize.checked_sub(numbers.len() - 1)?;
    let limit = 256u64.checked_pow(remaining as u32)?;
    if last >= limit {
        return None;
    }
    let mut value: u32 = 0;
    for number in &numbers[..numbers.len() - 1] {
        value = (value << 8) | *number as u32;
    }
    value = (value << (8 * remaining)) | last as u32;
    Some(Ipv4Addr::from(value))
}

pub fn classify_ip(input: &str) -> AddressClass {
    let address = match input.split_once('%') {
        Some((head, _)) => head.trim().to_ascii_lowercase(),
        None => input.trim().to_ascii_lowercase(),
    };
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => classify_ipv4(v4),
        Ok(IpAddr::V6(v6)) => classify_ipv6(v6),
        Err(_) => AddressClass::Reserved,
    }
}

fn classify_ipv4(ip: Ipv4Addr) -> AddressClass {
    let [a, b, c, d] = ip.octets();
    if a == 0 || a >= 224 {
        return AddressClass::Reserved;
    }
    if a == 127 {
        return AddressClass::Loopback;
    }
    if a == 169 && b == 254 {
        return AddressClass::Metadata;
    }
    if a == 100 && b == 100 && c == 100 && d == 200 {
        return AddressClass::Metadata;
    }
    if a == 10 {
        return AddressClass::Private;
    }
    if a == 172 && (16..=31).contains(&b) {
        return AddressClass::Private;
    }
    if a == 192 && b == 168 {
        return AddressClass::Private;
    }
    if a == 100 && (64..=127).contains(&b) {
        return AddressClass::Private;
    }
    AddressClass::Public
}

fn classify_ipv6(v6: Ipv6Addr) -> AddressClass {
    let groups = v6_groups(v6);
    if groups.iter().all(|g| *g == 0) {
        return AddressClass::Reserved;
    }
    if groups[0..7] == [0, 0, 0, 0, 0, 0, 0] && groups[7] == 1 {
        return AddressClass::Loopback;
    }
    if (groups[0] & 0xff00) == 0xff00 {
        return AddressClass::Reserved;
    }
    if groups[0] == 0x0100 && groups[1] == 0 && groups[2] == 0 && groups[3] == 0 {
        return AddressClass::Reserved;
    }
    if groups[0] == 0x0064 && groups[1] == 0xff9b && groups[2] == 1 {
        return AddressClass::Reserved;
    }
    if (groups[0] & 0xffc0) == 0xfe80 || (groups[0] & 0xffc0) == 0xfec0 {
        return AddressClass::Metadata;
    }
    if groups[0] == 0xfd00
        && groups[1] == 0x0ec2
        && groups[2] == 0
        && groups[3] == 0
        && groups[4] == 0
        && groups[5] == 0
        && groups[6] == 0
        && groups[7] == 0x0254
    {
        return AddressClass::Metadata;
    }
    let is_mapped = groups[0] == 0
        && groups[1] == 0
        && groups[2] == 0
        && groups[3] == 0
        && ((groups[4] == 0 && groups[5] == 0xffff) || (groups[4] == 0xffff && groups[5] == 0));
    let is_nat64 = groups[0] == 0x0064
        && groups[1] == 0xff9b
        && groups[2] == 0
        && groups[3] == 0
        && groups[4] == 0
        && groups[5] == 0;
    if is_mapped || is_nat64 {
        let embedded = Ipv4Addr::from(((groups[6] as u32) << 16) | groups[7] as u32);
        return classify_ipv4(embedded);
    }
    if groups[0] == 0x2002 {
        let embedded = Ipv4Addr::from(((groups[1] as u32) << 16) | groups[2] as u32);
        return classify_ipv4(embedded);
    }
    if (groups[0] & 0xfe00) == 0xfc00 {
        return AddressClass::Private;
    }
    AddressClass::Public
}

/// Parses OS hosts-file entries unambiguously mapped to direct
/// loopback addresses.
pub fn parse_hosts_loopback_entries(content: &str) -> HashSet<String> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut loopback_hosts: HashSet<String> = HashSet::new();
    let mut non_loopback_hosts: HashSet<String> = HashSet::new();
    for raw_line in stripped.split('\n') {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line = match raw_line.split_once('#') {
            Some((head, _)) => head.trim(),
            None => raw_line.trim(),
        };
        if line.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        let is_loopback = is_direct_loopback_address(tokens[0]);
        for token in &tokens[1..] {
            let alias = normalize_host(token);
            if alias.is_empty() || is_metadata_host(&alias) || parse_ip_literal(&alias).is_some() {
                continue;
            }
            if is_loopback {
                loopback_hosts.insert(alias);
            } else {
                non_loopback_hosts.insert(alias);
            }
        }
    }
    for conflicted in non_loopback_hosts {
        loopback_hosts.remove(&conflicted);
    }
    loopback_hosts
}

/// File identity used to invalidate the hosts-file cache (upstream
/// compares open-descriptor dev/ino/mtime/ctime/size).
#[derive(Clone, Debug, PartialEq, Eq)]
struct HostsFileIdentity {
    dev: u64,
    ino: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    size: u64,
}

impl HostsFileIdentity {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos() as i128)
            .unwrap_or(0);
        #[cfg(unix)]
        let (dev, ino, ctime_ns) = {
            use std::os::unix::fs::MetadataExt as _;
            (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128,
            )
        };
        #[cfg(not(unix))]
        let (dev, ino, ctime_ns) = {
            let created = metadata
                .created()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos() as i128)
                .unwrap_or(0);
            (0, 0, created)
        };
        Self {
            dev,
            ino,
            mtime_ns,
            ctime_ns,
            size: metadata.len(),
        }
    }
}

struct CachedHosts {
    identity: HostsFileIdentity,
    hosts: HashSet<String>,
}

fn hosts_cache() -> &'static Mutex<HashMap<PathBuf, CachedHosts>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedHosts>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hosts_load_locks() -> &'static Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hosts_load_lock(path: &std::path::Path) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = hosts_load_locks().lock().unwrap_or_else(|p| p.into_inner());
    if locks.len() > 64 {
        locks.clear();
    }
    locks
        .entry(path.to_path_buf())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Opens the OS hosts file, validates it (regular, <= 1 MiB), caches
/// the parsed set by file identity/timestamps/size (up to 16 paths),
/// and coalesces concurrent loads per path (upstream
/// `loadHostsLoopbackSet`).
pub async fn load_hosts_loopback_set(path: &std::path::Path) -> std::io::Result<HashSet<String>> {
    let lock = hosts_load_lock(path);
    let _guard = lock.lock().await;
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(_) => {
            hosts_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(path);
            return Ok(HashSet::new());
        }
    };
    if !metadata.is_file() || metadata.len() > MAX_HOSTS_FILE_BYTES as u64 {
        hosts_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(path);
        return Ok(HashSet::new());
    }
    let identity = HostsFileIdentity::from_metadata(&metadata);
    if let Some(cached) = hosts_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(path)
        .filter(|cached| cached.identity == identity)
    {
        return Ok(cached.hosts.clone());
    }
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(_) => {
            hosts_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(path);
            return Ok(HashSet::new());
        }
    };
    if bytes.len() > MAX_HOSTS_FILE_BYTES {
        hosts_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(path);
        return Ok(HashSet::new());
    }
    let text = String::from_utf8_lossy(&bytes);
    let hosts = parse_hosts_loopback_entries(&text);
    {
        let mut cache = hosts_cache().lock().unwrap_or_else(|p| p.into_inner());
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(
            path.to_path_buf(),
            CachedHosts {
                identity,
                hosts: hosts.clone(),
            },
        );
    }
    Ok(hosts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_resolver(entries: Vec<(&'static str, &'static str, u8)>) -> Resolver {
        Arc::new(move |host: String| {
            let results: Vec<ResolvedAddress> = entries
                .iter()
                .filter(|(name, _, _)| *name == host)
                .map(|(_, address, family)| ResolvedAddress {
                    address: (*address).to_string(),
                    family: *family,
                })
                .collect();
            Box::pin(async move { Ok(results) }) as ResolverFuture
        })
    }

    #[test]
    fn classifies_addresses_literals_and_hosts_entries() {
        assert_eq!(classify_ip("127.0.0.1"), AddressClass::Loopback);
        assert_eq!(classify_ip("10.1.2.3"), AddressClass::Private);
        assert_eq!(classify_ip("172.16.0.1"), AddressClass::Private);
        assert_eq!(classify_ip("192.168.1.1"), AddressClass::Private);
        assert_eq!(classify_ip("100.64.0.1"), AddressClass::Private);
        assert_eq!(classify_ip("169.254.169.254"), AddressClass::Metadata);
        assert_eq!(classify_ip("100.100.100.200"), AddressClass::Metadata);
        assert_eq!(classify_ip("8.8.8.8"), AddressClass::Public);
        assert_eq!(classify_ip("0.0.0.0"), AddressClass::Reserved);
        assert_eq!(classify_ip("224.0.0.1"), AddressClass::Reserved);
        assert_eq!(classify_ip("240.0.0.1"), AddressClass::Reserved);
        assert_eq!(classify_ip("::1"), AddressClass::Loopback);
        assert_eq!(classify_ip("::"), AddressClass::Reserved);
        assert_eq!(classify_ip("ff02::1"), AddressClass::Reserved);
        assert_eq!(classify_ip("fd00:ec2::254"), AddressClass::Metadata);
        assert_eq!(classify_ip("fe80::1"), AddressClass::Metadata);
        assert_eq!(classify_ip("fc00::1"), AddressClass::Private);
        assert_eq!(
            classify_ip("64:ff9b::169.254.169.254"),
            AddressClass::Metadata
        );
        assert_eq!(classify_ip("64:ff9b::8.8.8.8"), AddressClass::Public);
        assert_eq!(classify_ip("64:ff9b:1::8.8.8.8"), AddressClass::Reserved);
        assert_eq!(classify_ip("2002:7f00:1::"), AddressClass::Loopback);
        assert_eq!(classify_ip("::ffff:127.0.0.1"), AddressClass::Loopback);

        assert!(is_direct_loopback_address("127.0.0.1"));
        assert!(is_direct_loopback_address("127.1.2.3"));
        assert!(is_direct_loopback_address("::1"));
        assert!(is_direct_loopback_address("::ffff:7f00:1"));
        assert!(!is_direct_loopback_address("64:ff9b::7f00:1"));
        assert!(!is_direct_loopback_address("fe80::1%eth0"));

        assert_eq!(parse_ip_literal("2130706433").unwrap().address, "127.0.0.1");
        assert_eq!(parse_ip_literal("0x7f000001").unwrap().address, "127.0.0.1");
        assert_eq!(parse_ip_literal("0177.0.0.1").unwrap().address, "127.0.0.1");
        assert_eq!(parse_ip_literal("127.1").unwrap().address, "127.0.0.1");
        assert!(parse_ip_literal("not-an-ip").is_none());
        assert!(is_loopback_host_name("localhost"));
        assert!(is_loopback_host_name("foo.localhost"));
        assert!(is_loopback_host_name("127.0.0.1"));
        assert!(!is_loopback_host_name("example.com"));
        assert!(is_metadata_host("metadata.google.internal"));
        assert!(is_metadata_host("METADATA."));

        let hosts = parse_hosts_loopback_entries(
            "\u{feff}# comment\n127.0.0.1 dev.test alias.test\n10.0.0.1 dup.test\n127.0.0.1 dup.test\n127.0.0.1 metadata\n127.0.0.1 0177.0.0.1\n127.0.0.1 bad.test # trail\n2002:7f00:1:: mapped.test\n",
        );
        assert!(hosts.contains("dev.test"));
        assert!(hosts.contains("alias.test"));
        assert!(!hosts.contains("dup.test"));
        assert!(!hosts.contains("metadata"));
        assert!(hosts.contains("bad.test"));
        assert!(!hosts.contains("mapped.test"));
    }

    #[test]
    fn policy_evaluates_grants_ports_and_localhost_rules() {
        let policy = make_policy(AttachmentPolicyOptions {
            allow_private_lan: Some(false),
            reserved_local_ports: Some(Arc::new(|| HashSet::from([3000]))),
            ..Default::default()
        });
        assert!(
            policy
                .evaluate_address("localhost", 8080, "127.0.0.1")
                .allowed
        );
        assert!(
            policy
                .evaluate_address("127.0.0.1", 8080, "127.0.0.1")
                .allowed
        );
        let reserved = policy.evaluate_address("localhost", 3000, "127.0.0.1");
        assert!(!reserved.allowed);
        assert_eq!(
            reserved.reason.unwrap(),
            "Target blocked by egress policy: protected local port."
        );
        assert!(
            !policy
                .evaluate_address("dev.example", 8080, "127.0.0.1")
                .allowed
        );
        assert!(!policy.evaluate_address("metadata", 80, "8.8.8.8").allowed);
        assert!(
            !policy
                .evaluate_address("example.com", 80, "169.254.169.254")
                .allowed
        );
        assert!(
            !policy
                .evaluate_address("foo.localhost", 8080, "8.8.8.8")
                .allowed
        );
        assert!(
            !policy
                .evaluate_address("hooks.localhost", 8080, "192.168.1.1")
                .allowed
        );
        let private = policy.evaluate_address("192.168.1.5", 8080, "192.168.1.5");
        assert!(!private.allowed);
        policy.grant("192.168.1.5", 8080, &[8081]).unwrap();
        assert!(
            policy
                .evaluate_address("192.168.1.5", 8080, "192.168.1.5")
                .allowed
        );
        assert!(
            policy
                .evaluate_address("192.168.1.5", 8081, "192.168.1.5")
                .allowed
        );
        assert!(
            !policy
                .evaluate_address("192.168.1.5", 9999, "192.168.1.5")
                .allowed
        );
        assert!(policy.grant("metadata", 80, &[]).is_err());
        assert!(policy.grant("169.254.169.254", 80, &[]).is_err());
        assert!(policy.grant("192.168.1.5", 22, &[]).is_err());
        assert!(policy.grant("192.168.1.5", 8080, &[23]).is_err());
        policy.grant("dev.example", 8080, &[]).unwrap();
        assert!(
            policy
                .evaluate_address("dev.example", 8080, "127.0.0.1")
                .allowed
        );
        let allow_lan = make_policy(AttachmentPolicyOptions {
            allow_private_lan: Some(true),
            ..Default::default()
        });
        assert!(
            allow_lan
                .evaluate_address("192.168.1.5", 8080, "192.168.1.5")
                .allowed
        );
    }

    #[tokio::test]
    async fn resolve_target_checks_classes_pins_and_hosts_file() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        std::fs::write(&hosts, "127.0.0.1 hosts-dev.test\n10.0.0.2 private.test\n").unwrap();
        let resolver = fixed_resolver(vec![
            ("hosts-dev.test", "127.0.0.1", 4),
            ("public.test", "8.8.8.8", 4),
            ("change.test", "8.8.8.8", 4),
            ("mixed.test", "8.8.8.8", 4),
            ("mixed.test", "10.0.0.1", 4),
            ("private.test", "10.0.0.2", 4),
        ]);
        let policy = make_policy(AttachmentPolicyOptions {
            hosts_file_path: Some(hosts.clone()),
            resolver: Some(resolver),
            allow_private_lan: Some(true),
            ..Default::default()
        });
        assert!(policy.resolve_target("hosts-dev.test", 8080).await.is_ok());
        let public = policy.resolve_target("public.test", 443).await.unwrap();
        assert_eq!(public[0].address, "8.8.8.8");
        assert!(policy.resolve_target("mixed.test", 443).await.is_err());
        assert!(policy.resolve_target("metadata", 80).await.is_err());
        let pin_store = Arc::new(PinStore::new(10, 10));
        let policy_public = make_policy(AttachmentPolicyOptions {
            resolver: Some(fixed_resolver(vec![("change.test", "8.8.8.8", 4)])),
            pin_store: Some(pin_store.clone()),
            ..Default::default()
        });
        policy_public
            .resolve_target("change.test", 443)
            .await
            .unwrap();
        let policy_local = make_policy(AttachmentPolicyOptions {
            resolver: Some(fixed_resolver(vec![("change.test", "10.0.0.1", 4)])),
            allow_private_lan: Some(true),
            pin_store: Some(pin_store.clone()),
            ..Default::default()
        });
        let changed = policy_local
            .resolve_target("change.test", 443)
            .await
            .unwrap_err();
        assert!(changed.denied);
        assert!(changed.message.contains("DNS address class changed"));
        let policy_plain = make_policy(AttachmentPolicyOptions {
            resolver: Some(fixed_resolver(vec![("hosts-dev.test", "127.0.0.1", 4)])),
            ..Default::default()
        });
        let refused = policy_plain
            .resolve_target("hosts-dev.test", 8080)
            .await
            .unwrap_err();
        assert!(refused.denied);
        assert_eq!(
            refused.message,
            "Target blocked by egress policy: loopback target is not authorized."
        );
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    #[tokio::test]
    async fn pin_capacity_separates_public_and_local_and_is_consistent() {
        let pin_store = Arc::new(PinStore::new(1, 1));
        let resolver = fixed_resolver_for_extra(vec![
            ("a.test", "8.8.8.8", 4),
            ("b.test", "8.8.8.8", 4),
            ("c.local", "127.0.0.1", 4),
            ("d.local", "127.0.0.1", 4),
        ]);
        let policy = make_policy(AttachmentPolicyOptions {
            resolver: Some(resolver),
            pin_store: Some(pin_store.clone()),
            ..Default::default()
        });
        policy.grant("c.local", 8080, &[]).unwrap();
        policy.grant("d.local", 8080, &[]).unwrap();
        policy.resolve_target("a.test", 443).await.unwrap();
        let public_full = policy.resolve_target("b.test", 443).await.unwrap_err();
        assert!(public_full.message.contains("DNS pin capacity exceeded"));
        policy.resolve_target("c.local", 8080).await.unwrap();
        let local_full = policy.resolve_target("d.local", 8080).await.unwrap_err();
        assert!(
            local_full
                .message
                .contains("local DNS pin capacity exceeded")
        );
        // Existing pins still resolve consistently.
        policy.resolve_target("a.test", 443).await.unwrap();
        policy.resolve_target("c.local", 8080).await.unwrap();
    }

    #[tokio::test]
    async fn hosts_file_cache_invalidates_on_change_and_clears_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts");
        std::fs::write(
            &path,
            "127.0.0.1 cache-a.test
",
        )
        .unwrap();
        let first = load_hosts_loopback_set(&path).await.unwrap();
        assert!(first.contains("cache-a.test"));
        let cached = load_hosts_loopback_set(&path).await.unwrap();
        assert_eq!(cached, first);
        std::fs::write(
            &path,
            "127.0.0.1 cache-b.test extra.test
",
        )
        .unwrap();
        let updated = load_hosts_loopback_set(&path).await.unwrap();
        assert!(updated.contains("cache-b.test"));
        assert!(!updated.contains("cache-a.test"));
        std::fs::remove_file(&path).unwrap();
        let missing = load_hosts_loopback_set(&path).await.unwrap();
        assert!(missing.is_empty());
        assert!(
            !hosts_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&path)
        );
    }

    fn fixed_resolver_for_extra(entries: Vec<(&'static str, &'static str, u8)>) -> Resolver {
        Arc::new(move |host: String| {
            let results: Vec<ResolvedAddress> = entries
                .iter()
                .filter(|(name, _, _)| *name == host)
                .map(|(_, address, family)| ResolvedAddress {
                    address: (*address).to_string(),
                    family: *family,
                })
                .collect();
            Box::pin(async move { Ok(results) }) as ResolverFuture
        })
    }
}
