use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::link_prober;
use client_core::orchestrator::Orchestrator;
use protocol::{
    AssessmentState, LinkProtocol, LinkStepName, LinkStepStatus, LinkTarget, LinkTaskInput,
    ProbeError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

static NEXT_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let seq = NEXT_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "neteval_e2e_v14_{name}_{}_{seq}",
            std::process::id()
        ));
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

async fn wait_for_terminal(rx: &mut watch::Receiver<AssessmentState>) -> AssessmentState {
    loop {
        let cur = rx.borrow().clone();
        match cur {
            AssessmentState::Completed(_)
            | AssessmentState::Cancelled { .. }
            | AssessmentState::Failed(_) => return cur,
            AssessmentState::Idle | AssessmentState::Running { .. } => {
                rx.changed().await.expect("state channel open");
            }
        }
    }
}

#[tokio::test]
async fn link_probe_tcp_and_persistence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        while let Ok((_stream, _)) = listener.accept().await {}
    });

    let dir = TempDir::new("tcp_persist");
    let orch = Orchestrator::new(&dir.path);
    let mut rx = orch.subscribe();

    let input = LinkTaskInput {
        targets: vec![LinkTarget {
            label: "local-tcp".into(),
            host: addr.ip().to_string(),
            port: addr.port(),
            protocol: LinkProtocol::Tcp,
        }],
        attempts_per_target: 3,
        timeout_ms: 1500,
        max_concurrency: 2,
        probe_all_ips: false,
    };

    let task_id = orch.start_link_assessment(input).await.unwrap();
    assert!(task_id.starts_with("link_"));

    let term = wait_for_terminal(&mut rx).await;
    accept_task.abort();

    let report = match term {
        AssessmentState::Completed(r) => r,
        other => panic!("expected Completed, got {other:?}"),
    };
    assert_eq!(report.report_id, task_id);
    assert!(report.storage_warning.is_none());

    let links = report.link_reports.expect("link_reports missing");
    assert_eq!(links.len(), 1);
    let t = &links[0];
    assert_eq!(t.label, "local-tcp");
    assert!(t.reachable);
    assert!(t.dns.is_none());
    assert_eq!(t.ip_results.len(), 1);
    assert_eq!(t.sent, 3);
    assert_eq!(t.received, 3);
    assert_eq!(t.loss_ratio, 0.0);
    assert!(t.avg_rtt_ms.is_some());
    assert!(t.min_rtt_ms.is_some());
    assert!(t.max_rtt_ms.is_some());
    assert_eq!(t.samples[0].steps.len(), 1);
    assert_eq!(t.samples[0].steps[0].step, LinkStepName::TcpConnect);
    assert_eq!(t.samples[0].steps[0].status, LinkStepStatus::Ok);

    let history = orch.list_history().unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].has_link);
    assert_eq!(history[0].link_target_count, Some(1));
    assert_eq!(history[0].link_reachable_count, Some(1));
}

#[tokio::test]
async fn link_probe_tls_sni_sends_sni_and_accepts_tls13_server_hello() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let observed_payloads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let payloads_ref = Arc::clone(&observed_payloads);

    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let p_ref = Arc::clone(&payloads_ref);
            tokio::spawn(async move {
                let mut hdr = [0u8; 5];
                if stream.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let rec_len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
                let mut body = vec![0u8; rec_len];
                if stream.read_exact(&mut body).await.is_err() {
                    return;
                }
                p_ref.lock().unwrap().push(body);

                let mut sh_body = Vec::new();
                sh_body.extend_from_slice(&[0x03, 0x03]); // legacy TLS 1.2
                sh_body.extend_from_slice(&[0x11; 32]); // random
                sh_body.push(0); // session_id len
                sh_body.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
                sh_body.push(0x00); // compression
                sh_body.extend_from_slice(&[0x00, 0x06, 0x00, 0x2b, 0x00, 0x02, 0x03, 0x04]); // TLS 1.3

                let hs_len = sh_body.len() as u32;
                let rec_len = (4 + sh_body.len()) as u16;
                let mut rec = vec![0x16, 0x03, 0x03];
                rec.extend_from_slice(&rec_len.to_be_bytes());
                rec.push(0x02);
                rec.push(((hs_len >> 16) & 0xff) as u8);
                rec.push(((hs_len >> 8) & 0xff) as u8);
                rec.push((hs_len & 0xff) as u8);
                rec.extend_from_slice(&sh_body);
                let _ = stream.write_all(&rec).await;
            });
        }
    });

    let input = LinkTaskInput {
        targets: vec![LinkTarget {
            label: "mock-tls".into(),
            host: addr.ip().to_string(),
            port: addr.port(),
            protocol: LinkProtocol::TlsSni {
                sni: Some("edge.example.com".into()),
            },
        }],
        attempts_per_target: 2,
        timeout_ms: 1500,
        max_concurrency: 1,
        probe_all_ips: false,
    };

    let reports = link_prober::run_link_probe(&input, CancellationToken::new(), |_, _, _| {})
        .await
        .unwrap();
    srv.abort();

    assert_eq!(reports.len(), 1);
    let rep = &reports[0];
    assert!(rep.reachable);
    assert_eq!(rep.sent, 2);
    assert_eq!(rep.received, 2);
    assert_eq!(rep.loss_ratio, 0.0);
    assert_eq!(rep.ip_results.len(), 1);
    assert_eq!(rep.ip_results[0].tls_version.as_deref(), Some("TLS 1.3"));
    assert_eq!(
        rep.ip_results[0].tls_cipher.as_deref(),
        Some("TLS_AES_128_GCM_SHA256")
    );
    assert!(rep.samples.iter().all(|s| {
        s.tcp_rtt_ms.is_some()
            && s.tls_rtt_ms.is_some()
            && s.rtt_ms.is_some()
            && s.steps.len() == 3
            && s.steps.iter().all(|st| st.status == LinkStepStatus::Ok)
    }));

    let payloads = observed_payloads.lock().unwrap();
    assert_eq!(payloads.len(), 2);
    for buf in payloads.iter() {
        assert!(
            buf.windows(b"edge.example.com".len())
                .any(|w| w == b"edge.example.com"),
            "ClientHello did not carry SNI hostname"
        );
    }
}

#[tokio::test]
async fn link_probe_domain_dual_stack_resolution_and_steps() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut hdr = [0u8; 5];
                if s.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let rec_len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
                let mut body = vec![0u8; rec_len];
                let _ = s.read_exact(&mut body).await;
                let server_hello = [
                    0x16, 0x03, 0x03, 0x00, 0x08, 0x02, 0x00, 0x00, 0x04, 0x03, 0x03, 0x00, 0x00,
                ];
                let _ = s.write_all(&server_hello).await;
            });
        }
    });

    let input = LinkTaskInput {
        targets: vec![LinkTarget {
            label: String::new(),
            host: "localhost".into(),
            port: addr.port(),
            protocol: LinkProtocol::TlsSni { sni: None },
        }],
        attempts_per_target: 1,
        timeout_ms: 1500,
        max_concurrency: 2,
        probe_all_ips: true,
    };

    let reports = link_prober::run_link_probe(&input, CancellationToken::new(), |_, _, _| {})
        .await
        .unwrap();
    srv.abort();

    assert_eq!(reports.len(), 1);
    let rep = &reports[0];
    assert_eq!(
        rep.protocol,
        LinkProtocol::TlsSni {
            sni: Some("localhost".into())
        }
    );
    let dns = rep.dns.as_ref().expect("dns result must be populated for domain");
    assert_eq!(dns.queried_host, "localhost");
    assert!(dns.elapsed_ms.is_some());
    assert!(
        !dns.ipv4_addrs.is_empty() || !dns.ipv6_addrs.is_empty(),
        "localhost must resolve to at least one IP"
    );
    assert!(rep.reachable);
    let v4_res = rep
        .ip_results
        .iter()
        .find(|r| r.ip == "127.0.0.1")
        .expect("127.0.0.1 IP result present");
    assert!(v4_res.probed);
    assert!(v4_res.reachable);
}

#[tokio::test]
async fn link_probe_isolates_failures_across_targets_with_step_details() {
    // 1. Healthy TCP target
    let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ok_addr = ok_listener.local_addr().unwrap();
    let ok_srv = tokio::spawn(async move {
        while let Ok((_s, _)) = ok_listener.accept().await {}
    });

    // 2. TLS Alert responder (code 112 = unrecognized_name)
    let alert_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let alert_addr = alert_listener.local_addr().unwrap();
    let alert_srv = tokio::spawn(async move {
        while let Ok((mut s, _)) = alert_listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 112]).await;
        }
    });

    // 3. Immediate EOF responder (simulates SNI disconnect)
    let eof_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let eof_addr = eof_listener.local_addr().unwrap();
    let eof_srv = tokio::spawn(async move {
        while let Ok((mut s, _)) = eof_listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            drop(s);
        }
    });

    // 4. Non-TLS plaintext responder
    let plain_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plain_addr = plain_listener.local_addr().unwrap();
    let plain_srv = tokio::spawn(async move {
        while let Ok((mut s, _)) = plain_listener.accept().await {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        }
    });

    // 5. Closed port
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let input = LinkTaskInput {
        targets: vec![
            LinkTarget {
                label: "closed".into(),
                host: closed_addr.ip().to_string(),
                port: closed_addr.port(),
                protocol: LinkProtocol::TlsSni {
                    sni: Some("closed.test".into()),
                },
            },
            LinkTarget {
                label: "alert".into(),
                host: alert_addr.ip().to_string(),
                port: alert_addr.port(),
                protocol: LinkProtocol::TlsSni {
                    sni: Some("alert.test".into()),
                },
            },
            LinkTarget {
                label: "eof".into(),
                host: eof_addr.ip().to_string(),
                port: eof_addr.port(),
                protocol: LinkProtocol::TlsSni {
                    sni: Some("eof.test".into()),
                },
            },
            LinkTarget {
                label: "non-tls".into(),
                host: plain_addr.ip().to_string(),
                port: plain_addr.port(),
                protocol: LinkProtocol::TlsSni {
                    sni: Some("plain.test".into()),
                },
            },
            LinkTarget {
                label: "healthy".into(),
                host: ok_addr.ip().to_string(),
                port: ok_addr.port(),
                protocol: LinkProtocol::Tcp,
            },
        ],
        attempts_per_target: 1,
        timeout_ms: 1000,
        max_concurrency: 5,
        probe_all_ips: false,
    };

    let reports = link_prober::run_link_probe(&input, CancellationToken::new(), |_, _, _| {})
        .await
        .unwrap();

    ok_srv.abort();
    alert_srv.abort();
    eof_srv.abort();
    plain_srv.abort();

    assert_eq!(reports.len(), 5);

    // Closed port: TcpConnect Failed, TLS steps Skipped
    assert_eq!(reports[0].label, "closed");
    assert!(!reports[0].reachable);
    assert_eq!(reports[0].samples[0].steps.len(), 3);
    assert_eq!(reports[0].samples[0].steps[0].status, LinkStepStatus::Failed);
    assert_eq!(reports[0].samples[0].steps[1].status, LinkStepStatus::Skipped);
    assert_eq!(reports[0].samples[0].steps[2].status, LinkStepStatus::Skipped);

    // TLS alert: TcpConnect Ok, TlsClientHello Ok, TlsServerHello Failed with unrecognized_name
    assert_eq!(reports[1].label, "alert");
    assert!(!reports[1].reachable);
    assert_eq!(reports[1].samples[0].steps[0].status, LinkStepStatus::Ok);
    assert_eq!(reports[1].samples[0].steps[1].status, LinkStepStatus::Ok);
    assert_eq!(reports[1].samples[0].steps[2].status, LinkStepStatus::Failed);
    assert!(reports[1].samples[0]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("tls alert") && e.contains("unrecognized_name")));

    // Immediate EOF
    assert_eq!(reports[2].label, "eof");
    assert!(!reports[2].reachable);
    assert_eq!(reports[2].samples[0].steps[0].status, LinkStepStatus::Ok);
    assert_eq!(reports[2].samples[0].steps[1].status, LinkStepStatus::Ok);
    assert_eq!(reports[2].samples[0].steps[2].status, LinkStepStatus::Failed);
    assert!(reports[2].samples[0]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("EOF")));

    // Non-TLS
    assert_eq!(reports[3].label, "non-tls");
    assert!(!reports[3].reachable);
    assert!(reports[3].samples[0]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("non-TLS")));

    // Healthy
    assert_eq!(reports[4].label, "healthy");
    assert!(reports[4].reachable);
    assert_eq!(reports[4].loss_ratio, 0.0);
}

#[tokio::test]
async fn link_probe_enforces_max_concurrency() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let in_flight_srv = Arc::clone(&in_flight);
    let peak_srv = Arc::clone(&peak);

    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let cur = Arc::clone(&in_flight_srv);
            let max_seen = Arc::clone(&peak_srv);
            tokio::spawn(async move {
                let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(active, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(120)).await;
                let server_hello = [
                    0x16, 0x03, 0x03, 0x00, 0x08, 0x02, 0x00, 0x00, 0x04, 0x03, 0x03, 0x00, 0x00,
                ];
                let _ = stream.write_all(&server_hello).await;
                cur.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    let targets: Vec<LinkTarget> = (1..=4)
        .map(|i| LinkTarget {
            label: format!("t-{i}"),
            host: addr.ip().to_string(),
            port: addr.port(),
            protocol: LinkProtocol::TlsSni {
                sni: Some("conc.test".into()),
            },
        })
        .collect();

    let input = LinkTaskInput {
        targets,
        attempts_per_target: 1,
        timeout_ms: 2000,
        max_concurrency: 2,
        probe_all_ips: false,
    };

    let reports = link_prober::run_link_probe(&input, CancellationToken::new(), |_, _, _| {})
        .await
        .unwrap();
    srv.abort();

    assert_eq!(reports.len(), 4);
    assert!(reports.iter().all(|r| r.reachable));
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "observed concurrency {} > 2",
        peak.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn link_probe_cancel_stops_under_500ms() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });

    let dir = TempDir::new("cancel");
    let orch = Orchestrator::new(&dir.path);
    let mut rx = orch.subscribe();

    let input = LinkTaskInput {
        targets: vec![LinkTarget {
            label: "hung-tls".into(),
            host: addr.ip().to_string(),
            port: addr.port(),
            protocol: LinkProtocol::TlsSni {
                sni: Some("hung.test".into()),
            },
        }],
        attempts_per_target: 3,
        timeout_ms: 5000,
        max_concurrency: 1,
        probe_all_ips: false,
    };

    orch.start_link_assessment(input).await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let started = Instant::now();
    orch.cancel_current(Some("user_abort".into()))
        .await
        .unwrap();
    let elapsed = started.elapsed();
    srv.abort();

    assert!(elapsed < Duration::from_millis(500), "cancel took {elapsed:?}");
    let term = wait_for_terminal(&mut rx).await;
    assert_eq!(
        term,
        AssessmentState::Cancelled {
            reason: Some("user_abort".into())
        }
    );
}

#[tokio::test]
async fn link_probe_rejects_invalid_hosts_and_bounds() {
    let dir = TempDir::new("invalid");
    let orch = Orchestrator::new(&dir.path);

    let err = orch
        .start_link_assessment(LinkTaskInput {
            targets: vec![LinkTarget {
                label: "bad".into(),
                host: "999.999.999.999".into(),
                port: 443,
                protocol: LinkProtocol::Tcp,
            }],
            attempts_per_target: 3,
            timeout_ms: 1000,
            max_concurrency: 1,
            probe_all_ips: false,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, ProbeError::InvalidInput(_)));
}
