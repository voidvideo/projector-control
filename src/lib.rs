//! Open-source VoidVideo projector control plugin built on `display-control`.
//!
//! Provides bounded JVC SDDP discovery, read-only connection/status queries,
//! and explicit power control for JVC D-ILA and Vivitek DH4665Z-BK projectors.
pub mod client;
mod managed;

use client::{ConnectionSnapshot, DISCOVERY_WINDOW, DiscoveryOutcome, IO_DEADLINE, PowerOutcome};
use display_control::PowerTarget;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use tokio::sync::oneshot;
use void_plugin::app::InboxSender;
use void_plugin::authoring::{DialogAction, DialogContent, LogLevel, Toast};
use void_plugin::{prelude::*, worker::OwnedThread};

pub const PLUGIN_ID: &str = "net.voidvideo.projector_control";
pub const PLUGIN_NAME: &str = "Projector Control";
pub const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Persisted projector connection configuration (`config/net.voidvideo.projector_control/settings`).
#[derive(Clone, Debug, PartialEq, Eq, void_plugin::Settings)]
#[settings(
    validate = validate_config,
    default_missing,
    schema_id = "net.voidvideo.projector_control.Config",
    revision = 1
)]
pub struct Config {
    #[setting(
        default = String::from("jvc"),
        label = "Projector Backend",
        description = "Protocol family used to communicate with the projector",
        choices = [("jvc", "JVC D-ILA"), ("vivitek", "Vivitek DH4665Z-BK")]
    )]
    pub backend: String,
    #[setting(
        default = String::new(),
        label = "Address",
        description = "Projector IP address or hostname on the local network"
    )]
    pub host: String,
    #[setting(
        default = 20554,
        min = 1,
        max = 65535,
        increment = 1,
        label = "Port",
        description = "TCP control port (JVC default: 20554; Vivitek default: 23)"
    )]
    pub port: u32,
    #[setting(
        default = String::from("none"),
        label = "JVC Authentication",
        description = "LAN handshake authentication scheme configured on the JVC projector",
        choices = [
            ("none", "None"),
            ("padded", "Password (2021)"),
            ("sha256", "SHA-256 (2024+)")
        ]
    )]
    pub jvc_auth: String,
    #[setting(
        default = String::new(),
        label = "JVC Password",
        description = "8-10 character ASCII LAN password for JVC authentication"
    )]
    pub jvc_password: String,
    #[setting(
        default = 0,
        min = 0,
        max = 98,
        increment = 1,
        label = "Vivitek Projector ID",
        description = "Target projector ID (0-98; broadcast ID 99 is not valid for device handles)"
    )]
    pub vivitek_id: u32,
    #[setting(
        default = String::new(),
        label = "Discovery Interface",
        description = "Optional local IPv4 address for JVC SDDP discovery (leave blank for default LAN route)"
    )]
    pub discovery_interface: String,
}

fn validate_config(config: &Config) -> Result<(), void_plugin::ValidationError> {
    let iface = config.discovery_interface.trim();
    if !iface.is_empty() {
        let parsed: Ipv4Addr = iface.parse().map_err(|_| {
            Config::discovery_interface().invalid("must be a unicast IPv4 address (e.g. 192.168.1.10)")
        })?;
        if parsed.is_unspecified() || parsed.is_multicast() {
            return Err(Config::discovery_interface()
                .invalid("must be a unicast IPv4 address"));
        }
    }
    if config.backend == "jvc" && config.jvc_auth != "none" && !config.jvc_password.is_empty() {
        client::jvc_authentication(config)
            .map_err(|msg| Config::jvc_password().invalid(msg))?;
    }
    Ok(())
}

/// One projector candidate observed through SDDP discovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, void_plugin::PayloadSchema)]
#[payload_schema(id = "net.voidvideo.projector_control.DiscoveredProjector", revision = 1)]
pub struct DiscoveredProjector {
    pub ip: String,
    pub model: String,
    pub manufacturer: String,
    pub mac: String,
}

/// Published live plugin status (`plugin/net.voidvideo.projector_control/state/status`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, void_plugin::PayloadSchema)]
#[payload_schema(id = "net.voidvideo.projector_control.Status", revision = 1)]
pub struct Status {
    pub connection: String,
    pub power: String,
    pub backend: String,
    pub endpoint: String,
    pub model: String,
    pub catalog: String,
    pub firmware: String,
    pub busy: bool,
    pub status: String,
    pub discovered: Vec<DiscoveredProjector>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            connection: "Disconnected".into(),
            power: "Unknown".into(),
            backend: "JVC D-ILA".into(),
            endpoint: String::new(),
            model: "Not connected".into(),
            catalog: String::new(),
            firmware: "Unknown".into(),
            busy: false,
            status: "Configure a projector address or search for JVC projectors on the network."
                .into(),
            discovered: Vec::new(),
        }
    }
}

/// Rendered multiline summary shown in the menu detail pane.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, void_plugin::PayloadSchema)]
#[payload_schema(id = "net.voidvideo.projector_control.Presentation", revision = 1)]
pub struct Presentation {
    pub description: String,
}

enum Event {
    Discovered(Result<DiscoveryOutcome, String>),
    Connected(Result<ConnectionSnapshot, String>),
    PowerSet(PowerTarget, Result<PowerOutcome, String>),
}

struct Worker {
    cancel: Option<oneshot::Sender<()>>,
    handle: Option<OwnedThread>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DialogMode {
    #[default]
    Discovery,
    Connecting,
}

#[derive(Default)]
pub(crate) struct ProjectorPlugin {
    active: bool,
    events: Option<InboxSender<Event>>,
    bindings: Option<managed::Bindings>,
    worker: Option<Worker>,
    config: Config,
    state: Status,
    dialog_open: bool,
    dialog_mode: DialogMode,
    dialog_interface: String,
    shown_status: String,
    logged_status: String,
    status_error: bool,
    status_complete: bool,
}

impl ProjectorPlugin {
    pub(crate) fn descriptor() -> &'static [u8] {
        void_plugin::plugin_descriptor!(
            void_plugin::descriptor::Descriptor::new(
                "net.voidvideo.projector_control",
                "Projector Control",
                PLUGIN_VERSION,
            )
            .facet(void_plugin::descriptor::Facet::Service)
        )
    }

    fn begin_session(&mut self, events: InboxSender<Event>) -> PluginResult<()> {
        self.active = true;
        self.events = Some(events);
        self.sync_backend_label();
        self.publish_outputs()
    }

    fn stop(&mut self) {
        self.worker = None;
        self.active = false;
        self.events = None;
        self.dialog_open = false;
        self.dialog_mode = DialogMode::Discovery;
        self.state.busy = false;
        self.state.connection = "Disconnected".into();
        self.status_error = false;
        self.status_complete = false;
        self.shown_status.clear();
    }

    fn sync_backend_label(&mut self) {
        self.state.backend = match self.config.backend.as_str() {
            "vivitek" => "Vivitek DH4665Z-BK".into(),
            _ => "JVC D-ILA".into(),
        };
        self.state.endpoint = if self.config.host.trim().is_empty() {
            String::new()
        } else {
            format!("{}:{}", self.config.host.trim(), self.config.port)
        };
    }

    fn receive_config(&mut self, config: Config) -> PluginResult<()> {
        let changed = self.config != config;
        self.config = config;
        self.sync_backend_label();
        if changed && !self.state.busy {
            self.state.connection = "Disconnected".into();
            self.state.power = "Unknown".into();
            if self.config.host.trim().is_empty() {
                self.state.model = "Not connected".into();
                self.state.catalog.clear();
                self.state.firmware = "Unknown".into();
            }
        }
        Ok(())
    }

    fn spawn_worker(
        &mut self,
        name: &'static str,
        work: impl FnOnce(oneshot::Receiver<()>, InboxSender<Event>) + Send + 'static,
    ) -> Result<(), String> {
        if !self.active {
            return Err("Projector Control is not active".into());
        }
        if self.state.busy {
            return Err("Another projector operation is already running".into());
        }
        let tx = self
            .events
            .clone()
            .ok_or_else(|| "Projector Control session is not ready".to_string())?;
        self.worker = None;
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let handle =
            OwnedThread::spawn(name, move || work(cancel_rx, tx)).map_err(|e| e.to_string())?;
        self.worker = Some(Worker {
            cancel: Some(cancel_tx),
            handle: Some(handle),
        });
        self.state.busy = true;
        self.status_error = false;
        self.status_complete = false;
        self.shown_status.clear();
        Ok(())
    }

    fn discover_action(&mut self, value: rmpv::Value) {
        if value.as_str() == Some("close") || value.as_bool() == Some(false) {
            self.close_dialog();
            return;
        }
        self.dialog_open = true;
        self.dialog_mode = DialogMode::Discovery;
        let interface = self.config.discovery_interface.clone();
        self.dialog_interface = interface.clone();
        let result = self.spawn_worker("projector-discover", move |cancel, tx| {
            let outcome = client::discover_jvc(&interface, DISCOVERY_WINDOW, cancel);
            let _ = tx.send(Event::Discovered(outcome));
        });
        match result {
            Ok(()) => {
                self.state.discovered.clear();
                self.state.status = "Searching for JVC projectors on the local network…".into();
            }
            Err(error) => self.fail(error),
        }
    }

    fn select_action(&mut self, ip: &str) {
        if !self.active {
            self.fail("Projector Control is not active".into());
            return;
        }
        if self.state.busy {
            self.fail("Wait for the current projector operation to finish".into());
            return;
        }
        let Some(candidate) = self.state.discovered.iter().find(|c| c.ip == ip).cloned() else {
            self.fail(format!("Discovered projector {ip} is no longer listed"));
            return;
        };
        if let Err(error) = self.save_selected_jvc(&candidate.ip) {
            self.fail(format!("Could not save selected projector: {error}"));
            return;
        }
        self.dialog_open = true;
        self.dialog_mode = DialogMode::Connecting;
        self.refresh_action();
    }

    fn save_selected_jvc(&mut self, ip: &str) -> PluginResult<()> {
        let bindings = self.bindings.as_ref().ok_or_else(|| {
            PluginError::new(
                PluginStatus::InvalidArgument,
                "Projector Control is not installed",
            )
        })?;
        let mut edit = bindings.settings.edit()?;
        edit.backend = "jvc".into();
        edit.host = ip.to_owned();
        edit.port = u32::from(client::DEFAULT_JVC_PORT);
        let saved = (*edit).clone();
        edit.commit()
            .map_err(|e| PluginError::new(PluginStatus::Error, e.to_string()))?;
        self.config = saved;
        self.sync_backend_label();
        Ok(())
    }

    fn refresh_action(&mut self) {
        if let Err(error) = client::validate_endpoint(&self.config) {
            self.fail(error);
            return;
        }
        let config = self.config.clone();
        let endpoint = self.state.endpoint.clone();
        let result = self.spawn_worker("projector-query", move |cancel, tx| {
            let outcome = client::connect_and_query(&config, IO_DEADLINE, cancel);
            let _ = tx.send(Event::Connected(outcome));
        });
        match result {
            Ok(()) => {
                self.state.connection = "Connecting".into();
                self.state.status = format!("Connecting to {endpoint}…");
            }
            Err(error) => self.fail(error),
        }
    }

    fn power_action(&mut self, target: PowerTarget) {
        if let Err(error) = client::validate_endpoint(&self.config) {
            self.fail(error);
            return;
        }
        let config = self.config.clone();
        let endpoint = self.state.endpoint.clone();
        let label = match target {
            PowerTarget::On => "Power On",
            PowerTarget::Standby => "Power Standby",
        };
        let result = self.spawn_worker("projector-power", move |cancel, tx| {
            let outcome = client::set_power(&config, target, IO_DEADLINE, cancel);
            let _ = tx.send(Event::PowerSet(target, outcome));
        });
        match result {
            Ok(()) => {
                self.state.connection = "Connecting".into();
                self.state.status = format!("Sending {label} to {endpoint}…");
            }
            Err(error) => self.fail(error),
        }
    }

    fn close_dialog(&mut self) {
        if self.state.busy {
            self.worker = None;
            self.state.busy = false;
            self.state.connection = "Disconnected".into();
            self.state.status = "Operation cancelled.".into();
        }
        self.dialog_open = false;
        self.dialog_mode = DialogMode::Discovery;
    }

    fn apply_event(&mut self, event: Event) {
        self.state.busy = false;
        match event {
            Event::Discovered(Ok(outcome)) => {
                self.dialog_interface = outcome.local_interface.clone();
                self.state.discovered = outcome.projectors;
                self.state.status = match self.state.discovered.len() {
                    0 => format!(
                        "No JVC projectors answered SDDP on {}. Check that Control4/SDDP is enabled and the projector is on the same LAN.",
                        outcome.local_interface
                    ),
                    1 => format!(
                        "Found 1 JVC projector on {}. Select it below to configure and test the connection.",
                        outcome.local_interface
                    ),
                    count => format!(
                        "Found {count} JVC projectors on {}. Select one below to configure and test the connection.",
                        outcome.local_interface
                    ),
                };
                if outcome.rejected_count > 0 {
                    self.state.status.push_str(&format!(
                        " ({} malformed advertisement(s) ignored.)",
                        outcome.rejected_count
                    ));
                }
            }
            Event::Discovered(Err(error)) => {
                self.fail(format!("Projector discovery failed: {error}"));
            }
            Event::Connected(Ok(snapshot)) => {
                self.apply_snapshot(&snapshot, true);
                self.state.connection = "Connected".into();
                self.state.status = format!(
                    "Connected to {} ({}) — power: {}.",
                    snapshot.model, snapshot.endpoint, snapshot.power
                );
                self.status_error = false;
                self.status_complete = true;
                if self.dialog_mode == DialogMode::Connecting {
                    self.dialog_open = false;
                    self.dialog_mode = DialogMode::Discovery;
                }
            }
            Event::Connected(Err(error)) => {
                self.state.connection = "Error".into();
                self.state.power = "Unknown".into();
                self.fail(format!("Connection failed: {error}"));
            }
            Event::PowerSet(target, Ok(outcome)) => {
                self.apply_snapshot(&outcome.snapshot, false);
                self.state.connection = "Connected".into();
                let verb = match target {
                    PowerTarget::On => "Power On",
                    PowerTarget::Standby => "Power Standby",
                };
                let evidence = client::format_command_evidence(outcome.evidence);
                self.state.status = format!(
                    "{verb} {evidence} by {}. Use Connect / Refresh status to verify physical readiness.",
                    outcome.snapshot.model
                );
                self.status_error = false;
                self.status_complete = true;
            }
            Event::PowerSet(target, Err(error)) => {
                let verb = match target {
                    PowerTarget::On => "Power On",
                    PowerTarget::Standby => "Power Standby",
                };
                self.state.connection = "Error".into();
                self.fail(format!("{verb} failed: {error}"));
            }
        }
        if !self.state.busy
            && self
                .worker
                .as_ref()
                .is_some_and(|w| w.handle.as_ref().is_some_and(|h| h.is_finished()))
        {
            self.worker = None;
        }
    }

    fn apply_snapshot(&mut self, snapshot: &ConnectionSnapshot, update_power: bool) {
        self.state.backend = snapshot.backend.clone();
        self.state.endpoint = snapshot.endpoint.clone();
        self.state.model = snapshot.model.clone();
        self.state.catalog = snapshot.catalog.clone();
        self.state.firmware = snapshot.firmware.clone();
        if update_power && !snapshot.power.is_empty() {
            self.state.power = snapshot.power.clone();
        }
    }

    fn fail(&mut self, message: String) {
        self.state.status = message;
        self.status_error = true;
        self.status_complete = false;
    }

    fn ui_description(&self) -> String {
        let endpoint = if self.state.endpoint.is_empty() {
            "Not configured"
        } else {
            &self.state.endpoint
        };
        let catalog_line = if self.state.catalog.is_empty() {
            String::new()
        } else {
            format!(" | Catalog: {}", self.state.catalog)
        };
        format!(
            "{}\nBackend: {} | Endpoint: {}\nProjector: {}{} | Firmware: {}\nPower: {} | Discovered: {}\nConnections close after each command so other controllers can still reach the projector.",
            self.state.status,
            self.state.backend,
            endpoint,
            self.state.model,
            catalog_line,
            self.state.firmware,
            self.state.power,
            self.state.discovered.len(),
        )
    }

    fn publish_dialog(&self) -> PluginResult<()> {
        let bindings = self.bindings.as_ref().ok_or_else(|| {
            PluginError::new(
                PluginStatus::InvalidArgument,
                "Projector Control is not installed",
            )
        })?;
        if !self.dialog_open {
            return bindings.dialog.hide();
        }
        let title = match self.dialog_mode {
            DialogMode::Discovery => "Find JVC projectors",
            DialogMode::Connecting => "Connecting to projector",
        };
        let close_action = || {
            DialogAction::new(
                if self.state.busy { "Cancel" } else { "Close" },
                &bindings.discover,
                &rmpv::Value::from("close"),
            )
        };
        let mut content =
            DialogContent::new(title, self.state.status.clone(), close_action()?)
                .busy(self.state.busy);
        if !self.state.busy && self.dialog_mode == DialogMode::Discovery {
            for projector in &self.state.discovered {
                let label = format!("{} ({})", projector.model, projector.ip);
                content = content.action(DialogAction::new(
                    label,
                    &bindings.select,
                    &projector.ip,
                )?);
            }
            content = content.footer_action(DialogAction::new(
                "Search again",
                &bindings.discover,
                &rmpv::Value::Boolean(true),
            )?);
        }
        content = content.footer_action(close_action()?);
        bindings.dialog.show(&content)
    }

    fn publish_outputs(&mut self) -> PluginResult<()> {
        if !self.active {
            return Ok(());
        }
        let notify = (self.status_error || self.status_complete)
            && !self.dialog_open
            && !self.state.status.is_empty()
            && self.state.status != self.shown_status;
        if !self.state.status.is_empty() && (self.state.status != self.logged_status || notify) {
            let diagnostics = &self.bindings.as_ref().unwrap().diagnostics;
            let level = if self.status_error {
                LogLevel::Error
            } else {
                LogLevel::Info
            };
            if notify {
                let toast = if self.status_error {
                    Toast::Error
                } else {
                    Toast::Success
                };
                diagnostics.notify(level, toast, "projector_control", &self.state.status)?;
                self.shown_status = self.state.status.clone();
            } else {
                diagnostics.log(level, "projector_control", &self.state.status)?;
            }
            self.logged_status = self.state.status.clone();
        }
        if let Some(bindings) = &self.bindings {
            bindings.status.set(&self.state)?;
            bindings.presentation.set(&Presentation {
                description: self.ui_description(),
            })?;
            self.publish_dialog()?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct ProjectorControlService;

void_plugin::export_plugin!(crate::ProjectorControlService, || {
    Ok(crate::ProjectorControlService)
});

#[cfg(test)]
mod tests;
