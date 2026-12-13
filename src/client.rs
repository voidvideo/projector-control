//! Network projector operations built directly on `display-control`.
//!
//! Each worker runs on a dedicated single-thread Tokio runtime and honors
//! explicit cancellation without retrying or replaying projector commands.
use crate::{Config, DiscoveredProjector};
use display_control::{
    CommandEvidence, DisplayBackend, PowerState, PowerTarget,
    jvc::{self, Authentication, Catalog, Firmware, JvcProjector},
    vivitek::{ProjectorId, VivitekProjector},
};
use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr, UdpSocket},
    time::Duration,
};
use tokio::sync::oneshot;

pub const DEFAULT_JVC_PORT: u16 = 20554;
pub const DEFAULT_VIVITEK_PORT: u16 = 23;
pub const IO_DEADLINE: Duration = Duration::from_secs(5);
pub const DISCOVERY_WINDOW: Duration = Duration::from_secs(3);

/// Snapshot acquired by opening a projector handle and querying its live power state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionSnapshot {
    pub backend: String,
    pub endpoint: String,
    pub model: String,
    pub catalog: String,
    pub firmware: String,
    pub power: String,
}

/// Result of a bounded JVC SDDP discovery pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryOutcome {
    pub local_interface: String,
    pub projectors: Vec<DiscoveredProjector>,
    pub rejected_count: usize,
}

/// Outcome of an explicit power command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowerOutcome {
    pub snapshot: ConnectionSnapshot,
    pub evidence: CommandEvidence,
}

/// Validate a saved configuration before issuing any network I/O.
pub fn validate_endpoint(config: &Config) -> Result<String, String> {
    let host = config.host.trim();
    if host.is_empty() {
        return Err("Enter a projector IP address or hostname first".into());
    }
    let port = u16::try_from(config.port)
        .ok()
        .filter(|&p| p >= 1)
        .ok_or_else(|| "Port must be between 1 and 65535".to_string())?;
    if host.contains(':') && !host.starts_with('[') {
        Ok(format!("[{host}]:{port}"))
    } else {
        Ok(format!("{host}:{port}"))
    }
}

/// Build the explicit JVC authentication mode from configuration without probing or fallback.
pub fn jvc_authentication(config: &Config) -> Result<Authentication, String> {
    match config.jvc_auth.as_str() {
        "none" => Ok(Authentication::none()),
        "padded" => Authentication::padded(&config.jvc_password).map_err(|e| e.to_string()),
        "sha256" => Authentication::sha256(&config.jvc_password).map_err(|e| e.to_string()),
        other => Err(format!("Unsupported JVC authentication mode: {other}")),
    }
}

/// Parse an explicit local IPv4 discovery interface or query the OS multicast route.
pub fn resolve_discovery_interface(configured: &str) -> Result<Ipv4Addr, String> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        let addr: Ipv4Addr = trimmed
            .parse()
            .map_err(|_| format!("Invalid IPv4 discovery interface: {trimmed}"))?;
        if addr.is_unspecified() || addr.is_multicast() {
            return Err("Discovery interface must be a unicast IPv4 address".into());
        }
        return Ok(addr);
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| format!("Could not query local network interface: {e}"))?;
    socket
        .connect((Ipv4Addr::new(239, 255, 255, 250), 1902))
        .map_err(|e| {
            format!(
                "Could not determine a local IPv4 interface for discovery ({e}); enter Discovery Interface manually"
            )
        })?;
    match socket.local_addr().map(|a| a.ip()) {
        Ok(IpAddr::V4(ip)) if !ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast() => {
            Ok(ip)
        }
        _ => Err(
            "No unicast IPv4 LAN interface was detected; enter Discovery Interface manually".into(),
        ),
    }
}

fn run_cancellable<T, F>(cancel: oneshot::Receiver<()>, fut: F) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Could not start projector I/O runtime: {e}"))?;
    runtime.block_on(async move {
        tokio::select! {
            biased;
            _ = cancel => Err("Operation cancelled".into()),
            result = fut => result,
        }
    })
}

/// Perform a bounded JVC SDDP discovery scan on the selected IPv4 interface.
pub fn discover_jvc(
    interface_override: &str,
    window: Duration,
    cancel: oneshot::Receiver<()>,
) -> Result<DiscoveryOutcome, String> {
    let local_ip = resolve_discovery_interface(interface_override)?;
    run_cancellable(cancel, async move {
        let report = jvc::discovery::discover(local_ip, window)
            .await
            .map_err(|e| e.to_string())?;
        let mut projectors = Vec::new();
        for candidate in report.candidates {
            let ip = candidate.source.ip().to_string();
            let model = candidate
                .headers
                .get("model")
                .cloned()
                .unwrap_or_else(|| "JVC Projector".into());
            let manufacturer = candidate
                .headers
                .get("manufacturer")
                .cloned()
                .unwrap_or_else(|| "JVC".into());
            let mac = candidate.headers.get("from").cloned().unwrap_or_default();
            if projectors
                .iter()
                .any(|existing: &DiscoveredProjector| existing.ip == ip)
            {
                continue;
            }
            projectors.push(DiscoveredProjector {
                ip,
                model,
                manufacturer,
                mac,
            });
        }
        projectors.sort_by(|a, b| a.ip.cmp(&b.ip));
        Ok(DiscoveryOutcome {
            local_interface: local_ip.to_string(),
            projectors,
            rejected_count: report.rejected.len(),
        })
    })
}

/// Open a read-only projector handle, read identity/firmware and live power state, then close it.
pub fn connect_and_query(
    config: &Config,
    deadline: Duration,
    cancel: oneshot::Receiver<()>,
) -> Result<ConnectionSnapshot, String> {
    let config = config.clone();
    run_cancellable(cancel, async move {
        let endpoint = validate_endpoint(&config)?;
        match config.backend.as_str() {
            "jvc" => {
                let auth = jvc_authentication(&config)?;
                let mut projector =
                    JvcProjector::open_authenticated(endpoint.as_str(), auth, deadline)
                        .await
                        .map_err(|e| e.to_string())?;
                let power = projector
                    .query_power_state()
                    .await
                    .map_err(|e| e.to_string())?;
                let snapshot = jvc_snapshot(&endpoint, &projector, power)?;
                let _ = projector.close().await;
                Ok(snapshot)
            }
            "vivitek" => {
                let id = vivitek_id(&config)?;
                let mut projector = VivitekProjector::open_with_id(endpoint.as_str(), id, deadline)
                    .await
                    .map_err(|e| e.to_string())?;
                let power = projector
                    .query_power_state()
                    .await
                    .map_err(|e| e.to_string())?;
                let snapshot = vivitek_snapshot(&endpoint, &projector, power)?;
                let _ = projector.close().await;
                Ok(snapshot)
            }
            other => Err(format!("Unsupported projector backend: {other}")),
        }
    })
}

/// Open a projector handle, issue an explicit power command, and report the protocol receipt.
pub fn set_power(
    config: &Config,
    target: PowerTarget,
    deadline: Duration,
    cancel: oneshot::Receiver<()>,
) -> Result<PowerOutcome, String> {
    let config = config.clone();
    run_cancellable(cancel, async move {
        let endpoint = validate_endpoint(&config)?;
        match config.backend.as_str() {
            "jvc" => {
                let auth = jvc_authentication(&config)?;
                let mut projector =
                    JvcProjector::open_authenticated(endpoint.as_str(), auth, deadline)
                        .await
                        .map_err(|e| e.to_string())?;
                let receipt = projector
                    .set_power(target)
                    .await
                    .map_err(|e| e.to_string())?;
                // Preserve the acquired metadata without fabricating post-command power state.
                let snapshot = jvc_snapshot_without_power(&endpoint, &projector)?;
                let _ = projector.close().await;
                Ok(PowerOutcome {
                    snapshot,
                    evidence: receipt.evidence(),
                })
            }
            "vivitek" => {
                let id = vivitek_id(&config)?;
                let mut projector = VivitekProjector::open_with_id(endpoint.as_str(), id, deadline)
                    .await
                    .map_err(|e| e.to_string())?;
                let receipt = projector
                    .set_power(target)
                    .await
                    .map_err(|e| e.to_string())?;
                let snapshot = vivitek_snapshot_without_power(&endpoint, &projector)?;
                let _ = projector.close().await;
                Ok(PowerOutcome {
                    snapshot,
                    evidence: receipt.evidence(),
                })
            }
            other => Err(format!("Unsupported projector backend: {other}")),
        }
    })
}

fn vivitek_id(config: &Config) -> Result<ProjectorId, String> {
    let raw = u8::try_from(config.vivitek_id)
        .map_err(|_| "Vivitek projector ID must be between 0 and 98".to_string())?;
    if raw == 99 {
        return Err("Broadcast projector ID 99 cannot open a device handle".into());
    }
    ProjectorId::new(raw).map_err(|e| e.to_string())
}

fn jvc_snapshot(
    endpoint: &str,
    projector: &JvcProjector,
    power: PowerState,
) -> Result<ConnectionSnapshot, String> {
    let mut snapshot = jvc_snapshot_without_power(endpoint, projector)?;
    snapshot.power = format_power_state(power).into();
    Ok(snapshot)
}

fn jvc_snapshot_without_power(
    endpoint: &str,
    projector: &JvcProjector,
) -> Result<ConnectionSnapshot, String> {
    let info = projector.information().map_err(|e| e.to_string())?;
    Ok(ConnectionSnapshot {
        backend: "JVC D-ILA".into(),
        endpoint: endpoint.into(),
        model: info.identity().trim().to_owned(),
        catalog: format_jvc_catalog(info.catalog()).into(),
        firmware: format_jvc_firmware(info.firmware()),
        power: String::new(),
    })
}

fn vivitek_snapshot(
    endpoint: &str,
    projector: &VivitekProjector,
    power: PowerState,
) -> Result<ConnectionSnapshot, String> {
    let mut snapshot = vivitek_snapshot_without_power(endpoint, projector)?;
    snapshot.power = format_power_state(power).into();
    Ok(snapshot)
}

fn vivitek_snapshot_without_power(
    endpoint: &str,
    projector: &VivitekProjector,
) -> Result<ConnectionSnapshot, String> {
    let info = projector.information().map_err(|e| e.to_string())?;
    Ok(ConnectionSnapshot {
        backend: "Vivitek DH4665Z-BK".into(),
        endpoint: endpoint.into(),
        model: format!("{} (ID {})", info.model(), info.projector_id()),
        catalog: String::new(),
        firmware: info.firmware().trim().to_owned(),
        power: String::new(),
    })
}

pub fn format_power_state(state: PowerState) -> &'static str {
    match state {
        PowerState::On => "On",
        PowerState::Standby => "Standby",
        PowerState::Warming => "Warming",
        PowerState::Cooling => "Cooling",
        PowerState::Fault => "Fault",
    }
}

pub fn format_jvc_catalog(catalog: Catalog) -> &'static str {
    match catalog {
        Catalog::Commands2015 => "JVC 2015",
        Catalog::Commands2018 => "JVC 2018",
        Catalog::Commands2021 => "JVC 2021",
        Catalog::Commands2024 => "JVC 2024",
        Catalog::Commands2025 => "JVC 2025",
        Catalog::Unknown => "Unknown catalog",
    }
}

pub fn format_jvc_firmware(firmware: &Firmware) -> String {
    match firmware {
        Firmware::Available { raw } => raw.trim().to_owned(),
        Firmware::DeferredUntilPowerOn => "Deferred until power on".into(),
    }
}

pub fn format_command_evidence(evidence: CommandEvidence) -> &'static str {
    match evidence {
        CommandEvidence::Sent => "sent",
        CommandEvidence::Acknowledged => "acknowledged",
        CommandEvidence::Confirmed => "confirmed",
    }
}
