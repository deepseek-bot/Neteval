use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use protocol::{
    IpFamily, LinkDnsResolution, LinkHandshakeStep, LinkIpProbeResult, LinkProtocol, LinkSample,
    LinkStepName, LinkStepStatus, LinkTarget, LinkTargetReport, LinkTaskInput, MAX_LINK_ATTEMPTS,
    MAX_LINK_CONCURRENCY, MAX_LINK_IPS_PER_FAMILY, MAX_LINK_TARGETS, MAX_LINK_TIMEOUT_MS,
    MIN_LINK_ATTEMPTS, MIN_LINK_CONCURRENCY, MIN_LINK_TIMEOUT_MS, ProbeError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::logger::{info, warn};

const LOG_MOD: &str = "c5";
const INTER_ATTEMPT_DELAY_MS: u64 = 50;

static CLIENT_HELLO_SEQ: AtomicU64 = AtomicU64::new(1);

fn normalize_host_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        if inner.parse::<std::net::Ipv6Addr>().is_ok() {
            return inner.to_string();
        }
    }
    if trimmed.parse::<IpAddr>().is_ok() {
        trimmed.to_string()
    } else {
        trimmed.trim_end_matches('.').to_string()
    }
}

pub fn is_valid_hostname(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 255 {
        return false;
    }
    let labels: Vec<&str> = trimmed.split('.').collect();
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return false;
        }
        if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
            return false;
        }
    }
    labels
        .last()
        .is_some_and(|tld| tld.bytes().any(|b| b.is_ascii_alphabetic()))
}

fn target_display_name(label: &str, host: &str) -> String {
    let l = label.trim();
    if l.is_empty() {
        host.to_string()
    } else {
        l.to_string()
    }
}

pub fn validate_link_input(input: &LinkTaskInput) -> Result<(), ProbeError> {
    if input.targets.is_empty() {
        return Err(ProbeError::InvalidInput(
            "targets must not be empty".into(),
        ));
    }
    if input.targets.len() > MAX_LINK_TARGETS {
        return Err(ProbeError::InvalidInput(format!(
            "targets count {} exceeds maximum {MAX_LINK_TARGETS}",
            input.targets.len()
        )));
    }
    if !(MIN_LINK_ATTEMPTS..=MAX_LINK_ATTEMPTS).contains(&input.attempts_per_target) {
        return Err(ProbeError::InvalidInput(format!(
            "attempts_per_target {} out of range {MIN_LINK_ATTEMPTS}..={MAX_LINK_ATTEMPTS}",
            input.attempts_per_target
        )));
    }
    if !(MIN_LINK_TIMEOUT_MS..=MAX_LINK_TIMEOUT_MS).contains(&input.timeout_ms) {
        return Err(ProbeError::InvalidInput(format!(
            "timeout_ms {} out of range {MIN_LINK_TIMEOUT_MS}..={MAX_LINK_TIMEOUT_MS}",
            input.timeout_ms
        )));
    }
    if !(MIN_LINK_CONCURRENCY..=MAX_LINK_CONCURRENCY).contains(&input.max_concurrency) {
        return Err(ProbeError::InvalidInput(format!(
            "max_concurrency {} out of range {MIN_LINK_CONCURRENCY}..={MAX_LINK_CONCURRENCY}",
            input.max_concurrency
        )));
    }

    for (idx, target) in input.targets.iter().enumerate() {
        let host_norm = normalize_host_str(&target.host);
        let display = target_display_name(&target.label, &host_norm);

        let is_ip = host_norm.parse::<IpAddr>().is_ok();
        if !is_ip && !is_valid_hostname(&host_norm) {
            return Err(ProbeError::InvalidInput(format!(
                "target[{idx}] ({display}) host {:?} must be a valid domain name, IPv4, or IPv6 address",
                target.host
            )));
        }

        if target.port == 0 {
            return Err(ProbeError::InvalidInput(format!(
                "target[{idx}] ({display}) port must be 1..=65535"
            )));
        }

        if let LinkProtocol::TlsSni { sni } = &target.protocol {
            let explicit_sni = sni.as_deref().map(str::trim).filter(|s| !s.is_empty());
            match explicit_sni {
                Some(s) => {
                    if s.len() > 255 {
                        return Err(ProbeError::InvalidInput(format!(
                            "target[{idx}] ({display}) TLS SNI must be 1..=255 bytes"
                        )));
                    }
                    if !s.bytes().all(|b| b.is_ascii_graphic() && !b.is_ascii_whitespace()) {
                        return Err(ProbeError::InvalidInput(format!(
                            "target[{idx}] ({display}) TLS SNI {:?} contains invalid characters",
                            s
                        )));
                    }
                }
                None => {
                    if is_ip {
                        return Err(ProbeError::InvalidInput(format!(
                            "target[{idx}] ({display}) TLS+SNI against an IP literal requires an explicit SNI domain"
                        )));
                    }
                }
            }
        }
    }

    Ok(())
}

struct PlannedIp {
    ip: IpAddr,
    ip_family: IpFamily,
    probed: bool,
}

struct PreparedTarget {
    label: String,
    host: String,
    port: u16,
    protocol: LinkProtocol,
    dns: Option<LinkDnsResolution>,
    ips: Vec<PlannedIp>,
}

async fn resolve_target(
    target: &LinkTarget,
    timeout_ms: u64,
    probe_all_ips: bool,
    cancel: &CancellationToken,
) -> Result<PreparedTarget, ProbeError> {
    let label = target.label.trim().to_string();
    let host = normalize_host_str(&target.host);
    let port = target.port;

    let normalized_protocol = match &target.protocol {
        LinkProtocol::Tcp => LinkProtocol::Tcp,
        LinkProtocol::TlsSni { sni } => {
            let eff = sni
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| host.clone());
            LinkProtocol::TlsSni { sni: Some(eff) }
        }
    };

    if let Ok(ip) = host.parse::<IpAddr>() {
        let family = match ip {
            IpAddr::V4(_) => IpFamily::Ipv4,
            IpAddr::V6(_) => IpFamily::Ipv6,
        };
        return Ok(PreparedTarget {
            label,
            host,
            port,
            protocol: normalized_protocol,
            dns: None,
            ips: vec![PlannedIp {
                ip,
                ip_family: family,
                probed: true,
            }],
        });
    }

    let started = Instant::now();
    let host_for_lookup = host.clone();
    let lookup_res = tokio::select! {
        _ = cancel.cancelled() => return Err(ProbeError::Cancelled),
        res = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            tokio::net::lookup_host((host_for_lookup, port)),
        ) => res,
    };
    let elapsed_ms = started.elapsed().as_secs_f32() * 1000.0;

    let mut ipv4_addrs: Vec<IpAddr> = Vec::new();
    let mut ipv6_addrs: Vec<IpAddr> = Vec::new();
    let mut dns_error: Option<String> = None;

    match lookup_res {
        Ok(Ok(addrs)) => {
            for sock in addrs {
                let ip = sock.ip();
                match ip {
                    IpAddr::V4(_) => {
                        if !ipv4_addrs.contains(&ip) {
                            ipv4_addrs.push(ip);
                        }
                    }
                    IpAddr::V6(_) => {
                        if !ipv6_addrs.contains(&ip) {
                            ipv6_addrs.push(ip);
                        }
                    }
                }
            }
            if ipv4_addrs.is_empty() && ipv6_addrs.is_empty() {
                dns_error = Some("DNS 解析未返回任何 A 或 AAAA 记录".to_string());
            }
        }
        Ok(Err(err)) => {
            dns_error = Some(format!("DNS 解析失败 ({:?}): {err}", err.kind()));
        }
        Err(_) => {
            dns_error = Some(format!("DNS 解析超时 ({timeout_ms}ms)"));
        }
    }

    let limit = if probe_all_ips {
        MAX_LINK_IPS_PER_FAMILY
    } else {
        1
    };

    let mut ips = Vec::with_capacity(ipv4_addrs.len() + ipv6_addrs.len());
    for (idx, ip) in ipv4_addrs.iter().copied().enumerate() {
        ips.push(PlannedIp {
            ip,
            ip_family: IpFamily::Ipv4,
            probed: idx < limit,
        });
    }
    for (idx, ip) in ipv6_addrs.iter().copied().enumerate() {
        ips.push(PlannedIp {
            ip,
            ip_family: IpFamily::Ipv6,
            probed: idx < limit,
        });
    }

    let dns = LinkDnsResolution {
        queried_host: host.clone(),
        elapsed_ms: Some(elapsed_ms),
        ipv4_addrs: ipv4_addrs.iter().map(|ip| ip.to_string()).collect(),
        ipv6_addrs: ipv6_addrs.iter().map(|ip| ip.to_string()).collect(),
        error: dns_error,
    };

    Ok(PreparedTarget {
        label,
        host,
        port,
        protocol: normalized_protocol,
        dns: Some(dns),
        ips,
    })
}

pub async fn run_link_probe<F>(
    input: &LinkTaskInput,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<Vec<LinkTargetReport>, ProbeError>
where
    F: FnMut(usize, usize, &str),
{
    validate_link_input(input)?;

    let total_targets = input.targets.len();
    info(
        LOG_MOD,
        format!(
            "starting link probe targets={total_targets} attempts={} timeout_ms={} max_concurrency={} probe_all_ips={}",
            input.attempts_per_target, input.timeout_ms, input.max_concurrency, input.probe_all_ips
        ),
    );

    if cancel.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }

    // Phase 1: Resolve domain targets concurrently
    let dns_sem = Arc::new(Semaphore::new(input.max_concurrency as usize));
    let mut dns_set: JoinSet<Result<(usize, PreparedTarget), ProbeError>> = JoinSet::new();
    for (idx, target) in input.targets.iter().cloned().enumerate() {
        let sem = Arc::clone(&dns_sem);
        let tc = cancel.clone();
        let timeout_ms = input.timeout_ms;
        let probe_all = input.probe_all_ips;
        dns_set.spawn(async move {
            let _permit = tokio::select! {
                _ = tc.cancelled() => return Err(ProbeError::Cancelled),
                res = sem.acquire_owned() => {
                    res.map_err(|_| ProbeError::Internal("dns semaphore closed".into()))?
                }
            };
            let prep = resolve_target(&target, timeout_ms, probe_all, &tc).await?;
            Ok((idx, prep))
        });
    }

    let mut prepared_opt: Vec<Option<PreparedTarget>> = (0..total_targets).map(|_| None).collect();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                dns_set.abort_all();
                while dns_set.join_next().await.is_some() {}
                warn(LOG_MOD, "link probe cancelled during DNS resolution");
                return Err(ProbeError::Cancelled);
            }
            next = dns_set.join_next() => {
                match next {
                    Some(Ok(Ok((idx, prep)))) => {
                        prepared_opt[idx] = Some(prep);
                    }
                    Some(Ok(Err(ProbeError::Cancelled))) => {
                        dns_set.abort_all();
                        while dns_set.join_next().await.is_some() {}
                        return Err(ProbeError::Cancelled);
                    }
                    Some(Ok(Err(err))) => {
                        dns_set.abort_all();
                        while dns_set.join_next().await.is_some() {}
                        return Err(err);
                    }
                    Some(Err(join_err)) => {
                        dns_set.abort_all();
                        while dns_set.join_next().await.is_some() {}
                        return Err(ProbeError::Internal(format!("dns task panicked: {join_err}")));
                    }
                    None => break,
                }
            }
        }
    }

    let prepared: Vec<PreparedTarget> = prepared_opt
        .into_iter()
        .map(|p| p.expect("prepared target slot filled"))
        .collect();

    // Count progress units across probed IPs plus targets with zero probed IPs (DNS failure)
    let mut probed_ip_units = 0usize;
    let mut zero_ip_targets = Vec::new();
    for prep in &prepared {
        let count = prep.ips.iter().filter(|ip| ip.probed).count();
        if count == 0 {
            zero_ip_targets.push(target_display_name(&prep.label, &prep.host));
        } else {
            probed_ip_units += count;
        }
    }
    let total_units = (probed_ip_units + zero_ip_targets.len()).max(1);
    let mut completed_units = 0usize;

    for name in zero_ip_targets {
        completed_units += 1;
        on_progress(completed_units, total_units, &format!("{name} (DNS 无可用 IP)"));
    }

    // Prepare slots for per-IP probe results
    let mut per_target_results: Vec<Vec<Option<LinkIpProbeResult>>> = prepared
        .iter()
        .map(|p| vec![None; p.ips.len()])
        .collect();

    for (t_idx, prep) in prepared.iter().enumerate() {
        for (ip_idx, planned) in prep.ips.iter().enumerate() {
            if !planned.probed {
                per_target_results[t_idx][ip_idx] = Some(LinkIpProbeResult {
                    ip: planned.ip.to_string(),
                    ip_family: planned.ip_family,
                    probed: false,
                    reachable: false,
                    sent: 0,
                    received: 0,
                    loss_ratio: 1.0,
                    avg_rtt_ms: None,
                    min_rtt_ms: None,
                    max_rtt_ms: None,
                    avg_tcp_rtt_ms: None,
                    avg_tls_rtt_ms: None,
                    tls_version: None,
                    tls_cipher: None,
                    samples: Vec::new(),
                });
            }
        }
    }

    // Phase 2: Probe each selected IP across targets bounded by max_concurrency
    let semaphore = Arc::new(Semaphore::new(input.max_concurrency as usize));
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(usize, usize, LinkIpProbeResult)>();
    let mut join_set: JoinSet<Result<(), ProbeError>> = JoinSet::new();

    for (t_idx, prep) in prepared.iter().enumerate() {
        for (ip_idx, planned) in prep.ips.iter().enumerate() {
            if !planned.probed {
                continue;
            }
            let sem = Arc::clone(&semaphore);
            let tc = cancel.clone();
            let tx = done_tx.clone();
            let label = target_display_name(&prep.label, &prep.host);
            let ip = planned.ip;
            let ip_family = planned.ip_family;
            let port = prep.port;
            let protocol = prep.protocol.clone();
            let attempts = input.attempts_per_target;
            let timeout_ms = input.timeout_ms;

            join_set.spawn(async move {
                let _permit = tokio::select! {
                    _ = tc.cancelled() => return Err(ProbeError::Cancelled),
                    res = sem.acquire_owned() => {
                        res.map_err(|_| ProbeError::Internal("link probe semaphore closed".into()))?
                    }
                };
                let res = probe_single_ip(
                    &label, ip, ip_family, port, &protocol, attempts, timeout_ms, &tc,
                )
                .await?;
                let _ = tx.send((t_idx, ip_idx, res));
                Ok(())
            });
        }
    }
    drop(done_tx);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                warn(LOG_MOD, "link probe cancelled; aborted active target tasks");
                return Err(ProbeError::Cancelled);
            }
            maybe_done = done_rx.recv() => {
                if let Some((t_idx, ip_idx, res)) = maybe_done {
                    if per_target_results[t_idx][ip_idx].is_none() {
                        let desc = format!(
                            "{} ({})",
                            target_display_name(&prepared[t_idx].label, &prepared[t_idx].host),
                            res.ip
                        );
                        per_target_results[t_idx][ip_idx] = Some(res);
                        completed_units += 1;
                        on_progress(completed_units, total_units, &desc);
                    }
                } else {
                    break;
                }
            }
            maybe_join = join_set.join_next() => {
                match maybe_join {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(ProbeError::Cancelled))) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(ProbeError::Cancelled);
                    }
                    Some(Ok(Err(err))) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(err);
                    }
                    Some(Err(join_err)) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(ProbeError::Internal(format!("link probe task panicked: {join_err}")));
                    }
                    None => {
                        if completed_units >= total_units {
                            break;
                        }
                    }
                }
            }
        }
    }

    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(join_err) => {
                return Err(ProbeError::Internal(format!(
                    "link probe task panicked: {join_err}"
                )));
            }
        }
    }

    while let Ok((t_idx, ip_idx, res)) = done_rx.try_recv() {
        if per_target_results[t_idx][ip_idx].is_none() {
            per_target_results[t_idx][ip_idx] = Some(res);
        }
    }

    let reports: Vec<LinkTargetReport> = prepared
        .into_iter()
        .zip(per_target_results.into_iter())
        .map(|(prep, ip_slots)| {
            let ip_results: Vec<LinkIpProbeResult> =
                ip_slots.into_iter().flatten().collect();

            let mut all_samples = Vec::new();
            let mut sent = 0u32;
            let mut received = 0u32;
            let mut rtts = Vec::new();

            for ip_res in &ip_results {
                if !ip_res.probed {
                    continue;
                }
                sent += ip_res.sent;
                received += ip_res.received;
                for s in &ip_res.samples {
                    if let Some(rtt) = s.rtt_ms {
                        rtts.push(rtt);
                    }
                    all_samples.push(s.clone());
                }
            }

            let reachable = received > 0;
            let loss_ratio = if sent == 0 {
                1.0
            } else {
                (sent - received) as f32 / sent as f32
            };
            let (avg_rtt_ms, min_rtt_ms, max_rtt_ms) = summarize_rtts(&rtts);

            LinkTargetReport {
                label: prep.label,
                host: prep.host,
                port: prep.port,
                protocol: prep.protocol,
                dns: prep.dns,
                ip_results,
                reachable,
                sent,
                received,
                loss_ratio,
                avg_rtt_ms,
                min_rtt_ms,
                max_rtt_ms,
                samples: all_samples,
            }
        })
        .collect();

    Ok(reports)
}

fn summarize_rtts(rtts: &[f32]) -> (Option<f32>, Option<f32>, Option<f32>) {
    if rtts.is_empty() {
        return (None, None, None);
    }
    let sum: f32 = rtts.iter().sum();
    let min_v = rtts.iter().copied().fold(f32::INFINITY, f32::min);
    let max_v = rtts.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    (Some(sum / rtts.len() as f32), Some(min_v), Some(max_v))
}

#[allow(clippy::too_many_arguments)]
async fn probe_single_ip(
    display_name: &str,
    ip: IpAddr,
    ip_family: IpFamily,
    port: u16,
    protocol: &LinkProtocol,
    attempts_per_target: u32,
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> Result<LinkIpProbeResult, ProbeError> {
    let addr = SocketAddr::new(ip, port);
    let mut samples = Vec::with_capacity(attempts_per_target as usize);

    for seq in 1..=attempts_per_target {
        if cancel.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }

        let sample = probe_one_attempt(seq, addr, protocol, timeout_ms, cancel).await?;
        if let Some(ref err_msg) = sample.error {
            warn(
                LOG_MOD,
                format!(
                    "target={display_name} addr={addr} seq={seq}/{attempts_per_target} failed: {err_msg}"
                ),
            );
        }
        samples.push(sample);

        if seq < attempts_per_target {
            tokio::select! {
                _ = cancel.cancelled() => return Err(ProbeError::Cancelled),
                _ = tokio::time::sleep(Duration::from_millis(INTER_ATTEMPT_DELAY_MS)) => {}
            }
        }
    }

    let sent = samples.len() as u32;
    let rtts: Vec<f32> = samples.iter().filter_map(|s| s.rtt_ms).collect();
    let tcp_rtts: Vec<f32> = samples.iter().filter_map(|s| s.tcp_rtt_ms).collect();
    let tls_rtts: Vec<f32> = samples.iter().filter_map(|s| s.tls_rtt_ms).collect();
    let received = rtts.len() as u32;
    let reachable = received > 0;
    let loss_ratio = if sent == 0 {
        1.0
    } else {
        (sent - received) as f32 / sent as f32
    };

    let (avg_rtt_ms, min_rtt_ms, max_rtt_ms) = summarize_rtts(&rtts);
    let (avg_tcp_rtt_ms, _, _) = summarize_rtts(&tcp_rtts);
    let (avg_tls_rtt_ms, _, _) = summarize_rtts(&tls_rtts);
    let tls_version = samples.iter().find_map(|s| s.tls_version.clone());
    let tls_cipher = samples.iter().find_map(|s| s.tls_cipher.clone());

    info(
        LOG_MOD,
        format!(
            "target={display_name} addr={addr} reachable={reachable} received={received}/{sent} loss={:.1}% avg_rtt={:?}",
            loss_ratio * 100.0,
            avg_rtt_ms
        ),
    );

    Ok(LinkIpProbeResult {
        ip: ip.to_string(),
        ip_family,
        probed: true,
        reachable,
        sent,
        received,
        loss_ratio,
        avg_rtt_ms,
        min_rtt_ms,
        max_rtt_ms,
        avg_tcp_rtt_ms,
        avg_tls_rtt_ms,
        tls_version,
        tls_cipher,
        samples,
    })
}

async fn probe_one_attempt(
    seq: u32,
    addr: SocketAddr,
    protocol: &LinkProtocol,
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> Result<LinkSample, ProbeError> {
    let total_budget = Duration::from_millis(timeout_ms);
    let started = Instant::now();
    let is_tls = matches!(protocol, LinkProtocol::TlsSni { .. });

    let connect_res = tokio::select! {
        _ = cancel.cancelled() => return Err(ProbeError::Cancelled),
        res = tokio::time::timeout(total_budget, TcpStream::connect(addr)) => res,
    };

    let mut steps = Vec::with_capacity(if is_tls { 3 } else { 1 });

    let mut stream = match connect_res {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            let elapsed = started.elapsed().as_secs_f32() * 1000.0;
            let err_msg = format!("tcp connect failed ({:?}): {err}", err.kind());
            steps.push(LinkHandshakeStep {
                step: LinkStepName::TcpConnect,
                status: LinkStepStatus::Failed,
                elapsed_ms: Some(elapsed),
                detail: Some(format!("目标 {addr}")),
                error: Some(err_msg.clone()),
            });
            if is_tls {
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsClientHello,
                    status: LinkStepStatus::Skipped,
                    elapsed_ms: None,
                    detail: Some("因 TCP 建联失败跳过".into()),
                    error: None,
                });
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Skipped,
                    elapsed_ms: None,
                    detail: Some("因 TCP 建联失败跳过".into()),
                    error: None,
                });
            }
            return Ok(LinkSample {
                seq,
                rtt_ms: None,
                tcp_rtt_ms: None,
                tls_rtt_ms: None,
                tls_version: None,
                tls_cipher: None,
                error: Some(err_msg),
                steps,
            });
        }
        Err(_) => {
            let elapsed = started.elapsed().as_secs_f32() * 1000.0;
            let err_msg = format!("tcp connect timed out after {timeout_ms}ms");
            steps.push(LinkHandshakeStep {
                step: LinkStepName::TcpConnect,
                status: LinkStepStatus::Failed,
                elapsed_ms: Some(elapsed),
                detail: Some(format!("目标 {addr}")),
                error: Some(err_msg.clone()),
            });
            if is_tls {
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsClientHello,
                    status: LinkStepStatus::Skipped,
                    elapsed_ms: None,
                    detail: Some("因 TCP 建联超时跳过".into()),
                    error: None,
                });
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Skipped,
                    elapsed_ms: None,
                    detail: Some("因 TCP 建联超时跳过".into()),
                    error: None,
                });
            }
            return Ok(LinkSample {
                seq,
                rtt_ms: None,
                tcp_rtt_ms: None,
                tls_rtt_ms: None,
                tls_version: None,
                tls_cipher: None,
                error: Some(err_msg),
                steps,
            });
        }
    };

    let _ = stream.set_nodelay(true);
    let tcp_rtt_ms = started.elapsed().as_secs_f32() * 1000.0;
    steps.push(LinkHandshakeStep {
        step: LinkStepName::TcpConnect,
        status: LinkStepStatus::Ok,
        elapsed_ms: Some(tcp_rtt_ms),
        detail: Some(format!("已连接 {addr}")),
        error: None,
    });

    match protocol {
        LinkProtocol::Tcp => Ok(LinkSample {
            seq,
            rtt_ms: Some(tcp_rtt_ms),
            tcp_rtt_ms: Some(tcp_rtt_ms),
            tls_rtt_ms: None,
            tls_version: None,
            tls_cipher: None,
            error: None,
            steps,
        }),
        LinkProtocol::TlsSni { sni } => {
            let sni_str = sni.as_deref().unwrap_or("");
            let remaining = total_budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                let err_msg = format!("tls handshake timed out after {timeout_ms}ms");
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsClientHello,
                    status: LinkStepStatus::Skipped,
                    elapsed_ms: None,
                    detail: Some("TCP 已占用全部超时预算".into()),
                    error: Some(err_msg.clone()),
                });
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Skipped,
                    elapsed_ms: None,
                    detail: None,
                    error: None,
                });
                return Ok(LinkSample {
                    seq,
                    rtt_ms: None,
                    tcp_rtt_ms: Some(tcp_rtt_ms),
                    tls_rtt_ms: None,
                    tls_version: None,
                    tls_cipher: None,
                    error: Some(err_msg),
                    steps,
                });
            }

            let client_hello = build_tls_client_hello(sni_str);
            let tls_start = Instant::now();
            let tls_res = tokio::select! {
                _ = cancel.cancelled() => return Err(ProbeError::Cancelled),
                res = tokio::time::timeout(
                    remaining,
                    perform_tls_hello(&mut stream, &client_hello, sni_str, &mut steps),
                ) => res,
            };

            match tls_res {
                Ok(Ok((tls_version, tls_cipher))) => {
                    let tls_rtt_ms = tls_start.elapsed().as_secs_f32() * 1000.0;
                    let total_rtt_ms = started.elapsed().as_secs_f32() * 1000.0;
                    Ok(LinkSample {
                        seq,
                        rtt_ms: Some(total_rtt_ms),
                        tcp_rtt_ms: Some(tcp_rtt_ms),
                        tls_rtt_ms: Some(tls_rtt_ms),
                        tls_version,
                        tls_cipher,
                        error: None,
                        steps,
                    })
                }
                Ok(Err(err_msg)) => Ok(LinkSample {
                    seq,
                    rtt_ms: None,
                    tcp_rtt_ms: Some(tcp_rtt_ms),
                    tls_rtt_ms: None,
                    tls_version: None,
                    tls_cipher: None,
                    error: Some(err_msg),
                    steps,
                }),
                Err(_) => {
                    let elapsed = tls_start.elapsed().as_secs_f32() * 1000.0;
                    let err_msg = format!(
                        "tls handshake timed out after {timeout_ms}ms (TCP 已连通，等待对端响应超时)"
                    );
                    if steps.len() == 1 {
                        steps.push(LinkHandshakeStep {
                            step: LinkStepName::TlsClientHello,
                            status: LinkStepStatus::Failed,
                            elapsed_ms: Some(elapsed),
                            detail: Some(format!("SNI={sni_str}")),
                            error: Some(err_msg.clone()),
                        });
                        steps.push(LinkHandshakeStep {
                            step: LinkStepName::TlsServerHello,
                            status: LinkStepStatus::Skipped,
                            elapsed_ms: None,
                            detail: None,
                            error: None,
                        });
                    } else if steps.len() == 2 {
                        steps.push(LinkHandshakeStep {
                            step: LinkStepName::TlsServerHello,
                            status: LinkStepStatus::Failed,
                            elapsed_ms: Some(elapsed),
                            detail: Some("等待 ServerHello 超时".into()),
                            error: Some(err_msg.clone()),
                        });
                    }
                    Ok(LinkSample {
                        seq,
                        rtt_ms: None,
                        tcp_rtt_ms: Some(tcp_rtt_ms),
                        tls_rtt_ms: None,
                        tls_version: None,
                        tls_cipher: None,
                        error: Some(err_msg),
                        steps,
                    })
                }
            }
        }
    }
}

async fn perform_tls_hello(
    stream: &mut TcpStream,
    client_hello: &[u8],
    sni: &str,
    steps: &mut Vec<LinkHandshakeStep>,
) -> Result<(Option<String>, Option<String>), String> {
    let ch_start = Instant::now();
    if let Err(err) = stream.write_all(client_hello).await {
        let elapsed = ch_start.elapsed().as_secs_f32() * 1000.0;
        let msg = format!("tls write failed ({:?}): {err}", err.kind());
        steps.push(LinkHandshakeStep {
            step: LinkStepName::TlsClientHello,
            status: LinkStepStatus::Failed,
            elapsed_ms: Some(elapsed),
            detail: Some(format!("SNI={sni}")),
            error: Some(msg.clone()),
        });
        steps.push(LinkHandshakeStep {
            step: LinkStepName::TlsServerHello,
            status: LinkStepStatus::Skipped,
            elapsed_ms: None,
            detail: Some("因发送 ClientHello 失败跳过".into()),
            error: None,
        });
        return Err(msg);
    }
    if let Err(err) = stream.flush().await {
        let elapsed = ch_start.elapsed().as_secs_f32() * 1000.0;
        let msg = format!("tls flush failed ({:?}): {err}", err.kind());
        steps.push(LinkHandshakeStep {
            step: LinkStepName::TlsClientHello,
            status: LinkStepStatus::Failed,
            elapsed_ms: Some(elapsed),
            detail: Some(format!("SNI={sni}")),
            error: Some(msg.clone()),
        });
        steps.push(LinkHandshakeStep {
            step: LinkStepName::TlsServerHello,
            status: LinkStepStatus::Skipped,
            elapsed_ms: None,
            detail: Some("因发送 ClientHello 失败跳过".into()),
            error: None,
        });
        return Err(msg);
    }
    let ch_elapsed = ch_start.elapsed().as_secs_f32() * 1000.0;
    steps.push(LinkHandshakeStep {
        step: LinkStepName::TlsClientHello,
        status: LinkStepStatus::Ok,
        elapsed_ms: Some(ch_elapsed),
        detail: Some(format!("已发送 ClientHello (SNI={sni}, {}B)", client_hello.len())),
        error: None,
    });

    let sh_start = Instant::now();
    let mut rec_hdr = [0u8; 5];
    if let Err(err) = stream.read_exact(&mut rec_hdr).await {
        let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
        let msg = match err.kind() {
            ErrorKind::UnexpectedEof => {
                "对端直接关闭连接 (EOF，可能被 SNI 策略切断或非 TLS 端口)".to_string()
            }
            ErrorKind::ConnectionReset => {
                "连接被重置 (RST，可能触发 SNI 拦截或对端拒连)".to_string()
            }
            kind => format!("tls read record header failed ({kind:?}): {err}"),
        };
        steps.push(LinkHandshakeStep {
            step: LinkStepName::TlsServerHello,
            status: LinkStepStatus::Failed,
            elapsed_ms: Some(sh_elapsed),
            detail: None,
            error: Some(msg.clone()),
        });
        return Err(msg);
    }

    let content_type = rec_hdr[0];
    let ver_major = rec_hdr[1];
    let ver_minor = rec_hdr[2];
    let rec_len = u16::from_be_bytes([rec_hdr[3], rec_hdr[4]]) as usize;

    match content_type {
        // TLS Handshake record
        0x16 => {
            if ver_major != 0x03 || rec_len < 4 || rec_len > 16384 {
                let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
                let msg = format!(
                    "invalid tls handshake record (ver=0x{:02x}{:02x}, len={rec_len})",
                    ver_major, ver_minor
                );
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Failed,
                    elapsed_ms: Some(sh_elapsed),
                    detail: None,
                    error: Some(msg.clone()),
                });
                return Err(msg);
            }
            let mut payload = vec![0u8; rec_len];
            if let Err(err) = stream.read_exact(&mut payload).await {
                let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
                let msg = format!("tls read handshake payload failed ({:?}): {err}", err.kind());
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Failed,
                    elapsed_ms: Some(sh_elapsed),
                    detail: None,
                    error: Some(msg.clone()),
                });
                return Err(msg);
            }
            let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
            if payload[0] == 0x02 {
                let (tls_version, tls_cipher) = parse_server_hello(&payload[4..]);
                let detail_str = match (&tls_version, &tls_cipher) {
                    (Some(v), Some(c)) => format!("已收到 ServerHello ({v} / {c})"),
                    (Some(v), None) => format!("已收到 ServerHello ({v})"),
                    _ => "已收到 ServerHello".to_string(),
                };
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Ok,
                    elapsed_ms: Some(sh_elapsed),
                    detail: Some(detail_str),
                    error: None,
                });
                Ok((tls_version, tls_cipher))
            } else {
                let msg = format!("unexpected TLS handshake message type 0x{:02x}", payload[0]);
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Failed,
                    elapsed_ms: Some(sh_elapsed),
                    detail: None,
                    error: Some(msg.clone()),
                });
                Err(msg)
            }
        }
        // TLS Alert record
        0x15 => {
            if rec_len >= 2 {
                let mut alert = [0u8; 2];
                if let Err(err) = stream.read_exact(&mut alert).await {
                    let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
                    let msg = format!("tls read alert failed ({:?}): {err}", err.kind());
                    steps.push(LinkHandshakeStep {
                        step: LinkStepName::TlsServerHello,
                        status: LinkStepStatus::Failed,
                        elapsed_ms: Some(sh_elapsed),
                        detail: None,
                        error: Some(msg.clone()),
                    });
                    return Err(msg);
                }
                let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
                let msg = format!(
                    "tls alert: {} code={} ({})",
                    alert_level_name(alert[0]),
                    alert[1],
                    tls_alert_name(alert[1])
                );
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Failed,
                    elapsed_ms: Some(sh_elapsed),
                    detail: Some("对端返回 TLS Alert 拒绝握手".into()),
                    error: Some(msg.clone()),
                });
                Err(msg)
            } else {
                let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
                let msg = "tls alert (truncated)".to_string();
                steps.push(LinkHandshakeStep {
                    step: LinkStepName::TlsServerHello,
                    status: LinkStepStatus::Failed,
                    elapsed_ms: Some(sh_elapsed),
                    detail: None,
                    error: Some(msg.clone()),
                });
                Err(msg)
            }
        }
        other => {
            let sh_elapsed = sh_start.elapsed().as_secs_f32() * 1000.0;
            let msg = format!("unexpected non-TLS response (record_type=0x{other:02x})");
            steps.push(LinkHandshakeStep {
                step: LinkStepName::TlsServerHello,
                status: LinkStepStatus::Failed,
                elapsed_ms: Some(sh_elapsed),
                detail: None,
                error: Some(msg.clone()),
            });
            Err(msg)
        }
    }
}

pub fn parse_server_hello(body: &[u8]) -> (Option<String>, Option<String>) {
    if body.len() < 2 {
        return (None, None);
    }
    let legacy_ver = u16::from_be_bytes([body[0], body[1]]);
    let mut tls_version = Some(tls_version_name(legacy_ver));
    let mut tls_cipher = None;

    // server_random (32) + session_id_len (1)
    let mut offset = 2 + 32;
    if body.len() <= offset {
        return (tls_version, tls_cipher);
    }
    let sid_len = body[offset] as usize;
    offset += 1;
    if body.len() < offset + sid_len + 2 {
        return (tls_version, tls_cipher);
    }
    offset += sid_len;

    let cipher_id = u16::from_be_bytes([body[offset], body[offset + 1]]);
    tls_cipher = Some(cipher_suite_name(cipher_id));
    offset += 2;

    // compression_method (1) + extensions_len (2)
    if body.len() < offset + 3 {
        return (tls_version, tls_cipher);
    }
    offset += 1;
    let exts_len = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
    offset += 2;

    let end = body.len().min(offset + exts_len);
    let mut pos = offset;
    while pos + 4 <= end {
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        if pos + ext_len > end {
            break;
        }
        // supported_versions (0x002b)
        if ext_type == 0x002b && ext_len == 2 {
            let negotiated = u16::from_be_bytes([body[pos], body[pos + 1]]);
            tls_version = Some(tls_version_name(negotiated));
        }
        pos += ext_len;
    }

    (tls_version, tls_cipher)
}

fn tls_version_name(ver: u16) -> String {
    match ver {
        0x0304 => "TLS 1.3".into(),
        0x0303 => "TLS 1.2".into(),
        0x0302 => "TLS 1.1".into(),
        0x0301 => "TLS 1.0".into(),
        other => format!("0x{other:04x}"),
    }
}

fn cipher_suite_name(id: u16) -> String {
    match id {
        0x1301 => "TLS_AES_128_GCM_SHA256".into(),
        0x1302 => "TLS_AES_256_GCM_SHA384".into(),
        0x1303 => "TLS_CHACHA20_POLY1305_SHA256".into(),
        0xc02f => "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256".into(),
        0xc02b => "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256".into(),
        0xc030 => "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384".into(),
        0xc02c => "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384".into(),
        0xcca8 => "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256".into(),
        0xcca9 => "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256".into(),
        other => format!("0x{other:04x}"),
    }
}

fn alert_level_name(level: u8) -> &'static str {
    match level {
        1 => "warning",
        2 => "fatal",
        _ => "unknown",
    }
}

pub fn tls_alert_name(code: u8) -> &'static str {
    match code {
        0 => "close_notify",
        10 => "unexpected_message",
        20 => "bad_record_mac",
        40 => "handshake_failure",
        42 => "bad_certificate",
        47 => "illegal_parameter",
        48 => "unknown_ca",
        49 => "access_denied",
        50 => "decode_error",
        70 => "protocol_version",
        71 => "insufficient_security",
        80 => "internal_error",
        86 => "inappropriate_fallback",
        90 => "user_canceled",
        109 => "missing_extension",
        110 => "unsupported_extension",
        112 => "unrecognized_name",
        120 => "no_application_protocol",
        _ => "unknown_alert",
    }
}

pub fn build_tls_client_hello(sni: &str) -> Vec<u8> {
    let sni_bytes = sni.trim().as_bytes();
    let seq = CLIENT_HELLO_SEQ.fetch_add(1, Ordering::Relaxed);

    let mut exts = Vec::with_capacity(160);

    // 1. server_name (0x0000)
    let sni_name_len = sni_bytes.len() as u16;
    let sni_list_len = sni_name_len + 3;
    let sni_ext_len = sni_list_len + 2;
    exts.extend_from_slice(&0x0000u16.to_be_bytes());
    exts.extend_from_slice(&sni_ext_len.to_be_bytes());
    exts.extend_from_slice(&sni_list_len.to_be_bytes());
    exts.push(0x00); // host_name
    exts.extend_from_slice(&sni_name_len.to_be_bytes());
    exts.extend_from_slice(sni_bytes);

    // 2. ec_point_formats (0x000b): uncompressed (0x00)
    exts.extend_from_slice(&[0x00, 0x0b, 0x00, 0x02, 0x01, 0x00]);

    // 3. supported_groups (0x000a): x25519 (0x001d), secp256r1 (0x0017), secp384r1 (0x0018)
    exts.extend_from_slice(&[
        0x00, 0x0a, 0x00, 0x08, 0x00, 0x06, 0x00, 0x1d, 0x00, 0x17, 0x00, 0x18,
    ]);

    // 4. alpn (0x0010): "h2", "http/1.1"
    exts.extend_from_slice(&[
        0x00, 0x10, 0x00, 0x0e, 0x00, 0x0c, 0x02, b'h', b'2', 0x08, b'h', b't', b't', b'p',
        b'/', b'1', b'.', b'1',
    ]);

    // 5. signature_algorithms (0x000d)
    exts.extend_from_slice(&[
        0x00, 0x0d, 0x00, 0x0e, 0x00, 0x0c, 0x04, 0x03, 0x08, 0x04, 0x04, 0x01, 0x05, 0x03,
        0x08, 0x05, 0x05, 0x01,
    ]);

    // 6. supported_versions (0x002b): TLS 1.3 (0x0304), TLS 1.2 (0x0303)
    exts.extend_from_slice(&[0x00, 0x2b, 0x00, 0x05, 0x04, 0x03, 0x04, 0x03, 0x03]);

    // 7. key_share (0x0033): x25519 (0x001d) with standard Curve25519 basepoint [9, 0, ...]
    exts.extend_from_slice(&[0x00, 0x33, 0x00, 0x26, 0x00, 0x24, 0x00, 0x1d, 0x00, 0x20]);
    let mut x25519_pub = [0u8; 32];
    x25519_pub[0] = 0x09;
    exts.extend_from_slice(&x25519_pub);

    let mut body = Vec::with_capacity(96 + exts.len());
    // legacy_version = TLS 1.2 (0x0303)
    body.extend_from_slice(&[0x03, 0x03]);

    // 32-byte client random
    let mut random = [0x42u8; 32];
    random[..8].copy_from_slice(&seq.to_be_bytes());
    body.extend_from_slice(&random);

    // 32-byte legacy_session_id for TLS 1.3 middlebox compatibility
    body.push(32);
    let mut session_id = [0x24u8; 32];
    session_id[..8].copy_from_slice(&seq.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
    body.extend_from_slice(&session_id);

    // cipher_suites (8 suites = 16 bytes)
    let cipher_suites: &[u8] = &[
        0x13, 0x01, // TLS_AES_128_GCM_SHA256
        0x13, 0x02, // TLS_AES_256_GCM_SHA384
        0x13, 0x03, // TLS_CHACHA20_POLY1305_SHA256
        0xc0, 0x2f, // TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
        0xc0, 0x2b, // TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
        0xc0, 0x30, // TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
        0xc0, 0x2c, // TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
        0xcc, 0xa8, // TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
    ];
    body.extend_from_slice(&(cipher_suites.len() as u16).to_be_bytes());
    body.extend_from_slice(cipher_suites);

    // legacy_compression_methods: [null]
    body.extend_from_slice(&[0x01, 0x00]);

    // extensions
    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);

    // Handshake header (type=0x01 ClientHello, 24-bit length)
    let hs_len = body.len() as u32;
    let mut record = Vec::with_capacity(9 + body.len());
    let rec_len = (4 + body.len()) as u16;
    record.extend_from_slice(&[0x16, 0x03, 0x01]);
    record.extend_from_slice(&rec_len.to_be_bytes());
    record.push(0x01);
    record.push(((hs_len >> 16) & 0xff) as u8);
    record.push(((hs_len >> 8) & 0xff) as u8);
    record.push((hs_len & 0xff) as u8);
    record.extend_from_slice(&body);
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_target() -> LinkTarget {
        LinkTarget {
            label: "cf".into(),
            host: "1.1.1.1".into(),
            port: 443,
            protocol: LinkProtocol::TlsSni {
                sni: Some("cloudflare.com".into()),
            },
        }
    }

    #[test]
    fn validate_link_input_allows_domains_and_enforces_ip_sni_and_bounds() {
        let valid = LinkTaskInput {
            targets: vec![
                base_target(),
                LinkTarget {
                    label: String::new(),
                    host: "cloudflare.com".into(),
                    port: 443,
                    protocol: LinkProtocol::TlsSni { sni: None },
                },
                LinkTarget {
                    label: String::new(),
                    host: "[2606:4700:4700::1111]".into(),
                    port: 443,
                    protocol: LinkProtocol::Tcp,
                },
            ],
            attempts_per_target: 3,
            timeout_ms: 1500,
            max_concurrency: 2,
            probe_all_ips: false,
        };
        assert!(validate_link_input(&valid).is_ok());

        let mut ip_missing_sni = valid.clone();
        ip_missing_sni.targets = vec![LinkTarget {
            label: "ip-no-sni".into(),
            host: "1.1.1.1".into(),
            port: 443,
            protocol: LinkProtocol::TlsSni { sni: None },
        }];
        assert!(matches!(
            validate_link_input(&ip_missing_sni),
            Err(ProbeError::InvalidInput(_))
        ));

        let mut bad_host = valid.clone();
        bad_host.targets = vec![LinkTarget {
            label: "bad".into(),
            host: "999.999.999.999".into(),
            port: 443,
            protocol: LinkProtocol::Tcp,
        }];
        assert!(matches!(
            validate_link_input(&bad_host),
            Err(ProbeError::InvalidInput(_))
        ));

        let mut bad_sni_chars = valid.clone();
        bad_sni_chars.targets[0].protocol = LinkProtocol::TlsSni {
            sni: Some("bad sni".into()),
        };
        assert!(matches!(
            validate_link_input(&bad_sni_chars),
            Err(ProbeError::InvalidInput(_))
        ));

        let mut empty_targets = valid.clone();
        empty_targets.targets.clear();
        assert!(matches!(
            validate_link_input(&empty_targets),
            Err(ProbeError::InvalidInput(_))
        ));

        let mut bad_attempts = valid.clone();
        bad_attempts.attempts_per_target = 21;
        assert!(matches!(
            validate_link_input(&bad_attempts),
            Err(ProbeError::InvalidInput(_))
        ));

        let mut bad_concurrency = valid.clone();
        bad_concurrency.max_concurrency = 6;
        assert!(matches!(
            validate_link_input(&bad_concurrency),
            Err(ProbeError::InvalidInput(_))
        ));

        let mut bad_timeout = valid;
        bad_timeout.timeout_ms = 200;
        assert!(matches!(
            validate_link_input(&bad_timeout),
            Err(ProbeError::InvalidInput(_))
        ));
    }

    #[test]
    fn client_hello_contains_valid_lengths_and_sni() {
        let hello = build_tls_client_hello("example.org");
        assert_eq!(hello[0], 0x16);
        assert_eq!(hello[1], 0x03);
        assert_eq!(hello[2], 0x01);
        let rec_len = u16::from_be_bytes([hello[3], hello[4]]) as usize;
        assert_eq!(rec_len, hello.len() - 5);
        assert_eq!(hello[5], 0x01);
        let hs_len =
            ((hello[6] as usize) << 16) | ((hello[7] as usize) << 8) | (hello[8] as usize);
        assert_eq!(hs_len, rec_len - 4);
        assert!(hello.windows(11).any(|w| w == b"example.org"));
    }

    #[test]
    fn parse_server_hello_handles_tls13_tls12_and_minimal_mock() {
        let (ver, cipher) = parse_server_hello(&[0x03, 0x03, 0x00, 0x00]);
        assert_eq!(ver.as_deref(), Some("TLS 1.2"));
        assert_eq!(cipher, None);

        let mut tls13_body = Vec::new();
        tls13_body.extend_from_slice(&[0x03, 0x03]); // legacy TLS 1.2
        tls13_body.extend_from_slice(&[0xaa; 32]); // random
        tls13_body.push(0); // session id len
        tls13_body.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
        tls13_body.push(0x00); // compression
        // extensions: supported_versions (0x002b, len=2, val=0x0304)
        tls13_body.extend_from_slice(&[0x00, 0x06, 0x00, 0x2b, 0x00, 0x02, 0x03, 0x04]);

        let (ver13, cipher13) = parse_server_hello(&tls13_body);
        assert_eq!(ver13.as_deref(), Some("TLS 1.3"));
        assert_eq!(cipher13.as_deref(), Some("TLS_AES_128_GCM_SHA256"));
    }
}
