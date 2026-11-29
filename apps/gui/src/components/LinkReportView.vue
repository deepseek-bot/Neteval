<script setup lang="ts">
import type {
  LinkHandshakeStep,
  LinkIpProbeResult,
  LinkSample,
  LinkStepName,
  LinkTargetReport,
} from '../types/protocol';
import {
  formatHostPort,
  formatLinkProtocol,
  formatLinkStatusBadge,
  formatLinkStepName,
  formatLossPct,
  formatMs,
  isIpv6Literal,
  linkTargetHost,
} from '../utils/format';

defineProps<{
  reports: LinkTargetReport[];
  compact?: boolean;
}>();

interface StepSummaryRow {
  step: LinkStepName;
  label: string;
  okCount: number;
  failedCount: number;
  skippedCount: number;
  avgMs: number | null;
}

function ipResultsFor(target: LinkTargetReport): LinkIpProbeResult[] {
  if (target.ip_results && target.ip_results.length > 0) {
    return target.ip_results;
  }
  const host = linkTargetHost(target);
  return [
    {
      ip: host,
      ip_family: isIpv6Literal(host) ? 'ipv6' : 'ipv4',
      probed: true,
      reachable: target.reachable,
      sent: target.sent,
      received: target.received,
      loss_ratio: target.loss_ratio,
      avg_rtt_ms: target.avg_rtt_ms,
      min_rtt_ms: target.min_rtt_ms,
      max_rtt_ms: target.max_rtt_ms,
      samples: target.samples,
    },
  ];
}

function summarizeSteps(samples: LinkSample[]): StepSummaryRow[] {
  const order: LinkStepName[] = ['tcp_connect', 'tls_client_hello', 'tls_server_hello'];
  const map = new Map<LinkStepName, LinkHandshakeStep[]>();

  for (const sample of samples) {
    for (const step of sample.steps ?? []) {
      const list = map.get(step.step);
      if (list) {
        list.push(step);
      } else {
        map.set(step.step, [step]);
      }
    }
  }

  const rows: StepSummaryRow[] = [];
  for (const key of order) {
    const items = map.get(key);
    if (!items || items.length === 0) continue;
    let okCount = 0;
    let failedCount = 0;
    let skippedCount = 0;
    const msList: number[] = [];
    for (const it of items) {
      if (it.status === 'ok') okCount += 1;
      else if (it.status === 'failed') failedCount += 1;
      else skippedCount += 1;
      if (typeof it.elapsed_ms === 'number' && Number.isFinite(it.elapsed_ms) && it.status === 'ok') {
        msList.push(it.elapsed_ms);
      }
    }
    const avgMs =
      msList.length > 0 ? msList.reduce((acc, v) => acc + v, 0) / msList.length : null;
    rows.push({
      step: key,
      label: formatLinkStepName(key),
      okCount,
      failedCount,
      skippedCount,
      avgMs,
    });
  }
  return rows;
}

function uniqueErrors(samples: LinkSample[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const s of samples) {
    const err = s.error?.trim();
    if (err && !seen.has(err)) {
      seen.add(err);
      out.push(err);
    }
  }
  return out;
}

function hasAnyFailure(samples: LinkSample[]): boolean {
  return samples.some((s) => Boolean(s.error) || s.rtt_ms === null);
}

function stepStatusTone(row: StepSummaryRow): string {
  if (row.failedCount === 0 && row.okCount > 0) return 'step-ok';
  if (row.okCount > 0) return 'step-warn';
  return 'step-fail';
}

function stepGlyph(status: LinkHandshakeStep['status']): string {
  if (status === 'ok') return '✓';
  if (status === 'failed') return '✗';
  return '–';
}

function stepStatusClass(status: LinkHandshakeStep['status']): string {
  if (status === 'ok') return 'step-ok';
  if (status === 'failed') return 'step-fail';
  return 'step-skip';
}
</script>

<template>
  <div class="link-reports" :class="{ compact }">
    <div v-for="(target, tIdx) in reports" :key="tIdx" class="target-card">
      <div class="target-head">
        <div class="target-title-wrap">
          <strong class="target-title">
            {{ target.label.trim() || formatHostPort(linkTargetHost(target), target.port) }}
          </strong>
          <span v-if="target.label.trim()" class="target-endpoint mono">
            {{ formatHostPort(linkTargetHost(target), target.port) }}
          </span>
          <span class="tag mono">
            {{ formatLinkProtocol(target.protocol, linkTargetHost(target)) }}
          </span>
        </div>
        <span
          class="status-pill"
          :class="`tone-${formatLinkStatusBadge(target.sent, target.received, true).tone}`"
        >
          {{ formatLinkStatusBadge(target.sent, target.received, true).label }}
        </span>
      </div>

      <div class="summary-grid">
        <div class="metric-box">
          <span class="k">成功 / 丢包</span>
          <span class="v mono">
            {{ target.received }}/{{ target.sent }} ({{ formatLossPct(target.loss_ratio) }})
          </span>
        </div>
        <div class="metric-box">
          <span class="k">平均 RTT</span>
          <span class="v mono">{{ formatMs(target.avg_rtt_ms) }}</span>
        </div>
        <div class="metric-box">
          <span class="k">最小 RTT</span>
          <span class="v mono">{{ formatMs(target.min_rtt_ms) }}</span>
        </div>
        <div class="metric-box">
          <span class="k">最大 RTT</span>
          <span class="v mono">{{ formatMs(target.max_rtt_ms) }}</span>
        </div>
      </div>

      <div v-if="target.dns" class="dns-section">
        <div class="sub-heading">
          <span>DNS 解析：</span>
          <span class="mono">{{ target.dns.queried_host }}</span>
          <span class="muted mono">（耗时 {{ formatMs(target.dns.elapsed_ms) }}）</span>
        </div>
        <div v-if="target.dns.error" class="err-line mono">
          {{ target.dns.error }}
        </div>
        <div class="dns-families">
          <div class="dns-col">
            <div class="dns-col-title">IPv4 (A 记录)</div>
            <div v-if="target.dns.ipv4_addrs.length === 0" class="dns-empty muted">无 A 记录</div>
            <div v-for="ip in target.dns.ipv4_addrs" :key="ip" class="dns-ip-line mono">
              {{ ip }}
            </div>
          </div>
          <div class="dns-col">
            <div class="dns-col-title">IPv6 (AAAA 记录)</div>
            <div v-if="target.dns.ipv6_addrs.length === 0" class="dns-empty muted">无 AAAA 记录</div>
            <div v-for="ip in target.dns.ipv6_addrs" :key="ip" class="dns-ip-line mono">
              {{ ip }}
            </div>
          </div>
        </div>
      </div>

      <div class="ip-results-list">
        <div
          v-for="(ipRes, iIdx) in ipResultsFor(target)"
          :key="`${ipRes.ip}-${iIdx}`"
          class="ip-card"
        >
          <div class="ip-head">
            <div class="ip-title-wrap">
              <span class="fam-tag mono">
                {{ ipRes.ip_family === 'ipv6' ? 'IPv6' : 'IPv4' }}
              </span>
              <span class="ip-addr mono">{{ formatHostPort(ipRes.ip, target.port) }}</span>
            </div>
            <span
              class="status-pill"
              :class="`tone-${formatLinkStatusBadge(ipRes.sent, ipRes.received, ipRes.probed).tone}`"
            >
              {{ formatLinkStatusBadge(ipRes.sent, ipRes.received, ipRes.probed).label }}
            </span>
          </div>

          <div v-if="!ipRes.probed" class="unprobed-note">
            已解析但未探测（开启“遍历全部解析 IP”后探测，每协议栈最多 8 个）
          </div>

          <template v-else>
            <div class="ip-metrics">
              <div class="ip-metric-line">
                <span class="k">收发 / 丢包</span>
                <span class="v mono">
                  {{ ipRes.received }}/{{ ipRes.sent }} · {{ formatLossPct(ipRes.loss_ratio) }}
                </span>
              </div>
              <div class="ip-metric-line">
                <span class="k">总 RTT (均值 / 最小 / 最大)</span>
                <span class="v mono">
                  {{ formatMs(ipRes.avg_rtt_ms) }} / {{ formatMs(ipRes.min_rtt_ms) }} /
                  {{ formatMs(ipRes.max_rtt_ms) }}
                </span>
              </div>
              <div
                v-if="ipRes.avg_tcp_rtt_ms != null || ipRes.avg_tls_rtt_ms != null"
                class="ip-metric-line"
              >
                <span class="k">TCP / TLS 耗时拆分</span>
                <span class="v mono">
                  TCP {{ formatMs(ipRes.avg_tcp_rtt_ms) }} · TLS {{ formatMs(ipRes.avg_tls_rtt_ms) }}
                </span>
              </div>
              <div v-if="ipRes.tls_version || ipRes.tls_cipher" class="ip-metric-line">
                <span class="k">TLS 协商版本</span>
                <span class="v mono">{{ ipRes.tls_version ?? '--' }}</span>
              </div>
              <div v-if="ipRes.tls_cipher" class="ip-metric-line">
                <span class="k">TLS 密码套件</span>
                <span class="v mono">{{ ipRes.tls_cipher }}</span>
              </div>
            </div>

            <div v-if="summarizeSteps(ipRes.samples).length > 0" class="step-summary">
              <div class="sub-heading">握手分步汇总</div>
              <div
                v-for="row in summarizeSteps(ipRes.samples)"
                :key="row.step"
                class="step-summary-row"
              >
                <span class="step-name">{{ row.label }}</span>
                <span class="step-stat mono" :class="stepStatusTone(row)">
                  成功 {{ row.okCount }} / 失败 {{ row.failedCount
                  }}{{ row.skippedCount > 0 ? ` / 跳过 ${row.skippedCount}` : '' }}
                </span>
                <span class="step-ms mono">{{ formatMs(row.avgMs) }}</span>
              </div>
            </div>

            <div v-if="uniqueErrors(ipRes.samples).length > 0" class="err-list">
              <div
                v-for="(err, eIdx) in uniqueErrors(ipRes.samples)"
                :key="eIdx"
                class="err-line mono"
              >
                {{ err }}
              </div>
            </div>

            <details
              v-if="ipRes.samples.length > 0"
              class="samples-details"
              :open="hasAnyFailure(ipRes.samples) || ipRes.samples.length <= 2"
            >
              <summary class="samples-summary">
                逐次握手明细（共 {{ ipRes.samples.length }} 次）
              </summary>
              <div class="samples-list">
                <div v-for="s in ipRes.samples" :key="s.seq" class="sample-block">
                  <div class="sample-head mono">
                    <span>第 {{ s.seq }} 次</span>
                    <span :class="s.rtt_ms != null ? 'step-ok' : 'step-fail'">
                      {{ s.rtt_ms != null ? `总 ${formatMs(s.rtt_ms)}` : '失败' }}
                    </span>
                  </div>
                  <div v-if="s.steps && s.steps.length > 0" class="sample-steps">
                    <div
                      v-for="(st, stIdx) in s.steps"
                      :key="stIdx"
                      class="sample-step-line"
                    >
                      <span class="step-glyph mono" :class="stepStatusClass(st.status)">
                        {{ stepGlyph(st.status) }}
                      </span>
                      <span class="sample-step-name">{{ formatLinkStepName(st.step) }}</span>
                      <span v-if="st.elapsed_ms != null" class="sample-step-ms mono">
                        {{ formatMs(st.elapsed_ms) }}
                      </span>
                      <span v-if="st.error" class="sample-step-err mono">{{ st.error }}</span>
                      <span v-else-if="st.detail" class="sample-step-detail mono">
                        {{ st.detail }}
                      </span>
                    </div>
                  </div>
                  <div v-else-if="s.error" class="sample-step-err mono">
                    {{ s.error }}
                  </div>
                </div>
              </div>
            </details>
          </template>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.link-reports {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.target-card {
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.target-head {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
}

.target-title-wrap {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}

.target-title {
  font-size: 14px;
  font-weight: 700;
}

.target-endpoint {
  font-size: 12px;
  color: var(--text-secondary);
}

.tag,
.fam-tag {
  font-size: 11px;
  padding: 2px 7px;
  border-radius: 4px;
  background: var(--bg-subtle);
  color: var(--text-secondary);
}

.status-pill {
  font-size: 12px;
  font-weight: 600;
  padding: 2px 8px;
  border-radius: 4px;
}

.tone-muted {
  color: var(--text-muted);
  background: var(--bg-muted);
}

.summary-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(145px, 1fr));
  gap: 8px;
}

.metric-box {
  background: var(--bg-muted);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 7px 10px;
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.k {
  font-size: 11px;
  color: var(--text-muted);
}

.v {
  font-size: 13px;
  font-weight: 600;
}

.dns-section {
  background: var(--bg-muted);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 9px 10px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.sub-heading {
  font-size: 12px;
  font-weight: 600;
  color: var(--text);
}

.muted {
  color: var(--text-muted);
  font-weight: 400;
}

.dns-families {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
  gap: 8px;
}

.dns-col {
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 5px;
  padding: 6px 8px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.dns-col-title {
  font-size: 11px;
  color: var(--text-muted);
  font-weight: 600;
}

.dns-ip-line,
.dns-empty {
  font-size: 12px;
  line-height: 1.45;
  word-break: break-all;
}

.ip-results-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.ip-card {
  border: 1px solid var(--border);
  background: var(--bg-muted);
  border-radius: 6px;
  padding: 9px 10px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.ip-head {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
}

.ip-title-wrap {
  display: flex;
  align-items: center;
  gap: 8px;
}

.ip-addr {
  font-size: 13px;
  font-weight: 600;
  word-break: break-all;
}

.unprobed-note {
  font-size: 12px;
  color: var(--text-muted);
}

.ip-metrics {
  display: flex;
  flex-direction: column;
  gap: 4px;
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 5px;
  padding: 7px 9px;
}

.ip-metric-line {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: baseline;
  gap: 4px 12px;
}

.step-summary {
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 5px;
  padding: 7px 9px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.step-summary-row {
  display: grid;
  grid-template-columns: minmax(140px, 1fr) auto auto;
  gap: 6px 12px;
  align-items: center;
  font-size: 12px;
  padding-top: 3px;
  border-top: 1px dashed var(--border);
}

.step-summary-row:first-of-type {
  border-top: none;
  padding-top: 0;
}

.step-name {
  color: var(--text);
}

.step-ms {
  color: var(--text-secondary);
}

.err-list {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.err-line {
  font-size: 12px;
  color: var(--danger);
  background: var(--danger-soft);
  border-radius: 5px;
  padding: 6px 8px;
  word-break: break-word;
}

.samples-details {
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 5px;
  padding: 6px 9px;
}

.samples-summary {
  cursor: pointer;
  font-size: 12px;
  font-weight: 600;
  color: var(--text-secondary);
}

.samples-list {
  margin-top: 8px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.sample-block {
  border-top: 1px solid var(--border);
  padding-top: 6px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.sample-block:first-child {
  border-top: none;
  padding-top: 0;
}

.sample-head {
  display: flex;
  justify-content: space-between;
  font-size: 12px;
  font-weight: 600;
}

.sample-steps {
  display: flex;
  flex-direction: column;
  gap: 3px;
  padding-left: 8px;
}

.sample-step-line {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 4px 8px;
  font-size: 12px;
  line-height: 1.45;
}

.step-glyph {
  font-weight: 700;
  width: 12px;
}

.sample-step-name {
  color: var(--text);
  font-weight: 600;
}

.sample-step-ms {
  color: var(--text-secondary);
}

.sample-step-detail {
  color: var(--text-secondary);
  word-break: break-word;
}

.sample-step-err {
  color: var(--danger);
  word-break: break-word;
}

.step-ok {
  color: var(--success, #16a34a);
}

.step-warn {
  color: #d97706;
}

.step-fail {
  color: var(--danger);
}

.step-skip {
  color: var(--text-muted);
}

.compact .step-summary-row {
  grid-template-columns: 1fr auto;
}
</style>
