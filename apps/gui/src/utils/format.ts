import {
  DEFAULT_WSS_SIGNALING_PORT,
  type AssessmentReport,
  type LinkProtocol,
  LinkStepName,
  LinkTargetReport,
  NatFiltering,
  NatMapping,
  NatStatus,
  P2pLatencyTier,
  P2pReport,
  P2pStabilityGrade,
  P2pVerdict,
  ProbeError,
  PunchStrategy,
  SignalingProtocol,
} from '../types/protocol';

const STAGE_LABELS: Record<string, string> = {
  probing_nat: '正在探测公网映射与 NAT 过滤行为',
  probing_links: '正在直连探测目标节点',
  preparing_candidates: '正在采集本机网络与公网候选地址',
  connecting_signaling: '正在连接信令节点',
  reconnecting_signaling: '信令服务器不可达，正在自动重试',
  waiting_for_peer: '已成功连接节点并进入房间，等待对端加入',
  punching: '双端同步打洞中',
  sampling: '直连通道已建立，正在固定窗口采样',
  saving_report: '正在保存评估报告',
};

export function formatStageLabel(stage: string): string {
  return STAGE_LABELS[stage] ?? stage;
}

export function formatProbeError(err: ProbeError): string {
  if (typeof err === 'string') {
    switch (err) {
      case 'unauthorized':
        return '访问口令错误或未填写';
      case 'room_not_found':
        return '房间不存在或已过期';
      case 'room_full':
        return '该房间人数已满或服务端达到 64 房间上限';
      case 'peer_timeout':
        return '等待对端加入超时';
      case 'peer_left':
        return '对端已主动退出测试';
      case 'cancelled':
        return '测试已取消';
    }
  }
  if ('invalid_input' in err) {
    if (err.invalid_input === 'task_already_running') {
      return '已有任务正在运行';
    }
    return `参数格式或范围有误：${err.invalid_input}`;
  }
  if ('server_unreachable' in err) {
    return `信令/探测服务器不可达或连接断开：${err.server_unreachable}`;
  }
  if ('punch_failed' in err) {
    return `打洞失败：${err.punch_failed}`;
  }
  if ('internal' in err) {
    return `内部异常：${err.internal}`;
  }
  return '未知错误';
}

export function formatVerdict(verdict: P2pVerdict): {
  label: string;
  tone: 'excellent' | 'good' | 'unstable' | 'failed';
} {
  switch (verdict) {
    case 'excellent':
      return { label: '直连极佳', tone: 'excellent' };
    case 'good':
      return { label: '直连可用', tone: 'good' };
    case 'unstable':
      return { label: '存在明显抖动或丢包', tone: 'unstable' };
    case 'failed':
      return { label: '打洞超时或连接失败', tone: 'failed' };
  }
}

export function formatStabilityGrade(
  grade: P2pStabilityGrade | null | undefined,
  fallbackVerdict?: P2pVerdict,
): {
  label: string;
  tone: 'excellent' | 'good' | 'unstable' | 'failed';
} {
  switch (grade) {
    case 'rock_solid':
      return { label: '极稳', tone: 'excellent' };
    case 'good':
      return { label: '良好', tone: 'good' };
    case 'mild_jitter':
      return { label: '轻度抖动', tone: 'good' };
    case 'severe_jitter':
      return { label: '剧烈抖动', tone: 'unstable' };
    case 'failed':
      return { label: '打洞超时或连接失败', tone: 'failed' };
    default:
      return fallbackVerdict
        ? formatVerdict(fallbackVerdict)
        : { label: '未知', tone: 'unstable' };
  }
}

export function formatLatencyTier(
  tier: P2pLatencyTier | null | undefined,
  avgRttMs?: number | null,
): string | null {
  switch (tier) {
    case 'ultra_low':
      return '极低延迟';
    case 'low':
      return '低延迟';
    case 'medium':
      return '中等延迟';
    case 'high':
      return '跨区高延迟';
    default:
      if (avgRttMs === null || avgRttMs === undefined || Number.isNaN(avgRttMs)) {
        return null;
      }
      if (avgRttMs < 30) return '极低延迟';
      if (avgRttMs < 80) return '低延迟';
      if (avgRttMs <= 150) return '中等延迟';
      return '跨区高延迟';
  }
}

export function formatP2pHeadline(report: P2pReport): {
  label: string;
  tone: 'excellent' | 'good' | 'unstable' | 'failed';
} {
  const stability = formatStabilityGrade(report.stability_grade, report.verdict);
  if (stability.tone === 'failed' || !report.punched) {
    return stability;
  }
  const latency = formatLatencyTier(report.latency_tier, report.avg_rtt_ms);
  return {
    label: latency ? `${stability.label} · ${latency}` : stability.label,
    tone: stability.tone,
  };
}

export function formatNatStatus(status: NatStatus): string {
  switch (status) {
    case 'complete_full':
      return '完整探测（主+辅节点）';
    case 'complete_single_vps':
      return '单 VPS 增强探测';
    case 'public_stun_only':
      return '零 VPS 公共 STUN';
    case 'unreachable':
      return '节点全部不可达';
  }
}

export function formatNatMapping(mapping: NatMapping): string {
  switch (mapping) {
    case 'endpoint_independent':
      return '锥形映射 (Endpoint-Independent)';
    case 'address_or_port_dependent_symmetric':
      return '对称型 NAT4 (Dependent)';
    case 'unknown':
      return '未知';
  }
}

export function formatNatFiltering(filtering: NatFiltering): string {
  switch (filtering) {
    case 'full_cone_nat1':
      return '全锥形 NAT1 (Full Cone)';
    case 'address_restricted_nat2':
      return '受限锥形 NAT2 (Address-Restricted)';
    case 'port_restricted_nat3':
      return '端口受限锥形 NAT3 (Port-Restricted)';
    case 'cone_nat1_or_nat2':
      return '锥形 NAT1 / NAT2';
    case 'not_tested_public_stun':
      return '未测过滤（纯公共 STUN 模式）';
    case 'unknown':
      return '未知';
  }
}

export function formatTime(unixMs: number): string {
  const d = new Date(unixMs);
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

export function formatMs(val: number | null | undefined, digits = 1): string {
  if (val === null || val === undefined || Number.isNaN(val)) {
    return '--';
  }
  return `${val.toFixed(digits)} ms`;
}

export function formatLossPct(ratio: number | null | undefined): string {
  if (ratio === null || ratio === undefined || Number.isNaN(ratio)) {
    return '--';
  }
  return `${(ratio * 100).toFixed(1)}%`;
}

export function generateRoomCode(length = 8): string {
  const alphabet = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789';
  const arr = new Uint32Array(length);
  crypto.getRandomValues(arr);
  return Array.from(arr, (x) => alphabet[x % alphabet.length]).join('');
}

export function validateRoomCode(code: string): string | null {
  if (code.length < 4 || code.length > 16 || !/^[A-Za-z0-9]+$/.test(code)) {
    return '房间号需为 4～16 位字母或数字';
  }
  return null;
}

export function validateWsUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) {
    return '请填写信令服务器 ws:// 或 wss:// 地址';
  }
  if (!/^wss?:\/\//i.test(trimmed)) {
    return '信令地址必须以 ws:// 或 wss:// 开头';
  }
  if (/[\s#]/.test(trimmed)) {
    return '信令地址不能包含空格或 # 片段';
  }
  return null;
}

const IPV4_REGEX =
  /^(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}$/;

export function isIpv4Literal(host: string): boolean {
  return IPV4_REGEX.test(host.trim());
}

export function isIpv6Literal(host: string): boolean {
  const trimmed = host.trim();
  if (!trimmed) return false;
  const bare =
    trimmed.startsWith('[') && trimmed.endsWith(']')
      ? trimmed.slice(1, -1)
      : trimmed;
  if (!bare.includes(':') || /[\s/?#@[\]]/.test(bare)) {
    return false;
  }
  try {
    const parsed = new URL(`http://[${bare}]`);
    return parsed.hostname.startsWith('[') && parsed.hostname.endsWith(']');
  } catch {
    return false;
  }
}

export function normalizeHost(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.startsWith('[') && trimmed.endsWith(']') && isIpv6Literal(trimmed)) {
    return trimmed.slice(1, -1);
  }
  return trimmed;
}

export function isIpLiteral(raw: string): boolean {
  const norm = normalizeHost(raw);
  return isIpv4Literal(norm) || isIpv6Literal(norm);
}

export function isValidDomainOrIp(raw: string): boolean {
  const norm = normalizeHost(raw).replace(/\.+$/, '');
  if (!norm || norm.length > 255) return false;
  if (isIpv4Literal(norm) || isIpv6Literal(norm)) return true;
  const labels = norm.split('.');
  for (const label of labels) {
    if (!label || label.length > 63) return false;
    if (!/^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?$/.test(label)) {
      return false;
    }
  }
  return /[A-Za-z]/.test(labels[labels.length - 1]);
}

export function parsePastedLinkHost(raw: string): {
  host: string;
  port?: number;
  mode?: 'tcp' | 'tls_sni';
} {
  let s = raw.trim();
  if (!s) return { host: '' };

  let mode: 'tcp' | 'tls_sni' | undefined;
  const lower = s.toLowerCase();
  if (lower.startsWith('https://') || lower.startsWith('tls://')) {
    mode = 'tls_sni';
    s = s.slice(s.indexOf('://') + 3);
  } else if (lower.startsWith('http://') || lower.startsWith('tcp://')) {
    mode = 'tcp';
    s = s.slice(s.indexOf('://') + 3);
  }

  // Strip path, query, fragment
  const slashIdx = s.search(/[/?#]/);
  if (slashIdx >= 0) {
    s = s.slice(0, slashIdx);
  }
  s = s.trim();

  if (!s) return { host: '', mode };

  // [IPv6]:port
  if (s.startsWith('[')) {
    const closeIdx = s.indexOf(']');
    if (closeIdx > 1) {
      const inner = s.slice(1, closeIdx);
      const rest = s.slice(closeIdx + 1).trim();
      if (rest.startsWith(':')) {
        const port = parseValidPort(rest.slice(1));
        if (port !== null) {
          return { host: inner, port, mode };
        }
      }
      if (!rest && isIpv6Literal(inner)) {
        return { host: inner, mode };
      }
    }
  }

  // Bare IPv6
  if (isIpv6Literal(s)) {
    return { host: normalizeHost(s), mode };
  }

  // host:port
  const colonIdx = s.lastIndexOf(':');
  if (colonIdx > 0 && s.indexOf(':') === colonIdx) {
    const hostPart = normalizeHost(s.slice(0, colonIdx));
    const port = parseValidPort(s.slice(colonIdx + 1));
    if (port !== null && hostPart) {
      return { host: hostPart, port, mode };
    }
  }

  return { host: normalizeHost(s).replace(/\.+$/, ''), mode };
}

export function formatHostPort(host: string, port: number): string {
  const normalized = normalizeHost(host);
  if (isIpv6Literal(normalized)) {
    return `[${normalized}]:${port}`;
  }
  return `${normalized}:${port}`;
}

export function buildWsUrl(
  protocol: SignalingProtocol,
  host: string,
  port: number,
): string {
  return `${protocol}://${formatHostPort(normalizeHost(host), port)}`;
}

function parseValidPort(portStr: string): number | null {
  if (!/^\d+$/.test(portStr)) return null;
  const n = Number(portStr);
  return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : null;
}

export function parseServerPaste(
  raw: string,
):
  | { ok: true; protocol?: SignalingProtocol; host: string; ws_port?: number }
  | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { ok: true, host: '' };
  }
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(trimmed) && !/^wss?:\/\//i.test(trimmed)) {
    return { ok: false, error: '信令地址必须以 ws:// 或 wss:// 开头' };
  }
  if (/^wss?:\/\//i.test(trimmed)) {
    if (/[\s#]/.test(trimmed)) {
      return { ok: false, error: '信令地址不能包含空格或 # 片段' };
    }
    const protocol: SignalingProtocol = /^wss:\/\//i.test(trimmed) ? 'wss' : 'ws';
    try {
      const parsed = new URL(trimmed);
      const host = normalizeHost(parsed.hostname);
      if (!host) {
        return { ok: false, error: '信令地址缺少主机名' };
      }
      if (parsed.port) {
        const port = parseValidPort(parsed.port);
        if (port === null) {
          return { ok: false, error: '信令端口需为 1~65535 的整数' };
        }
        return { ok: true, protocol, host, ws_port: port };
      }
      if (protocol === 'wss') {
        return { ok: true, protocol: 'wss', host, ws_port: DEFAULT_WSS_SIGNALING_PORT };
      }
      if (/^ws:\/\/(?:\[[^\]]+\]|[^/?#:]+):80(?:[/?]|$)/i.test(trimmed)) {
        return { ok: true, protocol: 'ws', host, ws_port: 80 };
      }
      return { ok: true, protocol: 'ws', host };
    } catch {
      return { ok: false, error: '信令地址格式有误' };
    }
  }

  const bracketed = /^\[([^\]]+)\](?::(\d+))?$/.exec(trimmed);
  if (bracketed) {
    const host = bracketed[1];
    if (!isIpv6Literal(host)) {
      return { ok: false, error: 'IPv6 地址格式有误' };
    }
    if (bracketed[2] !== undefined) {
      const port = parseValidPort(bracketed[2]);
      if (port === null) {
        return { ok: false, error: '信令端口需为 1~65535 的整数' };
      }
      return { ok: true, host, ws_port: port };
    }
    return { ok: true, host };
  }

  if (isIpv6Literal(trimmed)) {
    return { ok: true, host: normalizeHost(trimmed) };
  }

  const hostPort = /^([^:\s/]+):(\d+)$/.exec(trimmed);
  if (hostPort) {
    const port = parseValidPort(hostPort[2]);
    if (port === null) {
      return { ok: false, error: '信令端口需为 1~65535 的整数' };
    }
    return { ok: true, host: hostPort[1], ws_port: port };
  }

  return { ok: true, host: normalizeHost(trimmed) };
}

export function validateServerConfig(
  protocol: SignalingProtocol,
  host: string,
  wsPort: number,
): string | null {
  const normalized = normalizeHost(host);
  if (!normalized) {
    return '请填写服务器域名或 IP';
  }
  if (/[\s/?#@]/.test(normalized)) {
    return '服务器主机名格式有误';
  }
  if (!Number.isInteger(wsPort) || wsPort < 1 || wsPort > 65535) {
    return '信令端口需为 1~65535 的整数';
  }
  const wsUrl = buildWsUrl(protocol, normalized, wsPort);
  const wsErr = validateWsUrl(wsUrl);
  if (wsErr) {
    return wsErr;
  }
  try {
    const parsed = new URL(wsUrl);
    if (!parsed.hostname) {
      return '服务器主机名格式有误';
    }
  } catch {
    return '服务器主机名或端口格式有误';
  }
  return null;
}

export function formatPunchStrategy(strategy: PunchStrategy): string {
  switch (strategy) {
    case 'standard_udp_v6_first':
      return 'IPv6 优先（默认）';
    case 'ipv4_only':
      return '仅 IPv4';
    case 'ipv6_only':
      return '仅 IPv6';
  }
}

export function linkTargetHost(target: LinkTargetReport): string {
  return target.host ?? target.host_ip ?? '';
}

export function formatLinkProtocol(protocol: LinkProtocol, fallbackHost?: string): string {
  if (protocol === 'tcp') {
    return 'TCP';
  }
  const sni = protocol.tls_sni.sni?.trim() || fallbackHost?.trim();
  return sni ? `TLS+SNI (${sni})` : 'TLS+SNI';
}

export function formatLinkStepName(step: LinkStepName): string {
  switch (step) {
    case 'dns':
      return 'DNS 解析';
    case 'tcp_connect':
      return 'TCP 建联';
    case 'tls_client_hello':
      return '发送 ClientHello (SNI)';
    case 'tls_server_hello':
      return '接收 ServerHello';
  }
}

export function formatLinkStatusBadge(
  sent: number,
  received: number,
  probed = true,
): { label: string; tone: 'excellent' | 'unstable' | 'failed' | 'muted' } {
  if (!probed) {
    return { label: '未探测', tone: 'muted' };
  }
  if (sent === 0 || received === 0) {
    return { label: '不可达', tone: 'failed' };
  }
  if (received < sent) {
    return { label: `部分失败 (${received}/${sent})`, tone: 'unstable' };
  }
  return { label: '可达', tone: 'excellent' };
}

export function formatLinkReportText(report: AssessmentReport): string {
  const links = report.link_reports ?? [];
  const lines: string[] = [];
  lines.push(`报告 ID: ${report.report_id}`);
  lines.push(`时间: ${formatTime(report.created_unix_ms)}`);
  lines.push(`目标数: ${links.length}`);

  for (const t of links) {
    const host = linkTargetHost(t);
    const title = t.label.trim() ? `${t.label.trim()} (${formatHostPort(host, t.port)})` : formatHostPort(host, t.port);
    const status = formatLinkStatusBadge(t.sent, t.received, true).label;
    lines.push('');
    lines.push(`=== ${title} ===`);
    lines.push(`握手方式: ${formatLinkProtocol(t.protocol, host)}`);
    lines.push(`总体状态: ${status} (${t.received}/${t.sent}, 丢包 ${formatLossPct(t.loss_ratio)})`);
    lines.push(
      `总 RTT: 平均 ${formatMs(t.avg_rtt_ms)} / 最小 ${formatMs(t.min_rtt_ms)} / 最大 ${formatMs(t.max_rtt_ms)}`,
    );

    if (t.dns) {
      lines.push(`DNS 解析: ${t.dns.queried_host} (耗时 ${formatMs(t.dns.elapsed_ms)})`);
      if (t.dns.error) {
        lines.push(`  DNS 错误: ${t.dns.error}`);
      }
      if (t.dns.ipv4_addrs.length === 0) {
        lines.push('  IPv4 (A): 无记录');
      } else {
        for (const ip of t.dns.ipv4_addrs) {
          lines.push(`  IPv4 (A): ${ip}`);
        }
      }
      if (t.dns.ipv6_addrs.length === 0) {
        lines.push('  IPv6 (AAAA): 无记录');
      } else {
        for (const ip of t.dns.ipv6_addrs) {
          lines.push(`  IPv6 (AAAA): ${ip}`);
        }
      }
    }

    const ipList =
      t.ip_results && t.ip_results.length > 0
        ? t.ip_results
        : [
            {
              ip: host,
              ip_family: (isIpv6Literal(host) ? 'ipv6' : 'ipv4') as 'ipv4' | 'ipv6',
              probed: true,
              reachable: t.reachable,
              sent: t.sent,
              received: t.received,
              loss_ratio: t.loss_ratio,
              avg_rtt_ms: t.avg_rtt_ms,
              min_rtt_ms: t.min_rtt_ms,
              max_rtt_ms: t.max_rtt_ms,
              samples: t.samples,
            },
          ];

    for (const ipRes of ipList) {
      const fam = ipRes.ip_family === 'ipv6' ? 'IPv6' : 'IPv4';
      const badge = formatLinkStatusBadge(ipRes.sent, ipRes.received, ipRes.probed).label;
      lines.push(`  [${fam}] ${formatHostPort(ipRes.ip, t.port)} -> ${badge}`);
      if (!ipRes.probed) {
        continue;
      }
      lines.push(
        `    收发: ${ipRes.received}/${ipRes.sent} | 丢包 ${formatLossPct(ipRes.loss_ratio)} | 总 RTT ${formatMs(ipRes.avg_rtt_ms)} (TCP ${formatMs(ipRes.avg_tcp_rtt_ms)} / TLS ${formatMs(ipRes.avg_tls_rtt_ms)})`,
      );
      if (ipRes.tls_version || ipRes.tls_cipher) {
        lines.push(
          `    TLS 协商: ${ipRes.tls_version ?? '--'} / ${ipRes.tls_cipher ?? '--'}`,
        );
      }
      for (const s of ipRes.samples) {
        const sHead = s.rtt_ms !== null && s.rtt_ms !== undefined ? `${s.rtt_ms.toFixed(1)} ms` : '失败';
        lines.push(`    第 ${s.seq} 次: ${sHead}`);
        if (s.steps && s.steps.length > 0) {
          for (const st of s.steps) {
            const mark = st.status === 'ok' ? '成功' : st.status === 'failed' ? '失败' : '跳过';
            const ms = st.elapsed_ms !== null && st.elapsed_ms !== undefined ? ` (${st.elapsed_ms.toFixed(1)} ms)` : '';
            const msg = st.error ?? st.detail ?? '';
            lines.push(`      [${mark}] ${formatLinkStepName(st.step)}${ms}${msg ? ` - ${msg}` : ''}`);
          }
        } else if (s.error) {
          lines.push(`      错误: ${s.error}`);
        }
      }
    }
  }

  return lines.join('\n');
}

export interface FormattedNatNote {
  kind: 'mappings' | 'text';
  title?: string;
  entries?: { source: string; mapped: string }[];
  text?: string;
}

export function formatNatNoteEntries(notes: string[]): FormattedNatNote[] {
  return notes.map((note) => {
    const trimmed = note.trim();
    const stunMatch = /^Resolved public STUN IPs:\s*(.+)$/i.exec(trimmed);
    if (stunMatch) {
      return {
        kind: 'mappings',
        title: '公共 STUN 节点解析 IP',
        entries: parseKvMappingList(stunMatch[1]),
      };
    }

    const match = /^Observed IPv4 mappings:\s*(.+)$/i.exec(trimmed);
    if (!match) {
      return { kind: 'text', text: note };
    }
    return {
      kind: 'mappings',
      title: '观测到的 IPv4 映射',
      entries: parseKvMappingList(match[1]),
    };
  });
}

function parseKvMappingList(raw: string): { source: string; mapped: string }[] {
  return raw
    .split(/,\s*/)
    .map((item) => item.trim())
    .filter((item) => item.length > 0)
    .map((item) => {
      const eqIdx = item.lastIndexOf('=');
      if (eqIdx === -1) {
        return { source: item, mapped: '' };
      }
      return {
        source: item.slice(0, eqIdx).trim(),
        mapped: item.slice(eqIdx + 1).trim(),
      };
    });
}
