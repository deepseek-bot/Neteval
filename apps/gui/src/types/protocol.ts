export type ProbeError =
  | 'unauthorized'
  | 'room_not_found'
  | 'room_full'
  | 'peer_timeout'
  | 'peer_left'
  | 'cancelled'
  | { invalid_input: string }
  | { server_unreachable: string }
  | { punch_failed: string }
  | { internal: string };

export type IpFamily = 'ipv4' | 'ipv6';

export type PunchStrategy = 'standard_udp_v6_first' | 'ipv4_only' | 'ipv6_only';

export type SignalingProtocol = 'ws' | 'wss';

export const SIGNALING_PROTOCOLS: SignalingProtocol[] = ['ws', 'wss'];

export const DEFAULT_SIGNALING_PORT = 34780;
export const DEFAULT_WSS_SIGNALING_PORT = 443;
export const DEFAULT_PROBE_PORT_P1 = 34778;
export const DEFAULT_PROBE_PORT_P2 = 34779;

export interface ServerConfig {
  protocol: SignalingProtocol;
  host: string;
  ws_port: number;
  probe_p1_port: number;
  probe_p2_port: number;
  token: string;
  helper_v4_p1: string;
}

export type P2pVerdict = 'excellent' | 'good' | 'unstable' | 'failed';

export type P2pLatencyTier = 'ultra_low' | 'low' | 'medium' | 'high';

export type P2pStabilityGrade =
  | 'rock_solid'
  | 'good'
  | 'mild_jitter'
  | 'severe_jitter'
  | 'failed';

export type NatStatus =
  | 'complete_full'
  | 'complete_single_vps'
  | 'public_stun_only'
  | 'unreachable';

export type NatMapping =
  | 'endpoint_independent'
  | 'address_or_port_dependent_symmetric'
  | 'unknown';

export type NatFiltering =
  | 'full_cone_nat1'
  | 'address_restricted_nat2'
  | 'port_restricted_nat3'
  | 'cone_nat1_or_nat2'
  | 'not_tested_public_stun'
  | 'unknown';

export interface LatencyPoint {
  seq: number;
  elapsed_ms: number;
  rtt_ms: number | null;
}

export interface LivePeerInfo {
  room_code?: string | null;
  peer_label?: string | null;
  ip_family?: IpFamily | null;
  active_peer_addr?: string | null;
  punch_elapsed_ms?: number | null;
}

export interface NatReport {
  status: NatStatus;
  public_ipv4: string | null;
  public_ipv6: string | null;
  ipv6_reachable: boolean;
  mapping: NatMapping;
  filtering: NatFiltering;
  estimated_difficulty: string;
  notes: string[];
}

export interface NatTaskInput {
  public_stun_servers: string[];
  primary_v4_p1: string | null;
  primary_v4_p2: string | null;
  primary_v6: string | null;
  helper_v4_p1: string | null;
  token: string | null;
  timeout_ms: number;
  require_vps?: boolean;
}

export interface P2pTaskInput {
  signaling_ws_url: string;
  room_code: string;
  token: string | null;
  peer_label: string;
  echo_udp_v4: string | null;
  echo_udp_v6: string | null;
  public_stun_servers: string[];
  candidate_timeout_ms: number;
  pair_timeout_secs: number;
  punch_timeout_ms: number;
  window_secs: number;
  packet_rate_hz: number;
  strategy: PunchStrategy;
}

export interface P2pReport {
  punched: boolean;
  peer_label: string | null;
  active_peer_addr: string | null;
  ip_family: IpFamily | null;
  punch_elapsed_ms: number | null;
  sent: number;
  received: number;
  loss_ratio: number;
  avg_rtt_ms: number | null;
  p50_rtt_ms?: number | null;
  p95_rtt_ms: number | null;
  jitter_ms: number | null;
  iqr_ms?: number | null;
  tail_bloat_ms?: number | null;
  spike_ratio?: number | null;
  latency_tier?: P2pLatencyTier | null;
  stability_grade?: P2pStabilityGrade | null;
  series: LatencyPoint[];
  verdict: P2pVerdict;
  failure_reason: string | null;
  interrupted_reason: string | null;
}

export type LinkProtocol = 'tcp' | { tls_sni: { sni?: string | null } };

export type LinkStepName = 'dns' | 'tcp_connect' | 'tls_client_hello' | 'tls_server_hello';

export type LinkStepStatus = 'ok' | 'failed' | 'skipped';

export interface LinkHandshakeStep {
  step: LinkStepName;
  status: LinkStepStatus;
  elapsed_ms?: number | null;
  detail?: string | null;
  error?: string | null;
}

export interface LinkDnsResolution {
  queried_host: string;
  elapsed_ms?: number | null;
  ipv4_addrs: string[];
  ipv6_addrs: string[];
  error?: string | null;
}

export interface LinkTarget {
  label: string;
  host: string;
  port: number;
  protocol: LinkProtocol;
}

export interface LinkTaskInput {
  targets: LinkTarget[];
  attempts_per_target: number;
  timeout_ms: number;
  max_concurrency: number;
  probe_all_ips?: boolean;
}

export interface LinkSample {
  seq: number;
  rtt_ms: number | null;
  tcp_rtt_ms?: number | null;
  tls_rtt_ms?: number | null;
  tls_version?: string | null;
  tls_cipher?: string | null;
  error?: string | null;
  steps?: LinkHandshakeStep[];
}

export interface LinkIpProbeResult {
  ip: string;
  ip_family: IpFamily;
  probed: boolean;
  reachable: boolean;
  sent: number;
  received: number;
  loss_ratio: number;
  avg_rtt_ms: number | null;
  min_rtt_ms: number | null;
  max_rtt_ms: number | null;
  avg_tcp_rtt_ms?: number | null;
  avg_tls_rtt_ms?: number | null;
  tls_version?: string | null;
  tls_cipher?: string | null;
  samples: LinkSample[];
}

export interface LinkTargetReport {
  label: string;
  host?: string;
  host_ip?: string;
  port: number;
  protocol: LinkProtocol;
  dns?: LinkDnsResolution | null;
  ip_results?: LinkIpProbeResult[];
  reachable: boolean;
  sent: number;
  received: number;
  loss_ratio: number;
  avg_rtt_ms: number | null;
  min_rtt_ms: number | null;
  max_rtt_ms: number | null;
  samples: LinkSample[];
}

export interface AssessmentReport {
  report_id: string;
  created_unix_ms: number;
  nat_report: NatReport | null;
  p2p_report: P2pReport | null;
  link_reports?: LinkTargetReport[] | null;
  storage_warning: string | null;
}

export interface ReportSummary {
  report_id: string;
  created_unix_ms: number;
  has_nat: boolean;
  nat_status: NatStatus | null;
  has_p2p: boolean;
  p2p_verdict: P2pVerdict | null;
  has_link?: boolean;
  link_target_count?: number | null;
  link_reachable_count?: number | null;
}

export interface RunningState {
  task_id: string;
  stage: string;
  progress_pct: number;
  live_point: LatencyPoint | null;
  live_peer?: LivePeerInfo | null;
  status_message?: string | null;
}

export type AssessmentState =
  | 'idle'
  | { running: RunningState }
  | { completed: AssessmentReport }
  | { cancelled: { reason: string | null } }
  | { failed: ProbeError };

export interface NodePreset {
  id: string;
  name: string;
  protocol: SignalingProtocol;
  host: string;
  ws_port: number;
  probe_p1_port: number;
  probe_p2_port: number;
  token: string;
  helper_v4_p1: string;
}

export const DEFAULT_STUN_SERVERS: string[] = [
  'stun.qq.com:3478',
  'stun.miwifi.com:3478',
  'stun.cloudflare.com:3478',
];
