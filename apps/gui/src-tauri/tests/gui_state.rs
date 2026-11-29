use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use client_core::orchestrator::Orchestrator;
use neteval_gui_lib::GuiState;
use protocol::{
    AddrEchoResp, AssessmentState, EchoMode, IpFamily, LatencyPoint, LinkProtocol, LinkTarget,
    LinkTaskInput, LivePeerInfo, NatFiltering, NatMapping, NatStatus, NatTaskInput, P2pTaskInput,
    ProbeError, S2WireMessage,
};
use tokio::net::{TcpListener, UdpSocket};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "neteval_gui_{name}_{}_{seq}",
            std::process::id()
        ));
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn gui_state_delegates_to_orchestrator_and_history() {
    let tmp = TempDir::new("state");
    let gui = GuiState::new(Orchestrator::new(&tmp.0));
    assert_eq!(gui.current_state(), AssessmentState::Idle);
    assert!(gui.history().unwrap().is_empty());
    assert!(matches!(
        gui.report("missing_1"),
        Err(ProbeError::InvalidInput(ref msg)) if msg.contains("report_not_found")
    ));
}

#[tokio::test]
async fn gui_state_rejects_invalid_p2p_input_via_orchestrator() {
    let tmp = TempDir::new("invalid_p2p");
    let gui = GuiState::new(Orchestrator::new(&tmp.0));
    let err = gui
        .start_p2p(P2pTaskInput {
            signaling_ws_url: "ws://127.0.0.1:34781".into(),
            room_code: "x".into(),
            token: None,
            peer_label: "tester".into(),
            echo_udp_v4: None,
            echo_udp_v6: None,
            public_stun_servers: vec![],
            candidate_timeout_ms: 1000,
            pair_timeout_secs: 10,
            punch_timeout_ms: 5000,
            window_secs: 10,
            packet_rate_hz: 10,
            strategy: Default::default(),
        })
        .await
        .unwrap_err();
    assert!(matches!(err, ProbeError::InvalidInput(_)));
}

#[test]
fn assessment_state_and_probe_error_serialize_with_expected_tags() {
    let running = AssessmentState::Running {
        task_id: "p2p_1".into(),
        stage: "sampling".into(),
        progress_pct: 60,
        live_point: Some(LatencyPoint {
            seq: 2,
            elapsed_ms: 200,
            rtt_ms: Some(15.25),
        }),
        live_peer: Some(LivePeerInfo {
            room_code: Some("abcd".into()),
            peer_label: Some("bob".into()),
            ip_family: Some(IpFamily::Ipv4),
            active_peer_addr: Some("198.51.100.2:40000".into()),
            punch_elapsed_ms: Some(42),
        }),
        status_message: None,
    };
    let v = serde_json::to_value(&running).unwrap();
    assert_eq!(v["running"]["stage"], "sampling");
    assert_eq!(v["running"]["live_peer"]["peer_label"], "bob");

    let err_v = serde_json::to_value(ProbeError::InvalidInput("bad".into())).unwrap();
    assert_eq!(err_v["invalid_input"], "bad");
    assert_eq!(
        serde_json::to_value(ProbeError::RoomFull).unwrap(),
        serde_json::json!("room_full")
    );
}

async fn spawn_mock_s2_pair() -> (String, String, Vec<tokio::task::JoinHandle<()>>) {
    let p1 = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let p2 = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let p1_addr = p1.local_addr().unwrap().to_string();
    let p2_addr = p2.local_addr().unwrap().to_string();

    let p1_rx = p1.clone();
    let p2_for_alt = p2.clone();
    let h1 = tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        loop {
            let Ok((len, peer)) = p1_rx.recv_from(&mut buf).await else {
                break;
            };
            if let Ok(S2WireMessage::AddrEchoReq(req)) = serde_json::from_slice(&buf[..len]) {
                let resp = S2WireMessage::AddrEchoResp(AddrEchoResp {
                    nonce: req.nonce,
                    observed_addr: peer.to_string(),
                    responder_id: Some("mock-p1".into()),
                });
                let bytes = serde_json::to_vec(&resp).unwrap();
                let sender = if req.mode == EchoMode::ReplyFromAltPort {
                    &p2_for_alt
                } else {
                    &p1_rx
                };
                let _ = sender.send_to(&bytes, peer).await;
            }
        }
    });

    let p2_rx = p2.clone();
    let h2 = tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        loop {
            let Ok((len, peer)) = p2_rx.recv_from(&mut buf).await else {
                break;
            };
            if let Ok(S2WireMessage::AddrEchoReq(req)) = serde_json::from_slice(&buf[..len]) {
                let resp = S2WireMessage::AddrEchoResp(AddrEchoResp {
                    nonce: req.nonce,
                    observed_addr: peer.to_string(),
                    responder_id: Some("mock-p2".into()),
                });
                let bytes = serde_json::to_vec(&resp).unwrap();
                let _ = p2_rx.send_to(&bytes, peer).await;
            }
        }
    });

    (p1_addr, p2_addr, vec![h1, h2])
}

#[tokio::test]
async fn gui_state_runs_nat_assessment_end_to_end_and_persists_report() {
    let (p1_addr, p2_addr, handles) = spawn_mock_s2_pair().await;
    let tmp = TempDir::new("e2e_nat");
    let gui = GuiState::new(Orchestrator::new(&tmp.0));

    let task_id = gui
        .start_nat(NatTaskInput {
            public_stun_servers: vec![],
            primary_v4_p1: Some(p1_addr),
            primary_v4_p2: Some(p2_addr),
            primary_v6: None,
            helper_v4_p1: None,
            token: None,
            timeout_ms: 800,
            require_vps: false,
        })
        .await
        .expect("start_nat should succeed");
    assert!(task_id.starts_with("nat_"));

    let report = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match gui.current_state() {
                AssessmentState::Completed(rep) => return rep,
                AssessmentState::Failed(err) => panic!("NAT task failed unexpectedly: {err:?}"),
                AssessmentState::Cancelled { reason } => panic!("NAT task cancelled: {reason:?}"),
                AssessmentState::Idle | AssessmentState::Running { .. } => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("NAT task timed out; last_state={:?}", gui.current_state()));

    for h in handles {
        h.abort();
    }

    let nat = report.nat_report.as_ref().expect("nat_report missing");
    assert_eq!(nat.status, NatStatus::CompleteSingleVps);
    assert_eq!(nat.mapping, NatMapping::EndpointIndependent);
    assert_eq!(nat.filtering, NatFiltering::ConeNat1OrNat2);

    let history = gui.history().expect("list history");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].report_id, report.report_id);

    let loaded = gui.report(&report.report_id).expect("load persisted report");
    assert_eq!(loaded.report_id, report.report_id);

    gui.remove_report(&report.report_id).expect("delete persisted report");
    assert!(gui.history().expect("list after delete").is_empty());
}

#[tokio::test]
async fn gui_state_runs_link_assessment_end_to_end_and_persists_report() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((_s, _)) = listener.accept().await {}
    });

    let tmp = TempDir::new("e2e_link");
    let gui = GuiState::new(Orchestrator::new(&tmp.0));

    let task_id = gui
        .start_link(LinkTaskInput {
            targets: vec![LinkTarget {
                label: "loopback".into(),
                host: addr.ip().to_string(),
                port: addr.port(),
                protocol: LinkProtocol::Tcp,
            }],
            attempts_per_target: 2,
            timeout_ms: 1000,
            max_concurrency: 1,
            probe_all_ips: false,
        })
        .await
        .expect("start_link should succeed");
    assert!(task_id.starts_with("link_"));

    let report = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match gui.current_state() {
                AssessmentState::Completed(rep) => return rep,
                AssessmentState::Failed(err) => panic!("Link task failed unexpectedly: {err:?}"),
                AssessmentState::Cancelled { reason } => panic!("Link task cancelled: {reason:?}"),
                AssessmentState::Idle | AssessmentState::Running { .. } => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Link task timed out; last_state={:?}", gui.current_state()));

    srv.abort();

    let links = report.link_reports.as_ref().expect("link_reports missing");
    assert_eq!(links.len(), 1);
    assert!(links[0].reachable);
    assert_eq!(links[0].received, 2);

    let history = gui.history().expect("list history");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].report_id, report.report_id);
    assert!(history[0].has_link);
    assert_eq!(history[0].link_target_count, Some(1));
    assert_eq!(history[0].link_reachable_count, Some(1));

    let loaded = gui.report(&report.report_id).expect("load persisted report");
    assert_eq!(loaded.report_id, report.report_id);

    gui.remove_report(&report.report_id).expect("delete persisted report");
    assert!(gui.history().expect("list after delete").is_empty());
}

#[test]
fn updater_url_filename_percent_and_magic_validation() {
    use neteval_gui_lib::updater::{
        compute_percent, sanitize_asset_filename, validate_installer_magic, validate_update_url,
    };

    assert!(validate_update_url(
        "https://github.com/deepseek-bot/Neteval/releases/download/v1.4.1/neteval-gui-android-arm64.apk"
    )
    .is_ok());
    assert!(validate_update_url(
        "https://objects.githubusercontent.com/github-production-release-asset-123/app.apk"
    )
    .is_ok());
    assert!(validate_update_url(
        "https://release-assets.githubusercontent.com/file.exe"
    )
    .is_ok());

    assert!(validate_update_url("http://github.com/deepseek-bot/Neteval").is_err());
    assert!(validate_update_url("https://evil.example.com/update.apk").is_err());
    assert!(validate_update_url("https://github.com/bad url with spaces.apk").is_err());

    assert_eq!(
        sanitize_asset_filename(Some("../evil/neteval-arm64.apk"), "fallback.apk"),
        "neteval-arm64.apk"
    );
    assert_eq!(
        sanitize_asset_filename(Some(".hidden"), "fallback.apk"),
        "fallback.apk"
    );
    assert_eq!(
        sanitize_asset_filename(None, "neteval-update-setup.exe"),
        "neteval-update-setup.exe"
    );

    assert_eq!(compute_percent(0, None), None);
    assert_eq!(compute_percent(10, Some(0)), None);
    assert_eq!(compute_percent(50, Some(200)), Some(25));
    assert_eq!(compute_percent(250, Some(200)), Some(100));

    let tmp = TempDir::new("updater_magic");
    fs::create_dir_all(&tmp.0).unwrap();

    let empty_apk = tmp.0.join("empty.apk");
    fs::write(&empty_apk, b"").unwrap();
    assert!(validate_installer_magic(&empty_apk).is_err());

    let html_apk = tmp.0.join("fake.apk");
    fs::write(&html_apk, b"<!DOCTYPE html><html></html>").unwrap();
    assert!(validate_installer_magic(&html_apk).is_err());

    let valid_apk = tmp.0.join("valid.apk");
    fs::write(&valid_apk, b"PK\x03\x04dummyapkdata").unwrap();
    assert!(validate_installer_magic(&valid_apk).is_ok());

    let html_exe = tmp.0.join("fake.exe");
    fs::write(&html_exe, b"<html>404</html>").unwrap();
    assert!(validate_installer_magic(&html_exe).is_err());

    let valid_exe = tmp.0.join("valid.exe");
    fs::write(&valid_exe, b"MZ\x90\x00dummyexedata").unwrap();
    assert!(validate_installer_magic(&valid_exe).is_ok());
}
