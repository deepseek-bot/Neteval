<script setup lang="ts">
import { computed } from 'vue';
import {
  addLinkTarget,
  appStore,
  isRunning,
  type LinkFormTarget,
  removeLinkTarget,
  runLinkTest,
  savePrefs,
  stopCurrentTask,
} from '../stores/appState';
import { formatStageLabel, isIpLiteral, parsePastedLinkHost } from '../utils/format';
import LinkReportView from './LinkReportView.vue';

const runningInfo = computed(() =>
  typeof appStore.assessmentState === 'object' && 'running' in appStore.assessmentState
    ? appStore.assessmentState.running
    : null,
);

const runningThis = computed(() => isRunning());

function toggleRun(): void {
  if (runningThis.value) {
    void stopCurrentTask('user_cancelled');
  } else {
    void runLinkTest();
  }
}

function handleHostBlur(item: LinkFormTarget): void {
  const parsed = parsePastedLinkHost(item.host);
  if (parsed.host) {
    item.host = parsed.host;
  }
  if (parsed.port !== undefined) {
    item.port = parsed.port;
  }
  if (parsed.mode !== undefined) {
    item.mode = parsed.mode;
  }
  savePrefs();
}

function needsExplicitSni(item: LinkFormTarget): boolean {
  return item.mode === 'tls_sni' && isIpLiteral(item.host);
}

function openResultModal(): void {
  if (appStore.latestLinkReport) {
    appStore.modalReport = appStore.latestLinkReport;
  }
}
</script>

<template>
  <div class="link-page" :class="{ mobile: appStore.isMobile }">
    <div class="link-controls">
      <div class="targets-header">
        <span class="section-title">直连目标列表</span>
        <button
          type="button"
          class="btn-sm"
          :disabled="runningThis || appStore.linkForm.targets.length >= 64"
          @click="addLinkTarget"
        >
          + 添加目标
        </button>
      </div>

      <div v-if="!appStore.isMobile" class="target-col-heads">
        <span>域名 / IP</span>
        <span>端口</span>
        <span>握手方式</span>
        <span>备注（可选）</span>
        <span></span>
      </div>

      <div class="targets-list">
        <div
          v-for="(item, idx) in appStore.linkForm.targets"
          :key="idx"
          class="target-item"
        >
          <div class="target-row">
            <input
              v-model="item.host"
              type="text"
              class="mono"
              :disabled="runningThis"
              placeholder="域名 / IPv4 / IPv6"
              aria-label="域名或 IP"
              @blur="handleHostBlur(item)"
            />
            <input
              v-model.number="item.port"
              type="number"
              min="1"
              max="65535"
              class="mono port-input"
              :disabled="runningThis"
              placeholder="端口"
              aria-label="端口"
              @change="savePrefs"
            />
            <select
              v-model="item.mode"
              :disabled="runningThis"
              aria-label="握手方式"
              @change="savePrefs"
            >
              <option value="tls_sni">TLS+SNI</option>
              <option value="tcp">TCP</option>
            </select>
            <input
              v-model="item.label"
              type="text"
              :disabled="runningThis"
              placeholder="备注"
              aria-label="备注"
              @change="savePrefs"
            />
            <button
              type="button"
              class="btn-sm remove-btn"
              :disabled="runningThis || appStore.linkForm.targets.length <= 1"
              @click="removeLinkTarget(idx)"
            >
              删除
            </button>
          </div>

          <div v-if="needsExplicitSni(item)" class="sni-subrow">
            <span class="sni-label">SNI 域名</span>
            <input
              v-model="item.sni"
              type="text"
              class="mono"
              :disabled="runningThis"
              placeholder="直连 IP 执行 TLS+SNI 需指定 SNI（如 cloudflare.com）"
              aria-label="SNI 域名"
              @change="savePrefs"
            />
          </div>
        </div>
      </div>

      <div class="params-row">
        <label class="param-field">
          <span>每 IP 次数 (1~20)</span>
          <input
            v-model.number="appStore.linkForm.attempts_per_target"
            type="number"
            min="1"
            max="20"
            class="mono"
            :disabled="runningThis"
            @change="savePrefs"
          />
        </label>
        <label class="param-field">
          <span>超时 ms (500~15000)</span>
          <input
            v-model.number="appStore.linkForm.timeout_ms"
            type="number"
            min="500"
            max="15000"
            step="100"
            class="mono"
            :disabled="runningThis"
            @change="savePrefs"
          />
        </label>
        <label class="param-field">
          <span>并发数 (1~5)</span>
          <input
            v-model.number="appStore.linkForm.max_concurrency"
            type="number"
            min="1"
            max="5"
            class="mono"
            :disabled="runningThis"
            @change="savePrefs"
          />
        </label>
      </div>

      <label class="all-ips-toggle">
        <input
          v-model="appStore.linkForm.probe_all_ips"
          type="checkbox"
          :disabled="runningThis"
          @change="savePrefs"
        />
        <span>遍历全部解析 IP（每协议栈最多 8 个；默认仅测 IPv4 / IPv6 各第 1 个）</span>
      </label>

      <div class="link-actions">
        <button
          type="button"
          :class="runningThis ? 'btn-danger' : 'btn-primary'"
          @click="toggleRun"
        >
          {{ runningThis ? '停止' : '开始探测' }}
        </button>
        <button
          v-if="appStore.latestLinkReport?.link_reports"
          type="button"
          class="btn-sm"
          @click="openResultModal"
        >
          查看弹窗报告
        </button>
        <span v-if="runningInfo" class="mono progress-txt">
          {{ runningInfo.status_message || `${formatStageLabel(runningInfo.stage)} (${runningInfo.progress_pct}%)` }}
        </span>
      </div>
    </div>

    <LinkReportView
      v-if="appStore.latestLinkReports"
      :reports="appStore.latestLinkReports"
      :compact="appStore.isMobile"
    />

    <div v-else class="link-empty">
      {{
        runningThis && appStore.activeKind === 'link'
          ? '正在执行直连链路探测...'
          : '暂无直连链路探测结果'
      }}
    </div>
  </div>
</template>

<style scoped>
.link-page {
  flex: 1;
  padding: 14px;
  display: flex;
  flex-direction: column;
  gap: 12px;
  overflow-y: auto;
}

.link-controls {
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.targets-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
}

.section-title {
  font-weight: 600;
  font-size: 13px;
}

.target-col-heads,
.target-row {
  display: grid;
  grid-template-columns: minmax(170px, 1.5fr) 88px 110px minmax(120px, 1fr) 64px;
  gap: 8px;
  align-items: center;
}

.target-col-heads {
  font-size: 11px;
  color: var(--text-muted);
  padding: 0 2px;
}

.targets-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.target-item {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.sni-subrow {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 8px;
  background: var(--bg-muted);
  border: 1px dashed var(--border);
  border-radius: 6px;
}

.sni-label {
  font-size: 12px;
  color: var(--text-secondary);
  white-space: nowrap;
}

.sni-subrow input {
  flex: 1;
}

.params-row {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(160px, 1fr));
  gap: 8px;
}

.param-field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
  color: var(--text-secondary);
}

.all-ips-toggle {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 12px;
  color: var(--text-secondary);
  cursor: pointer;
}

.link-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 10px;
}

.progress-txt {
  font-size: 12px;
  color: var(--text-secondary);
}

.link-empty {
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 32px;
  text-align: center;
  color: var(--text-muted);
}

.link-page.mobile {
  padding: 12px;
  gap: 12px;
}

.link-page.mobile .link-controls {
  padding: 14px;
  gap: 12px;
}

.link-page.mobile .target-item {
  padding: 10px;
  background: var(--bg-muted);
  border: 1px solid var(--border);
  border-radius: 6px;
}

.link-page.mobile .target-row {
  grid-template-columns: 1fr;
  gap: 8px;
}

.link-page.mobile .sni-subrow {
  flex-direction: column;
  align-items: stretch;
  background: var(--bg-surface);
}

.link-page.mobile .link-actions {
  flex-direction: column;
  align-items: stretch;
  gap: 8px;
}

.link-page.mobile .link-actions button {
  width: 100%;
  min-height: 46px;
  font-size: 16px;
}
</style>
