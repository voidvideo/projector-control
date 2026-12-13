use super::*;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use void_plugin::test_support::MockHost;

#[test]
fn plugin_registers_settings_menu_and_validates_config() {
    let mut host = MockHost::load(void_plugin_entry).unwrap();
    assert_eq!(host.register(), 0);
    assert_eq!(host.authoring().menus().len(), 1);
    assert_eq!(host.authoring().menus()[0].key, "projector_control");
    assert_eq!(host.authoring().menus()[0].target, "display_settings");

    // Valid default config passes validation.
    let defaults = Config::default();
    assert!(defaults.validate().is_ok());

    // Invalid IPv4 discovery interface is rejected.
    let bad_iface = Config {
        discovery_interface: "not-an-ip".into(),
        ..Config::default()
    };
    assert!(bad_iface.validate().is_err());
    assert!(host.authoring().set_record("settings", &bad_iface).is_err());

    // Invalid JVC password length is rejected when auth is enabled.
    let bad_pw = Config {
        jvc_auth: "sha256".into(),
        jvc_password: "short".into(),
        ..Config::default()
    };
    assert!(bad_pw.validate().is_err());
    assert!(host.authoring().set_record("settings", &bad_pw).is_err());

    // Valid Vivitek config saves cleanly once active.
    assert_eq!(host.activate(), 0);
    let session = host
        .authoring()
        .observe_async_now("projector-control-session", None)
        .unwrap();
    assert_eq!(session.poll(), None);

    let vivitek = Config {
        backend: "vivitek".into(),
        host: "192.168.1.50".into(),
        port: 23,
        vivitek_id: 1,
        ..Config::default()
    };
    host.authoring().set_record("settings", &vivitek).unwrap();
    let stored: Config = host.authoring().record("settings").unwrap();
    assert_eq!(stored, vivitek);

    session.request_stop();
    assert_eq!(session.poll(), Some(0));
    drop(session);
    assert_eq!(host.deactivate(0), 0);

    host.finish();
}

#[test]
fn loopback_jvc_connect_query_and_power_work_end_to_end() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Serve 5 sequential JVC TCP exchanges:
    // 1) MD identity, 2) PW power (Standby -> defers firmware), 3) PW query_power_state,
    // 4) MD identity for power_on, 5) PW power, 6) PW1 set_power.
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        rt.block_on(async move {
            let mut power_byte = b'0';
            for _ in 0..6 {
                let (mut socket, _) = listener.accept().await.unwrap();
                socket.write_all(b"PJ_OK").await.unwrap();
                let mut req = [0u8; 5];
                socket.read_exact(&mut req).await.unwrap();
                assert_eq!(&req, b"PJREQ");
                socket.write_all(b"PJACK").await.unwrap();

                let mut buf = [0u8; 64];
                let n = socket.read(&mut buf).await.unwrap();
                let frame = &buf[..n];
                if frame == b"?\x89\x01MD\n" {
                    socket.write_all(b"\x06\x89\x01MD\n").await.unwrap();
                    socket
                        .write_all(b"@\x89\x01MDILAFPJ -- B8A1\n")
                        .await
                        .unwrap();
                } else if frame == b"?\x89\x01PW\n" {
                    socket.write_all(b"\x06\x89\x01PW\n").await.unwrap();
                    socket
                        .write_all(&[b'@', 0x89, 0x01, b'P', b'W', power_byte, b'\n'])
                        .await
                        .unwrap();
                } else if frame == b"!\x89\x01PW1\n" {
                    power_byte = b'3';
                    socket.write_all(b"\x06\x89\x01PW\n").await.unwrap();
                } else {
                    panic!("unexpected JVC frame: {frame:?}");
                }
            }
        });
    });

    let config = Config {
        backend: "jvc".into(),
        host: addr.ip().to_string(),
        port: u32::from(addr.port()),
        ..Config::default()
    };

    let (_tx, rx) = tokio::sync::oneshot::channel();
    let snap = client::connect_and_query(&config, Duration::from_secs(2), rx).unwrap();
    assert_eq!(snap.model, "ILAFPJ -- B8A1");
    assert_eq!(snap.catalog, "JVC 2025");
    assert_eq!(snap.firmware, "Deferred until power on");
    assert_eq!(snap.power, "Standby");

    let (_tx2, rx2) = tokio::sync::oneshot::channel();
    let power = client::set_power(&config, PowerTarget::On, Duration::from_secs(2), rx2).unwrap();
    assert_eq!(power.evidence, display_control::CommandEvidence::Acknowledged);
    assert_eq!(power.snapshot.model, "ILAFPJ -- B8A1");

    server.join().unwrap();
}

#[test]
fn loopback_vivitek_connect_query_and_power_work_end_to_end() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        rt.block_on(async move {
            // 1) Firmware query (open), 2) Power query (P2 = On),
            // 3) Firmware query (open for set_power), 4) Power standby (P = ACK).
            for (expected_cmd, reply) in [
                (&b"V00G0008\r"[..], &b"P0.95\r"[..]),
                (&b"V00G0007\r"[..], &b"P2\r"[..]),
                (&b"V00G0008\r"[..], &b"P0.95\r"[..]),
                (&b"V00S0002\r"[..], &b"P\r"[..]),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 64];
                let n = socket.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], expected_cmd);
                socket.write_all(reply).await.unwrap();
            }
        });
    });

    let config = Config {
        backend: "vivitek".into(),
        host: addr.ip().to_string(),
        port: u32::from(addr.port()),
        vivitek_id: 0,
        ..Config::default()
    };

    let (_tx, rx) = tokio::sync::oneshot::channel();
    let snap = client::connect_and_query(&config, Duration::from_secs(2), rx).unwrap();
    assert_eq!(snap.backend, "Vivitek DH4665Z-BK");
    assert_eq!(snap.model, "DH4665Z-BK (ID 0)");
    assert_eq!(snap.firmware, "0.95");
    assert_eq!(snap.power, "On");

    let (_tx2, rx2) = tokio::sync::oneshot::channel();
    let power =
        client::set_power(&config, PowerTarget::Standby, Duration::from_secs(2), rx2).unwrap();
    assert_eq!(power.evidence, display_control::CommandEvidence::Acknowledged);

    server.join().unwrap();
}

#[test]
fn discovery_state_machine_handles_results_and_selection_errors() {
    let mut plugin = ProjectorPlugin::default();
    plugin.apply_event(Event::Discovered(Ok(DiscoveryOutcome {
        local_interface: "192.168.1.10".into(),
        projectors: vec![DiscoveredProjector {
            ip: "192.168.1.20".into(),
            model: "DLA-NZ800".into(),
            manufacturer: "JVC".into(),
            mac: "00:11:22:33:44:55".into(),
        }],
        rejected_count: 0,
    })));
    assert!(!plugin.state.busy);
    assert_eq!(plugin.state.discovered.len(), 1);
    assert!(plugin.state.status.contains("Found 1 JVC projector"));
    assert!(plugin.ui_description().contains("Discovered: 1"));

    plugin.apply_event(Event::Connected(Ok(ConnectionSnapshot {
        backend: "JVC D-ILA".into(),
        endpoint: "192.168.1.20:20554".into(),
        model: "ILAFPJ -- B8A1".into(),
        catalog: "JVC 2025".into(),
        firmware: "1.02".into(),
        power: "On".into(),
    })));
    assert_eq!(plugin.state.connection, "Connected");
    assert_eq!(plugin.state.power, "On");
    assert_eq!(plugin.state.model, "ILAFPJ -- B8A1");
    assert_eq!(plugin.state.firmware, "1.02");
}
