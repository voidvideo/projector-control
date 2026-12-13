//! Managed VoidVideo SDK declarations for the Projector Control plugin.
use super::*;
use display_control::PowerTarget;
use void_plugin::authoring::{Diagnostics, Dialog, StateOutput};
use void_plugin::settings::SettingsHandle;

pub(crate) struct Bindings {
    pub settings: SettingsHandle<Config>,
    pub diagnostics: Diagnostics,
    pub status: StateOutput<Status>,
    pub presentation: StateOutput<Presentation>,
    pub dialog: Dialog,
    pub discover: void_plugin::Operation<rmpv::Value, ()>,
    pub select: void_plugin::Operation<String, ()>,
}

impl Plugin for ProjectorControlService {
    fn descriptor() -> &'static [u8] {
        ProjectorPlugin::descriptor()
    }

    fn install(&mut self, app: &mut Authoring<'_>) -> PluginResult<()> {
        let owner = app.local_state(ProjectorPlugin::default());
        owner.on_change(ProjectorPlugin::publish_outputs);

        let settings = app.settings::<Config>()?;
        let diagnostics = app.diagnostics()?;
        let status = app.state_with_initial("status", &Status::default())?;
        let presentation = app.state_with_initial(
            "presentation",
            &Presentation {
                description: owner.read(ProjectorPlugin::ui_description),
            },
        )?;
        let dialog = app.dialog("setup")?;

        let shared = owner.clone();
        let discover = app.action("discover", move |value: rmpv::Value, _| {
            let shared = shared.clone();
            async move {
                shared.update(|plugin| {
                    plugin.discover_action(value);
                    Ok(())
                })
            }
        })?;

        let shared = owner.clone();
        let select = app.action("select", move |ip: String, _| {
            let shared = shared.clone();
            async move {
                shared.update(|plugin| {
                    plugin.select_action(&ip);
                    Ok(())
                })
            }
        })?;

        let shared = owner.clone();
        let refresh = app.action("refresh", move |(): (), _| {
            let shared = shared.clone();
            async move {
                shared.update(|plugin| {
                    plugin.refresh_action();
                    Ok(())
                })
            }
        })?;

        let shared = owner.clone();
        let power_on = app.action("power_on", move |(): (), _| {
            let shared = shared.clone();
            async move {
                shared.update(|plugin| {
                    plugin.power_action(PowerTarget::On);
                    Ok(())
                })
            }
        })?;

        let shared = owner.clone();
        let power_standby = app.action("power_standby", move |(): (), _| {
            let shared = shared.clone();
            async move {
                shared.update(|plugin| {
                    plugin.power_action(PowerTarget::Standby);
                    Ok(())
                })
            }
        })?;

        let backend = settings.field(Config::backend);
        let host = settings.field(Config::host);
        let port = settings.field(Config::port);
        let jvc_auth = settings.field(Config::jvc_auth);
        let jvc_password = settings.field(Config::jvc_password);
        let vivitek_id = settings.field(Config::vivitek_id);
        let discovery_interface = settings.field(Config::discovery_interface);

        let is_jvc = backend.equals(String::from("jvc"))?;
        let is_vivitek = backend.equals(String::from("vivitek"))?;
        let jvc_needs_password = is_jvc
            .clone()
            .and(jvc_auth.differs_from(String::from("none"))?);
        let not_busy = status.field::<bool>("busy").equals(false)?;

        app.menu("projector_control", "Projector Control")
            .target("display_settings")
            .activation_control("Enable network projector discovery, status, and power control")
            .description_from(presentation.field::<String>("description"))
            .controls(|controls| {
                controls
                    .display(
                        "connection_status",
                        "Connection",
                        status.field::<String>("connection"),
                    )
                    .connection_status()
                    .description_from(presentation.field::<String>("description"));
                controls
                    .display("power_state", "Power State", status.field::<String>("power"))
                    .description("Last queried projector power state.");
                controls
                    .display("model", "Projector", status.field::<String>("model"))
                    .description("Model identity reported by the projector.");
                controls
                    .display("firmware", "Firmware", status.field::<String>("firmware"))
                    .description("Firmware version reported by the projector.");

                controls.separator("actions_sep");

                controls
                    .action_with(
                        "discover",
                        "Find JVC projectors",
                        discover.clone(),
                        &rmpv::Value::Boolean(true),
                    )
                    .expect("Boolean command encoding")
                    .description("Search the local network for JVC projectors via SDDP.")
                    .visible_when(is_jvc.clone())
                    .enabled_when(not_busy.clone());
                controls
                    .action("refresh", "Connect / Refresh status", refresh)
                    .description(
                        "Open a read-only connection to read model, firmware, and live power state.",
                    )
                    .enabled_when(not_busy.clone());
                controls
                    .action("power_on", "Power On", power_on)
                    .description("Send an explicit Power On command to the configured projector.")
                    .enabled_when(not_busy.clone());
                controls
                    .action("power_standby", "Power Standby", power_standby)
                    .description(
                        "Send an explicit Standby command to the configured projector.",
                    )
                    .enabled_when(not_busy.clone());

                controls.separator("connection_sep");

                controls.select(backend);
                controls
                    .text_editor(host)
                    .placeholder("192.168.1.20")
                    .max_length(255);
                controls.number(port);
                controls
                    .select(jvc_auth)
                    .visible_when(is_jvc.clone());
                controls
                    .text_editor(jvc_password)
                    .max_length(10)
                    .visible_when(jvc_needs_password);
                controls
                    .number(vivitek_id)
                    .visible_when(is_vivitek);
                controls
                    .text_editor(discovery_interface)
                    .placeholder("Auto (default LAN IPv4)")
                    .max_length(64)
                    .visible_when(is_jvc);
            })
            .install()?;

        owner.update(|plugin| {
            plugin.bindings = Some(Bindings {
                settings: settings.clone(),
                diagnostics,
                status,
                presentation,
                dialog,
                discover,
                select,
            });
            Ok(())
        })?;

        owner.observe_values(app, "configuration", settings, |plugin, value| {
            plugin.receive_config(value)
        })?;

        let shared = owner.clone();
        app.session("projector-control-session", move |application| {
            let shared = shared.clone();
            async move {
                let (events, mut inbox) = void_plugin::app::inbox();
                let mut result = shared.update(|plugin| plugin.begin_session(events));
                while result.is_ok() {
                    match application.until_stopped(inbox.next()).await {
                        Some(Some(event)) => {
                            result = shared.update(|plugin| {
                                plugin.apply_event(event);
                                Ok(())
                            });
                        }
                        Some(None) | None => break,
                    }
                }
                let worker = shared.update(|plugin| {
                    let worker = plugin.worker.take();
                    plugin.stop();
                    Ok(worker)
                })?;
                drop(worker);
                result
            }
        })?;

        Ok(())
    }
}
