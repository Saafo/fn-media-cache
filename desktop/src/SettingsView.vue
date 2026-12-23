<script setup lang="ts">
import { computed, reactive, ref, shallowRef, watch } from 'vue'
import { copyText, desktopCall, errorText, get, isDesktop, jobAction, post, storeToken } from './api'
import type { ConnectionInfo, DesktopStatus, Policy, ProxyRequest, ServerSettings, Snapshot } from './api'
import { compactCount, GiB, MiB, size } from './downloads'
import QrPopover from './QrPopover.vue'

const props = defineProps<{ desktop?: DesktopStatus; snapshot?: Snapshot; visible: boolean }>()
const emit = defineEmits<{
  refresh: []
  notice: [message: string, kind?: 'info' | 'success' | 'error']
  serverSaved: [status: DesktopStatus]
}>()

type SubTab = 'conn' | 'play' | 'cache' | 'diag'
const subTabs: { key: SubTab; label: string }[] = [
  { key: 'conn', label: '连接' },
  { key: 'play', label: '播放与下载' },
  { key: 'cache', label: '空间与清理' },
  { key: 'diag', label: '诊断与高级' },
]
const activeTab = ref<SubTab>('conn')

const mode = ref<'sync' | 'local' | 'incognito'>('sync')
const server = ref<ServerSettings>()
const alternates = ref('')
const webConn = ref<ConnectionInfo>()
const webAlternates = ref('')
const webPasscode = ref('')
const loadingWebConn = ref(false)
const savingWebConn = ref(false)
const policy = ref<Policy>()
const retentionHours = ref<number | ''>('')
const savingPolicy = ref(false)
const savingServer = ref(false)
const pickingCacheDir = ref(false)
const applyingCacheDir = ref(false)
const pendingCacheDir = ref<string | null | undefined>(undefined)
const migrateCache = ref(true)
const savedPolicy = ref<Policy>()
const savedServer = ref('')

// Diagnostics state
const requests = shallowRef<ProxyRequest[]>([])
const loadingRequests = ref(false)
const capturingId = ref('')
const requestTime = new Intl.DateTimeFormat(undefined, {
  hour: '2-digit', minute: '2-digit', second: '2-digit', fractionalSecondDigits: 3, hourCycle: 'h23',
})

type NumericKey = Exclude<
  keyof Policy,
  | 'incognito' | 'local_history' | 'auto_prefetch' | 'pause_during_playback'
  | 'prevent_idle_sleep' | 'cleanup_enabled' | 'cleanup_previous_episodes'
  | 'prefetch_after_seconds' | 'retention_seconds'
>
type NumberField = [key: NumericKey, label: string, min: number, max: number | undefined, scale?: number]

const downloadFields: NumberField[] = [
  ['bytes_per_second', '下载限速（MiB/s）', 0, 1024, MiB],
  ['playback_cooldown_seconds', '回源结束后等待（秒）', 0, 3600],
  ['prefetch_count', '预取集数', 1, 20],
]
const cacheFields: NumberField[] = [
  ['cache_limit_bytes', '缓存上限（GiB）', 0.01, undefined, GiB],
  ['reserved_disk_bytes', '磁盘预留（MiB）', 0, undefined, MiB],
]
const advancedFields: NumberField[] = [
  ['scheduler_interval_seconds', '调度间隔（秒）', 1, 3600],
  ['route_result_ttl_seconds', '测速结果有效期（分钟）', 0.5, 1440, 60],
  ['route_timeout_seconds', '线路测速超时（秒）', 1, 120],
  ['route_sample_bytes', '线路测速样本（KiB）', 1, 1024, 1024],
  ['retry_max_attempts', '自动重试次数', 0, 100],
  ['retry_base_seconds', '首次重试间隔（秒）', 1, 86400],
  ['retry_max_seconds', '最长重试间隔（秒）', 1, 86400],
  ['session_check_seconds', '会话检查间隔（秒）', 1, 3600],
  ['resume_detection_seconds', '恢复检测阈值（秒）', 1, 3600],
]
const allFields = [...downloadFields, ...cacheFields, ...advancedFields]
const numbers = reactive<Partial<Record<NumericKey, string | number>>>({})

const optionalRetention = computed(() => props.snapshot?.automation.optional_retention_supported === true)

const policyPayload = computed(() => {
  if (!policy.value) return
  const payload = {
    ...policy.value,
    incognito: mode.value === 'incognito',
    local_history: mode.value === 'local',
    cleanup_enabled: optionalRetention.value || policy.value.cleanup_enabled,
    retention_seconds: retentionHours.value === '' ? null : Math.round(Number(retentionHours.value) * 3600),
  }
  for (const [key, , , , scale = 1] of allFields) payload[key] = Math.round(Number(numbers[key]) * scale)
  return payload
})

const serverPayload = computed(() => server.value && normalizeServer(server.value, alternates.value.split('\n')))
const policyChanged = computed(() => Boolean(policyPayload.value) && JSON.stringify(policyPayload.value) !== JSON.stringify(savedPolicy.value))
const serverChanged = computed(() => Boolean(serverPayload.value) && JSON.stringify(serverPayload.value) !== savedServer.value)

const webConnPayload = computed(() => {
  if (!webConn.value) return
  return {
    upstream_alternates: webAlternates.value.split('\n').map(value => value.trim().replace(/\/+$/, '')).filter(Boolean),
    admin_passcode: webPasscode.value.trim(),
  }
})
const webConnChanged = computed(() => {
  if (!webConn.value || !webConnPayload.value) return false
  return JSON.stringify(webConnPayload.value.upstream_alternates) !== JSON.stringify(webConn.value.upstream_alternates)
    || webConnPayload.value.admin_passcode !== webConn.value.admin_passcode
})
const webHost = computed(() => {
  const host = typeof window !== 'undefined' ? window.location.hostname : '127.0.0.1'
  return host.includes(':') && !host.startsWith('[') ? `[${host}]` : host
})
const webProxyAddress = computed(() => webConn.value ? `http://${webHost.value}:${webConn.value.proxy_port}` : '')
const webAdminAddress = computed(() => webConn.value ? `http://${webHost.value}:${webConn.value.admin_port}` : '')

const historyDescriptions: Record<'sync' | 'local' | 'incognito', string> = {
  sync: '播放进度与飞牛服务器同步，多设备续播一致',
  local: '最近播放和续播位置仅保存在本机，不会上传到服务器',
  incognito: '不记录也不上报播放进度，关闭前请先退出播放页避免补报',
}

const episodeCleanupDisabled = computed(() =>
  !policy.value || (!optionalRetention.value && !policy.value.cleanup_enabled) || mode.value === 'incognito',
)

function normalizeServer(settings: ServerSettings, addresses: string[]): ServerSettings {
  return {
    ...settings,
    upstream: settings.upstream.trim().replace(/\/+$/, ''),
    upstream_alternates: addresses.map(value => value.trim().replace(/\/+$/, '')).filter(Boolean),
    admin_passcode: (settings.admin_passcode ?? '').trim(),
    admin_port: settings.admin_port || 28006,
  }
}

function assignServer(settings: ServerSettings) {
  server.value = {
    ...settings,
    admin_port: settings.admin_port || 28006,
    admin_passcode: settings.admin_passcode ?? '',
  }
  alternates.value = settings.upstream_alternates.join('\n')
  savedServer.value = JSON.stringify(serverPayload.value)
}

function loadPolicyFromSnapshot(snapshot: Snapshot) {
  const { automation } = snapshot
  const values = { ...automation.policy, cache_limit_bytes: automation.cache_limit_bytes }
  if (optionalRetention.value && !values.cleanup_enabled) {
    values.cleanup_previous_episodes = false
    values.retention_seconds = null
  }
  policy.value = values
  retentionHours.value = values.retention_seconds === null ? '' : values.retention_seconds / 3600
  mode.value = values.incognito ? 'incognito' : values.local_history ? 'local' : 'sync'
  for (const [key, , , , scale = 1] of allFields) numbers[key] = values[key] / scale
  savedPolicy.value = policyPayload.value
}

function revertPolicy() {
  if (props.snapshot) loadPolicyFromSnapshot(props.snapshot)
}

function revertServer() {
  if (props.desktop?.settings) assignServer(props.desktop.settings)
}

function assignWebConn(info: ConnectionInfo) {
  webConn.value = info
  webAlternates.value = info.upstream_alternates.join('\n')
  webPasscode.value = info.admin_passcode
}

function revertWebConn() {
  if (webConn.value) assignWebConn(webConn.value)
}

async function readWebConnection() {
  if (isDesktop || !props.snapshot || loadingWebConn.value) return
  loadingWebConn.value = true
  try {
    const info = await get('/connection')
    if (!webConn.value || !webConnChanged.value) assignWebConn(info)
    else webConn.value = info
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    loadingWebConn.value = false
  }
}

watch(() => props.desktop?.settings, settings => {
  if (settings && (!server.value || !serverChanged.value)) assignServer(settings)
}, { immediate: true })

watch(() => props.snapshot, snapshot => {
  if (!snapshot) {
    policy.value = undefined
    requests.value = []
    webConn.value = undefined
    return
  }
  if (!isDesktop && !webConn.value) void readWebConnection()
  if (policy.value && savedPolicy.value) {
    if (!savingPolicy.value) {
      const enabled = snapshot.automation.policy.prevent_idle_sleep
      if (policy.value.prevent_idle_sleep === savedPolicy.value.prevent_idle_sleep) {
        policy.value.prevent_idle_sleep = enabled
      }
      savedPolicy.value.prevent_idle_sleep = enabled
    }
    return
  }
  loadPolicyFromSnapshot(snapshot)
}, { immediate: true })

async function readProxyRequests() {
  if (!props.snapshot || loadingRequests.value) return
  loadingRequests.value = true
  try {
    requests.value = await get('/proxy-requests')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    loadingRequests.value = false
  }
}

watch([() => props.visible, activeTab], ([vis, tab]) => {
  if (!vis || !props.snapshot) return
  if (tab === 'diag') void readProxyRequests()
  if (!isDesktop && (tab === 'conn' || tab === 'cache')) void readWebConnection()
})

async function savePolicy() {
  const payload = policyPayload.value
  if (savingPolicy.value || !payload || !policyChanged.value) return
  savingPolicy.value = true
  try {
    const { prevent_idle_sleep, ...otherPreferences } = payload
    await post('/automation/policy', prevent_idle_sleep === savedPolicy.value?.prevent_idle_sleep ? otherPreferences : payload)
    savedPolicy.value = payload
    emit('notice', '偏好设置已保存', 'success')
    emit('refresh')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    savingPolicy.value = false
  }
}

async function saveServer() {
  const settings = serverPayload.value
  if (savingServer.value || !settings || !serverChanged.value) return
  if (settings.admin_passcode && (settings.admin_passcode.length < 4 || settings.admin_passcode.length > 6)) {
    emit('notice', '手机管理密码需要 4 到 6 位', 'error')
    return
  }
  savingServer.value = true
  try {
    const status = await desktopCall('save_server', { settings })
    savedServer.value = JSON.stringify(normalizeServer(status.settings, status.settings.upstream_alternates))
    if (JSON.stringify(serverPayload.value) === JSON.stringify(settings)) {
      assignServer(status.settings)
    }
    emit('serverSaved', status)
    emit('notice', '连接配置已保存并重启后台', 'success')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    savingServer.value = false
  }
}

async function saveWebConn() {
  const payload = webConnPayload.value
  if (savingWebConn.value || !payload || !webConnChanged.value || !webConn.value) return
  if (webConn.value.lan_access && !payload.admin_passcode) {
    emit('notice', '局域网管理开启时必须设置 4 到 6 位密码', 'error')
    return
  }
  if (payload.admin_passcode && (payload.admin_passcode.length < 4 || payload.admin_passcode.length > 6)) {
    emit('notice', '手机管理密码需要 4 到 6 位', 'error')
    return
  }
  const passcodeChanged = payload.admin_passcode !== webConn.value.admin_passcode
  savingWebConn.value = true
  try {
    const result = await post('/connection', payload)
    if (result.token) storeToken(result.token)
    assignWebConn(result.connection)
    emit('notice', passcodeChanged ? '连接配置已保存，新密码已生效' : '连接配置已保存并生效', 'success')
    emit('refresh')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    savingWebConn.value = false
  }
}

async function copyAddr(text: string, label: string) {
  const ok = await copyText(text)
  emit('notice', ok ? `已复制${label}` : '复制失败', ok ? 'success' : 'error')
}

const hasCachedBytes = computed(() =>
  (props.snapshot?.downloads ?? []).some(job => job.state !== 'removed' && job.downloaded > 0),
)
const pendingCacheTarget = computed(() => {
  if (pendingCacheDir.value === undefined) return ''
  return pendingCacheDir.value ?? props.desktop?.default_cache_dir ?? ''
})

async function openCacheDir() {
  try {
    await desktopCall('open_cache_dir', undefined)
  } catch (error) {
    emit('notice', errorText(error), 'error')
  }
}

async function pickCacheDir() {
  if (pickingCacheDir.value || applyingCacheDir.value) return
  pickingCacheDir.value = true
  try {
    const chosen = await desktopCall('pick_cache_dir', undefined)
    if (!chosen) return
    if (chosen === props.desktop?.cache_dir) {
      emit('notice', '所选目录与当前缓存目录相同')
      return
    }
    pendingCacheDir.value = chosen === props.desktop?.default_cache_dir ? null : chosen
    migrateCache.value = hasCachedBytes.value
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    pickingCacheDir.value = false
  }
}

function requestDefaultCacheDir() {
  if (!props.desktop?.custom_cache_dir || applyingCacheDir.value) return
  pendingCacheDir.value = null
  migrateCache.value = hasCachedBytes.value
}

async function applyCacheDir() {
  if (pendingCacheDir.value === undefined || applyingCacheDir.value) return
  applyingCacheDir.value = true
  try {
    const status = await desktopCall('change_cache_dir', {
      cacheDir: pendingCacheDir.value,
      migrate: hasCachedBytes.value && migrateCache.value,
    })
    pendingCacheDir.value = undefined
    emit('serverSaved', status)
    emit('notice', '缓存目录已更新并重启后台', 'success')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    applyingCacheDir.value = false
  }
}

async function openLogs() {
  try {
    await desktopCall('open_logs', undefined)
  } catch (error) {
    emit('notice', errorText(error), 'error')
  }
}

async function capture(item: ProxyRequest, sample: boolean) {
  if (capturingId.value || !item.observation_id) return
  capturingId.value = item.observation_id
  try {
    const saved = await post('/downloads', { observation_id: item.observation_id, ...(sample ? { paused: true } : {}) })
    const job = (await get('/downloads')).find(value => value.id === saved.id)
    if (sample) {
      if (job && ['queued', 'downloading'].includes(job.state)) {
        emit('notice', '已有完整下载任务')
        return
      }
      const result = await post(`/downloads/${saved.id}/cache-samples`, {})
      emit('notice', `已缓存 ${size(result.downloaded_bytes)} 样本`, 'success')
    } else {
      if (job && ['paused', 'failed', 'cancelled', 'removed'].includes(job.state)) await jobAction(job, 'resume')
      emit('notice', job?.state === 'complete' ? '已完整缓存' : '已加入下载队列', 'success')
    }
    emit('refresh')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    capturingId.value = ''
  }
}
</script>

<template>
  <section data-view="settings">
    <header class="page-head">
      <h1 tabindex="-1">设置</h1>
    </header>

    <div class="settings-tabs">
      <div class="seg" role="tablist" aria-label="设置分类">
        <button
          v-for="tab in subTabs"
          :key="tab.key"
          type="button"
          role="tab"
          :aria-selected="activeTab === tab.key"
          :class="{ active: activeTab === tab.key }"
          @click="activeTab = tab.key"
        >{{ tab.label }}</button>
      </div>
    </div>

    <!-- 1. CONNECTION (Desktop Only) -->
    <form v-if="activeTab === 'conn' && isDesktop && server" id="desktop-panel" @submit.prevent="saveServer">
      <section class="card">
        <div class="card-head">
          <h2>飞牛服务器</h2>
        </div>
        <div class="set-list">
          <label class="set-row stack-mobile">
            <div class="set-info">
              <b>主地址</b>
            </div>
            <input v-model="server.upstream" type="url" class="input-wide" placeholder="http://192.168.1.10:5666" required>
          </label>
          <label class="set-row stack-mobile align-top">
            <div class="set-info">
              <b>备用地址</b>
              <small>每行一个，主线路异常时自动切换</small>
            </div>
            <textarea
              v-model="alternates"
              class="input-wide"
              rows="2"
              placeholder="可选，每行填一个备用地址"
              autocapitalize="off"
              autocorrect="off"
              spellcheck="false"
            ></textarea>
          </label>
        </div>
      </section>

      <section class="card">
        <div class="card-head">
          <h2>局域网与手机管理</h2>
        </div>
        <div class="set-list">
          <div class="set-row">
            <div class="set-info">
              <b>允许局域网设备连接</b>
              <small>同时开放播放器代理和手机管理页到局域网</small>
            </div>
            <button
              type="button"
              role="switch"
              class="switch"
              :aria-checked="server.lan_access"
              @click="server.lan_access = !server.lan_access"
            ></button>
          </div>
          <label v-if="!desktop?.running && server.lan_access" class="set-row set-sub stack-mobile">
            <div class="set-info">
              <b>手机管理密码（4–6 位）</b>
              <small>留空保存时会自动生成随机 4 位密码</small>
            </div>
            <input
              v-model="server.admin_passcode"
              type="text"
              maxlength="6"
              class="input-short mono"
              placeholder="自动生成"
              autocomplete="off"
            >
          </label>
        </div>

        <!-- Live Dual Port Summary (Passcode editable inline right inside Mobile Admin card) -->
        <div v-if="desktop?.running" class="endpoint-section">
          <div class="endpoint-grid">
            <div class="endpoint-item">
              <div class="endpoint-top">
                <strong>播放器代理</strong>
                <span class="tag blue">{{ desktop.settings.lan_access ? '局域网' : '仅本机' }}</span>
              </div>
              <p class="muted">填进电视、手机或电脑播放器服务器地址</p>
              <div class="copy-bar">
                <code>{{ desktop.proxy_address }}</code>
                <button type="button" class="btn sm" @click="copyAddr(desktop.proxy_address, '播放器代理地址')">复制</button>
              </div>
              <p v-if="desktop.settings.lan_access && desktop.local_proxy_address !== desktop.proxy_address" class="endpoint-hint muted">
                本机可用 <button type="button" class="link-btn mono" @click="copyAddr(desktop.local_proxy_address, '本机代理地址')">{{ desktop.local_proxy_address }}</button>
              </p>
            </div>
            <div class="endpoint-item">
              <div class="endpoint-top">
                <strong>手机管理页</strong>
                <label v-if="server.lan_access" class="inline-pin" title="手机浏览器登录密码，4–6 位，留空保存时自动生成">
                  <span>密码</span>
                  <input
                    v-model="server.admin_passcode"
                    type="text"
                    maxlength="6"
                    class="inline-pin-input mono"
                    placeholder="自动"
                    autocomplete="off"
                  >
                </label>
                <span v-else class="tag">仅本机</span>
              </div>
              <p class="muted">手机或平板浏览器打开远程选片与管理缓存</p>
              <div class="copy-bar">
                <code>{{ desktop.admin_address }}</code>
                <div class="copy-bar-actions">
                  <QrPopover
                    v-if="desktop.settings.lan_access && desktop.admin_address"
                    :value="desktop.admin_address"
                    :passcode="desktop.settings.admin_passcode"
                    placement="top"
                  >
                    <button type="button" class="btn ghost sm qr-icon-btn" aria-label="扫码打开手机管理页">
                      <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
                        <rect x="3" y="3" width="7" height="7" rx="1.2" />
                        <rect x="14" y="3" width="7" height="7" rx="1.2" />
                        <rect x="3" y="14" width="7" height="7" rx="1.2" />
                        <path d="M14 14h3v3h-3zM20 14v3M14 20h7" />
                      </svg>
                    </button>
                  </QrPopover>
                  <button type="button" class="btn sm" @click="copyAddr(desktop.admin_address, '管理页地址')">复制</button>
                </div>
              </div>
              <p v-if="desktop.settings.lan_access && !desktop.lan_ip" class="endpoint-hint muted">未检测到局域网 IP，暂显示本机地址</p>
            </div>
          </div>
        </div>
      </section>

      <details class="card disclosure-card">
        <summary>端口与日志轮换</summary>
        <div class="set-list inner-list">
          <label class="set-row">
            <div class="set-info"><b>代理端口</b></div>
            <input v-model.number="server.proxy_port" type="number" class="input-num" min="1" max="65535" required>
          </label>
          <label class="set-row">
            <div class="set-info"><b>管理页端口</b></div>
            <input v-model.number="server.admin_port" type="number" class="input-num" min="1" max="65535" required>
          </label>
          <label class="set-row">
            <div class="set-info"><b>单份日志上限（MiB）</b></div>
            <input v-model.number="server.log_max_megabytes" type="number" class="input-num" min="1" max="1024" required>
          </label>
          <label class="set-row">
            <div class="set-info"><b>保留日志份数</b></div>
            <input v-model.number="server.log_keep_files" type="number" class="input-num" min="1" max="20" required>
          </label>
        </div>
      </details>

      <Transition name="toast">
        <div v-if="serverChanged" class="unsaved-bar" role="region" aria-label="未保存的连接设置">
          <span>连接配置已修改，保存后将重启后台</span>
          <div class="unsaved-actions">
            <button type="button" class="btn ghost sm" :disabled="savingServer" @click="revertServer">还原</button>
            <button type="submit" class="btn primary sm" :disabled="savingServer">
              {{ savingServer ? '保存中…' : '保存并重启' }}
            </button>
          </div>
        </div>
      </Transition>
    </form>

    <!-- 1B. CONNECTION (Web / Mobile) -->
    <form v-if="activeTab === 'conn' && !isDesktop" @submit.prevent="saveWebConn">
      <div v-if="!webConn" class="card empty-block muted">
        {{ loadingWebConn ? '正在读取连接配置…' : '暂无连接配置' }}
      </div>
      <template v-else>
        <section class="card">
          <div class="card-head">
            <h2>飞牛服务器</h2>
          </div>
          <div class="set-list">
            <div class="set-row stack-mobile">
              <div class="set-info">
                <b>主地址</b>
              </div>
              <div class="readonly-value">
                <code class="mono">{{ webConn.upstream }}</code>
                <span class="tag">仅电脑端修改</span>
              </div>
            </div>
            <label class="set-row stack-mobile align-top">
              <div class="set-info">
                <b>备用地址</b>
                <small>每行一个，主线路异常时自动切换</small>
              </div>
              <textarea
              v-model="webAlternates"
              class="input-wide"
              rows="2"
              placeholder="可选，每行填一个备用地址"
              autocapitalize="off"
              autocorrect="off"
              spellcheck="false"
            ></textarea>
            </label>
          </div>
        </section>

        <section class="card">
          <div class="card-head">
            <h2>局域网与手机管理</h2>
            <span class="tag">开关与端口仅电脑端修改</span>
          </div>
          <div class="endpoint-section endpoint-section-plain">
            <div class="endpoint-grid">
              <div class="endpoint-item">
                <div class="endpoint-top">
                  <strong>播放器代理</strong>
                  <span class="tag blue">{{ webConn.lan_access ? '局域网' : '仅本机' }}</span>
                </div>
                <p class="muted">填进电视、手机或电脑播放器服务器地址</p>
                <div class="copy-bar">
                  <code>{{ webProxyAddress }}</code>
                  <button type="button" class="btn sm" @click="copyAddr(webProxyAddress, '播放器代理地址')">复制</button>
                </div>
              </div>
              <div class="endpoint-item">
                <div class="endpoint-top">
                  <strong>手机管理页</strong>
                  <label class="inline-pin" title="手机浏览器登录密码，4–6 位">
                    <span>密码</span>
                    <input
                      v-model="webPasscode"
                      type="text"
                      maxlength="6"
                      class="inline-pin-input mono"
                      :placeholder="webConn.lan_access ? '4–6 位' : '未设置'"
                      autocomplete="off"
                      autocapitalize="off"
                      autocorrect="off"
                      spellcheck="false"
                    >
                  </label>
                </div>
                <p class="muted">手机或平板浏览器打开远程选片与管理缓存</p>
                <div class="copy-bar">
                  <code>{{ webAdminAddress }}</code>
                  <div class="copy-bar-actions">
                    <QrPopover
                      v-if="webConn.lan_access && webAdminAddress"
                      :value="webAdminAddress"
                      :passcode="webConn.admin_passcode"
                      placement="top"
                    >
                      <button type="button" class="btn ghost sm qr-icon-btn" aria-label="显示手机管理页二维码">
                        <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
                          <rect x="3" y="3" width="7" height="7" rx="1.2" />
                          <rect x="14" y="3" width="7" height="7" rx="1.2" />
                          <rect x="3" y="14" width="7" height="7" rx="1.2" />
                          <path d="M14 14h3v3h-3zM20 14v3M14 20h7" />
                        </svg>
                      </button>
                    </QrPopover>
                    <button type="button" class="btn sm" @click="copyAddr(webAdminAddress, '管理页地址')">复制</button>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </section>

        <Transition name="toast">
          <div v-if="webConnChanged" class="unsaved-bar" role="region" aria-label="未保存的连接设置">
            <span>连接配置已修改</span>
            <div class="unsaved-actions">
              <button type="button" class="btn ghost sm" :disabled="savingWebConn" @click="revertWebConn">还原</button>
              <button type="submit" class="btn primary sm" :disabled="savingWebConn">
                {{ savingWebConn ? '保存中…' : '保存' }}
              </button>
            </div>
          </div>
        </Transition>
      </template>
    </form>

    <!-- 2. PLAYBACK & DOWNLOADS -->
    <div v-if="activeTab === 'play' && policy" class="settings-pane">
      <section class="card">
        <div class="card-head"><h2>播放与下载策略</h2></div>
        <div class="set-list">
          <div class="set-row stack-mobile">
            <div class="set-info">
              <b>播放记录模式</b>
              <small>{{ historyDescriptions[mode] }}</small>
            </div>
            <div class="seg" role="radiogroup" aria-label="播放记录模式">
              <button type="button" :class="{ active: mode === 'sync' }" @click="mode = 'sync'">同步</button>
              <button type="button" :class="{ active: mode === 'local' }" @click="mode = 'local'">本地</button>
              <button type="button" :class="{ active: mode === 'incognito' }" @click="mode = 'incognito'">无痕</button>
            </div>
          </div>

          <div class="set-row">
            <div class="set-info">
              <b>{{ snapshot?.automation.playback_range_cache_supported ? '优先下载正在播放的影片' : '播放回源时暂停下载' }}</b>
              <small>
                {{ snapshot?.automation.playback_range_cache_supported
                  ? '先缓存播放片段并补完当前影片，关闭后仍会缓存播放片段，其他任务按队列继续'
                  : '从服务器读取视频时暂停后台下载，只读本地缓存时不受影响' }}
              </small>
            </div>
            <button
              type="button"
              role="switch"
              class="switch"
              :aria-checked="policy.pause_during_playback"
              @click="policy.pause_during_playback = !policy.pause_during_playback"
            ></button>
          </div>

          <div class="set-row">
            <div class="set-info">
              <b>自动预取后续剧集</b>
            </div>
            <button
              type="button"
              role="switch"
              class="switch"
              :aria-checked="policy.auto_prefetch"
              @click="policy.auto_prefetch = !policy.auto_prefetch"
            ></button>
          </div>

          <template v-if="policy.auto_prefetch">
            <label class="set-row set-sub">
              <div class="set-info"><b>预取集数</b></div>
              <input v-model.number="numbers.prefetch_count" type="number" class="input-num" min="1" max="20" step="1" required>
            </label>
            <label v-if="policy.prefetch_after_seconds !== undefined" class="set-row set-sub">
              <div class="set-info">
                <b>播放触发时长（秒）</b>
                <small>0 为立即触发</small>
              </div>
              <input v-model.number="policy.prefetch_after_seconds" type="number" class="input-num" min="0" max="3600" step="1" required>
            </label>
          </template>

          <label class="set-row">
            <div class="set-info">
              <b>下载限速（MiB/s）</b>
              <small>0 为不限速</small>
            </div>
            <input v-model.number="numbers.bytes_per_second" type="number" class="input-num" min="0" max="1024" step="any" required>
          </label>

          <label class="set-row">
            <div class="set-info">
              <b>回源结束后等待（秒）</b>
            </div>
            <input v-model.number="numbers.playback_cooldown_seconds" type="number" class="input-num" min="0" max="3600" step="1" required>
          </label>

          <div v-if="snapshot?.automation.prevent_idle_sleep_supported" class="set-row">
            <div class="set-info">
              <b>播放或下载时防止休眠</b>
            </div>
            <button
              type="button"
              role="switch"
              class="switch"
              :aria-checked="policy.prevent_idle_sleep"
              @click="policy.prevent_idle_sleep = !policy.prevent_idle_sleep"
            ></button>
          </div>
        </div>
      </section>
    </div>

    <!-- 3. CACHE & CLEANUP -->
    <div v-if="activeTab === 'cache'" class="settings-pane">
      <section v-if="isDesktop && desktop?.configured" class="card">
        <div class="card-head">
          <h2>缓存目录</h2>
          <span class="tag" :class="desktop.custom_cache_dir ? 'blue' : ''">
            {{ desktop.custom_cache_dir ? '自定义' : '默认' }}
          </span>
        </div>
        <div class="set-list">
          <div class="set-row stack-mobile">
            <div class="cache-path-wrap">
              <code class="cache-path" :title="desktop.cache_dir">{{ desktop.cache_dir }}</code>
            </div>
            <div class="head-actions">
              <button type="button" class="btn sm" :disabled="applyingCacheDir" @click="openCacheDir">打开</button>
              <button type="button" class="btn sm" :disabled="pickingCacheDir || applyingCacheDir" @click="pickCacheDir">
                {{ pickingCacheDir ? '选择中…' : '更改目录' }}
              </button>
              <button
                v-if="desktop.custom_cache_dir"
                type="button"
                class="btn ghost sm"
                :disabled="applyingCacheDir"
                @click="requestDefaultCacheDir"
              >恢复默认</button>
            </div>
          </div>

          <div v-if="pendingCacheDir !== undefined" class="cache-confirm">
            <div class="cache-confirm-path">
              <span class="muted">{{ pendingCacheDir === null ? '恢复为默认目录' : '切换到新目录' }}</span>
              <code class="cache-path" :title="pendingCacheTarget">{{ pendingCacheTarget }}</code>
            </div>
            <label v-if="hasCachedBytes" class="cache-migrate-opt">
              <input v-model="migrateCache" type="checkbox" :disabled="applyingCacheDir">
              <span>同时迁移已有缓存</span>
            </label>
            <p v-if="hasCachedBytes && !migrateCache" class="muted">不迁移时，原有缓存文件会留在旧目录，新目录从空开始</p>
            <div class="head-actions">
              <button type="button" class="btn primary sm" :disabled="applyingCacheDir" @click="applyCacheDir">
                {{ applyingCacheDir ? (hasCachedBytes && migrateCache ? '迁移并重启中…' : '切换中…') : '应用并重启后台' }}
              </button>
              <button type="button" class="btn ghost sm" :disabled="applyingCacheDir" @click="pendingCacheDir = undefined">取消</button>
            </div>
          </div>
        </div>
      </section>

      <section v-if="!isDesktop && webConn" class="card">
        <div class="card-head">
          <h2>缓存目录</h2>
          <div class="head-actions">
            <span class="tag" :class="webConn.custom_cache_dir ? 'blue' : ''">
              {{ webConn.custom_cache_dir ? '自定义' : '默认' }}
            </span>
            <span class="tag">仅电脑端修改</span>
          </div>
        </div>
        <div class="set-list">
          <div class="set-row">
            <div class="cache-path-wrap">
              <code class="cache-path" :title="webConn.cache_dir">{{ webConn.cache_dir }}</code>
            </div>
          </div>
        </div>
      </section>

      <section v-if="policy" class="card">
        <div class="card-head"><h2>空间与自动清理</h2></div>
        <div class="set-list">
          <label class="set-row">
            <div class="set-info">
              <b>缓存上限（GiB）</b>
            </div>
            <input v-model.number="numbers.cache_limit_bytes" type="number" class="input-num" min="0.01" step="any" required>
          </label>

          <label class="set-row">
            <div class="set-info">
              <b>磁盘预留空间（MiB）</b>
            </div>
            <input v-model.number="numbers.reserved_disk_bytes" type="number" class="input-num" min="0" step="any" required>
          </label>

          <div v-if="policy.cleanup_previous_episodes !== undefined" class="set-row" :class="{ disabled: episodeCleanupDisabled }">
            <div class="set-info">
              <b>看下一集时清理之前各集</b>
              <small v-if="mode === 'incognito'">无痕模式下不可用</small>
            </div>
            <button
              type="button"
              role="switch"
              class="switch"
              :disabled="episodeCleanupDisabled"
              :aria-checked="policy.cleanup_previous_episodes"
              @click="policy.cleanup_previous_episodes = !policy.cleanup_previous_episodes"
            ></button>
          </div>

          <label class="set-row">
            <div class="set-info">
              <b>看完后保留（小时）</b>
              <small v-if="optionalRetention">留空则不定时清理</small>
            </div>
            <input
              v-model.number="retentionHours"
              type="number"
              class="input-num"
              min="0"
              max="8760"
              step="any"
              :required="!optionalRetention"
              :placeholder="optionalRetention ? '不限时' : undefined"
            >
          </label>
        </div>
      </section>
    </div>

    <!-- 4. DIAGNOSTICS & ADVANCED -->
    <div v-if="activeTab === 'diag'" class="settings-pane">
      <section v-if="snapshot" class="card">
        <div class="card-head">
          <h2>运行诊断</h2>
          <div class="head-actions">
            <button type="button" class="btn sm" :disabled="loadingRequests" @click="readProxyRequests">
              {{ loadingRequests ? '刷新中…' : '刷新请求' }}
            </button>
            <button v-if="isDesktop && desktop?.configured" id="service-logs" type="button" class="btn sm" @click="openLogs">
              打开日志目录
            </button>
          </div>
        </div>
        <div class="diag-stats num">
          <div><span class="muted">代理请求</span><strong>{{ compactCount(snapshot.stats.requests) }}</strong></div>
          <div><span class="muted">缓存命中</span><strong>{{ compactCount(snapshot.stats.cache_hits) }}</strong></div>
          <div><span class="muted">跨域跳转</span><strong>{{ compactCount(snapshot.stats.external_redirects) }}</strong></div>
        </div>
        <div v-if="!requests.length" class="empty-block muted">暂无最近代理请求</div>
        <div v-else class="table-scroll diag-scroll">
          <table class="data-table diag-table" aria-label="最近代理请求">
            <thead>
              <tr>
                <th scope="col">时间</th>
                <th scope="col">设备 IP</th>
                <th scope="col">路径</th>
                <th scope="col">响应</th>
                <th scope="col" class="col-end">抓取</th>
              </tr>
            </thead>
            <tbody id="proxy-requests">
              <tr v-for="item in requests" :key="item.id">
                <td class="num">
                  <time :datetime="new Date(item.timestamp_ms).toISOString()" :title="new Date(item.timestamp_ms).toLocaleString()">
                    {{ requestTime.format(item.timestamp_ms) }}
                  </time>
                </td>
                <td class="num muted">{{ item.client_ip ?? '—' }}</td>
                <td class="mono-cell" :title="item.path">{{ item.method }} {{ item.path }}</td>
                <td>
                  <span class="tag" :class="item.status && item.status < 400 ? 'green' : item.status ? 'red' : ''">
                    {{ item.status ?? (item.pending ? '等待中' : '已关闭') }}
                  </span>
                  <span v-if="item.total" class="muted num tag-gap">{{ size(item.total) }}</span>
                </td>
                <td class="col-end">
                  <div v-if="item.observation_id" class="row-actions">
                    <button
                      v-if="item.path.startsWith('/v/api/v1/media/range/')"
                      type="button"
                      class="btn sm"
                      title="最多读取 3 MiB"
                      :disabled="Boolean(capturingId)"
                      @click="capture(item, true)"
                    >缓存样本</button>
                    <button type="button" class="btn sm" :disabled="Boolean(capturingId)" @click="capture(item, false)">完整下载</button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>

      <details v-if="policy" class="card disclosure-card">
        <summary>高级内核参数（{{ advancedFields.length }} 项）</summary>
        <div class="set-list inner-list">
          <label v-for="[key, label, min, max, scale] in advancedFields" :key="key" class="set-row">
            <div class="set-info"><b>{{ label }}</b></div>
            <input v-model.number="numbers[key]" type="number" class="input-num" :min="min" :max="max" :step="scale ? 'any' : 1" required>
          </label>
        </div>
      </details>
    </div>

    <!-- Floating Unsaved Preferences Bar -->
    <Transition name="toast">
      <div v-if="policyChanged && activeTab !== 'conn'" class="unsaved-bar" role="region" aria-label="未保存的偏好设置">
        <span>偏好设置已修改</span>
        <div class="unsaved-actions">
          <button type="button" class="btn ghost sm" :disabled="savingPolicy" @click="revertPolicy">还原</button>
          <button type="button" class="btn primary sm" :disabled="savingPolicy" @click="savePolicy">
            {{ savingPolicy ? '保存中…' : '保存偏好' }}
          </button>
        </div>
      </div>
    </Transition>
  </section>
</template>
