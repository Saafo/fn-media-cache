<script setup lang="ts">
import { computed, reactive, ref, shallowRef, watch } from 'vue'
import { copyText, desktopCall, errorText, get, isDesktop, jobAction, post } from './api'
import type { DesktopStatus, Download, MediaItem, PlaybackReading, Routes, Session, Snapshot } from './api'
import { activeBadgeStates, canControlDownload, downloadSpeed, duration, jobTitle, mediaTitle, relativeTime, size } from './downloads'

const props = defineProps<{
  snapshot?: Snapshot
  desktop?: DesktopStatus
  visible: boolean
}>()
const emit = defineEmits<{
  refresh: []
  notice: [message: string, kind?: 'info' | 'success' | 'error']
  showTasks: []
  showLibrary: []
  showSettings: []
  serverSaved: [status: DesktopStatus]
}>()

const routes = shallowRef<Routes>()
const sessions = shallowRef<Session[]>([])
const probing = ref(false)
const savingSetup = ref(false)
const pickingSetupCache = ref(false)
const busyJobId = ref('')
let reading = false
let generation = 0

const setup = reactive({
  upstream: '',
  cache_dir: '',
  lan_access: true,
  admin_passcode: '',
})
const setupCacheDirDisplay = computed(() =>
  setup.cache_dir || props.desktop?.default_cache_dir || '',
)

const RING_CIRCUMFERENCE = 94.25
const rangePrefix = '/v/api/v1/media/range/'

const readings = computed(() => props.snapshot?.stats.playback ?? [])
const playback = computed(() => readings.value.slice(0, 5))
const hasReadCoverage = computed(() => playback.value.some(item => item.read_coverage))
const media = computed(() => props.snapshot?.automation.managed ?? [])
const downloads = computed(() => (props.snapshot?.downloads ?? []).filter(job => job.state !== 'removed'))

const recentTotals = computed(() => {
  const recent = props.snapshot?.stats.playback_recent_24h ?? props.snapshot?.stats.playback_totals
  if (recent) return { local: recent.local_bytes, origin: recent.upstream_bytes }
  return readings.value.reduce((acc, item) => {
    acc.local += item.local_bytes
    acc.origin += item.upstream_bytes
    return acc
  }, { local: 0, origin: 0 })
})

const bytesRead = computed(() => recentTotals.value.local + recentTotals.value.origin)
const localShare = computed(() => bytesRead.value ? 100 * recentTotals.value.local / bytesRead.value : 0)
const hitRingDash = computed(() => {
  if (!bytesRead.value) return `0 ${RING_CIRCUMFERENCE}`
  const filled = (Math.min(100, Math.max(0, localShare.value)) / 100) * RING_CIRCUMFERENCE
  return `${filled.toFixed(1)} ${RING_CIRCUMFERENCE}`
})

const activeJobs = computed(() => downloads.value.filter(job => activeBadgeStates.has(job.state)))
const activePreview = computed(() => activeJobs.value.slice(0, 3))
const currentSpeed = computed(() => downloadSpeed(downloads.value))
const completedCount = computed(() => downloads.value.filter(job => job.state === 'complete').length)

const taskBytes = computed(() => downloads.value.reduce((sum, job) => sum + job.downloaded, 0))
const cacheLimit = computed(() => props.snapshot?.automation.cache_limit_bytes ?? 0)
const quotaPercent = computed(() => {
  if (!cacheLimit.value) return 0
  return Math.min(100, Math.round(100 * taskBytes.value / cacheLimit.value))
})
const quotaRingDash = computed(() => {
  const filled = (quotaPercent.value / 100) * RING_CIRCUMFERENCE
  return `${filled.toFixed(1)} ${RING_CIRCUMFERENCE}`
})

const routeResults = computed(() => routes.value?.results ?? [])
const routeFailText: Record<string, string> = {
  unmeasured: '未测速',
  failed: '不可达',
  mismatch: '待验证',
}

const needsSetup = computed(() => isDesktop && Boolean(props.desktop && !props.desktop.configured))
const needsPlayerLogin = computed(() =>
  Boolean(props.snapshot) && !sessions.value.length && !playback.value.length && !downloads.value.length,
)

async function readAux() {
  if (reading || !props.visible || !props.snapshot) return
  reading = true
  const current = generation
  try {
    const [nextRoutes, nextSessions] = await Promise.all([get('/routes'), get('/sessions')])
    if (current !== generation) return
    routes.value = nextRoutes
    sessions.value = nextSessions
  } catch {
    // Main polling handles connectivity errors.
  } finally {
    reading = false
  }
}

watch(() => props.snapshot, value => {
  if (!value) {
    generation++
    routes.value = undefined
    sessions.value = []
  }
  void readAux()
})
watch(() => props.visible, readAux, { immediate: true })

function unambiguousTitle(items: MediaItem[]) {
  if (items.length && items.every(item => item.guid === items[0].guid)) {
    return mediaTitle(items.find(item => item.tv_title && item.episode_number) ?? items.find(item => item.episode_number) ?? items[0])
  }
  const names = [...new Set(items.map(mediaTitle).filter(Boolean))]
  return names.length === 1 ? names[0] : ''
}

function playbackTitle(reading: PlaybackReading) {
  const { path, download_id, item } = reading
  if (item && (item.kind !== 'Episode' || item.episode_number)) {
    const name = mediaTitle(item)
    if (name) return name
  }
  const attached = download_id ? media.value.filter(entry => entry.download_id === download_id) : []
  const direct = unambiguousTitle(attached.map(entry => entry.item))
  if (direct) return direct
  if (path.startsWith(rangePrefix)) {
    const guid = path.slice(rangePrefix.length)
    const matching = media.value.filter(entry => entry.media_guid === guid).map(entry => entry.item)
    return unambiguousTitle(matching) || (item ? mediaTitle(item) : '') || '未识别影片'
  }
  if (item && mediaTitle(item)) return mediaTitle(item)
  const basename = path.split('/').pop() || path
  let name = basename
  try { name = decodeURIComponent(basename) } catch { /* Keep raw filename. */ }
  const episode = /^(.+?)[ ._-]+s(\d{1,3})[ ._-]*e(\d{1,4})(?=[ ._-]|$)/i.exec(name)
  return episode ? `${episode[1].replace(/[._]+/g, ' ')} S${episode[2].padStart(2, '0')}E${episode[3].padStart(2, '0')}` : name
}

function taskLabel(job: Download) {
  return jobTitle(job, media.value.filter(entry => entry.download_id === job.id))
}

function routeHost(origin: string) {
  return origin.replace(/^https?:\/\//, '')
}

async function copyAddr(text: string, label: string) {
  const ok = await copyText(text)
  emit('notice', ok ? `已复制${label}` : '复制失败，请手动复制', ok ? 'success' : 'error')
}

async function probe() {
  if (probing.value) return
  probing.value = true
  try {
    await post('/routes/probe', {})
    emit('notice', '测速完成', 'success')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    probing.value = false
    void readAux()
  }
}

async function toggleJob(job: Download) {
  if (busyJobId.value) return
  const cmd = canControlDownload(job.state, 'pause') ? 'pause' : canControlDownload(job.state, 'resume') ? 'resume' : null
  if (!cmd) return
  busyJobId.value = job.id
  try {
    await jobAction(job, cmd)
    emit('refresh')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    busyJobId.value = ''
  }
}

async function pickSetupCacheDir() {
  if (pickingSetupCache.value || savingSetup.value) return
  pickingSetupCache.value = true
  try {
    const chosen = await desktopCall('pick_cache_dir', undefined)
    if (!chosen) return
    setup.cache_dir = chosen === props.desktop?.default_cache_dir ? '' : chosen
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    pickingSetupCache.value = false
  }
}

async function saveQuickSetup() {
  if (!props.desktop || savingSetup.value) return
  const upstream = setup.upstream.trim().replace(/\/+$/, '')
  if (!upstream) return
  const passcode = setup.admin_passcode.trim()
  if (passcode && (passcode.length < 4 || passcode.length > 6)) {
    emit('notice', '访问密码需要 4 到 6 位', 'error')
    return
  }
  savingSetup.value = true
  try {
    const status = await desktopCall('save_server', {
      settings: {
        ...props.desktop.settings,
        upstream,
        ...(setup.cache_dir ? { cache_dir: setup.cache_dir } : {}),
        lan_access: setup.lan_access,
        admin_passcode: passcode,
      },
    })
    emit('serverSaved', status)
    emit('notice', '配置已保存并启动后台', 'success')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    savingSetup.value = false
  }
}
</script>

<template>
  <section data-view="overview">
    <!-- Cold Start Step 1: Unconfigured Desktop -->
    <template v-if="needsSetup">
      <header class="page-head">
        <h1 tabindex="-1">开始使用</h1>
      </header>
      <form class="card setup-card" @submit.prevent="saveQuickSetup">
        <div class="setup-head">
          <h2>连接飞牛影视</h2>
        </div>
        <div class="set-list">
          <label class="set-row stack-mobile">
            <div class="set-info"><b>服务器地址</b></div>
            <input v-model="setup.upstream" type="url" class="input-wide" placeholder="http://192.168.1.10:5666" required>
          </label>
          <div class="set-row stack-mobile">
            <div class="set-info">
              <b>缓存目录</b>
              <code class="cache-path setup-cache-path" :title="setupCacheDirDisplay">{{ setupCacheDirDisplay }}</code>
            </div>
            <div class="head-actions">
              <button type="button" class="btn sm" :disabled="pickingSetupCache || savingSetup" @click="pickSetupCacheDir">
                {{ pickingSetupCache ? '选择中…' : '更改' }}
              </button>
              <button
                v-if="setup.cache_dir"
                type="button"
                class="btn ghost sm"
                :disabled="savingSetup"
                @click="setup.cache_dir = ''"
              >恢复默认</button>
            </div>
          </div>
          <div class="set-row">
            <div class="set-info">
              <b>允许局域网设备连接</b>
              <small>电视、手机播放器和手机浏览器可连接本机</small>
            </div>
            <button
              type="button"
              role="switch"
              class="switch"
              :aria-checked="setup.lan_access"
              @click="setup.lan_access = !setup.lan_access"
            ></button>
          </div>
          <label v-if="setup.lan_access" class="set-row set-sub stack-mobile">
            <div class="set-info">
              <b>手机管理密码（4–6 位）</b>
              <small>留空会自动生成 4 位随机密码</small>
            </div>
            <input
              v-model="setup.admin_passcode"
              type="text"
              maxlength="6"
              class="input-short"
              placeholder="留空自动生成"
              autocomplete="off"
            >
          </label>
        </div>
        <div class="setup-actions">
          <button class="btn primary" :disabled="savingSetup">
            {{ savingSetup ? '启动中…' : '保存并启动' }}
          </button>
        </div>
      </form>
    </template>

    <!-- Main Running Overview -->
    <template v-else-if="snapshot">
      <header class="page-head">
        <h1 tabindex="-1">首页</h1>
      </header>

      <!-- Step 2 Onboarding Card when no player has logged in yet -->
      <section v-if="needsPlayerLogin && isDesktop && desktop" class="card onboard-card">
        <div class="onboard-head">
          <span class="step-badge">连接播放器</span>
          <h2>在飞牛播放器里填入下方代理地址并登录一次</h2>
        </div>
        <div class="endpoint-grid">
          <div class="endpoint-item">
            <div class="endpoint-top">
              <strong>播放器代理</strong>
              <span class="tag blue">{{ desktop.settings.lan_access ? '局域网' : '仅本机' }}</span>
            </div>
            <p class="muted">填进电视、手机或电脑播放器服务器地址</p>
            <div class="copy-bar">
              <code>{{ desktop.proxy_address }}</code>
              <button type="button" class="btn sm primary" @click="copyAddr(desktop.proxy_address, '播放器代理地址')">复制</button>
            </div>
          </div>
          <div v-if="desktop.settings.lan_access" class="endpoint-item">
            <div class="endpoint-top">
              <strong>手机管理页</strong>
              <span v-if="desktop.settings.admin_passcode" class="tag green mono">密码 {{ desktop.settings.admin_passcode }}</span>
            </div>
            <p class="muted">手机浏览器打开远程选片与管理缓存</p>
            <div class="copy-bar">
              <code>{{ desktop.admin_address }}</code>
              <button type="button" class="btn sm" @click="copyAddr(desktop.admin_address, '手机管理页地址')">复制</button>
            </div>
          </div>
        </div>
      </section>

      <!-- Layer 1: All Routes Pure Speed Chips (Zero Fake Bars) -->
      <div v-if="routeResults.length" class="routes-bar" aria-label="服务器线路速度">
        <span class="routes-label">线路</span>
        <div class="route-chips">
          <span
            v-for="route in routeResults"
            :key="route.origin"
            class="route-chip"
            :class="{
              best: route.origin === routes?.selected && route.status !== 'failed',
              fail: route.status === 'failed',
            }"
            :title="route.error || route.origin"
          >
            <code>{{ routeHost(route.origin) }}</code>
            <template v-if="route.mib_per_second != null">
              <strong class="num">{{ route.mib_per_second.toFixed(1) }} MiB/s</strong>
              <span v-if="route.elapsed_ms != null" class="muted num">{{ route.elapsed_ms }} ms</span>
            </template>
            <span v-else class="route-state">{{ routeFailText[route.status] ?? '可用' }}</span>
          </span>
        </div>
        <button
          id="probe-routes"
          type="button"
          class="btn sm routes-probe-btn"
          :disabled="probing || routes?.measuring"
          @click="probe"
        >{{ probing || routes?.measuring ? '测速中…' : '测速' }}</button>
      </div>

      <!-- Layer 2: Responsive Fused A (Wide: Left Flows / Right Dual Rings) ↔ Fused B (Medium: Top Dual Rings / Bottom Full-Width Flows) -->
      <div class="home-grid">
        <!-- Dual Semantic Ring Cards -->
        <div class="home-rings">
          <section class="card ring-card">
            <div class="ring">
              <svg viewBox="0 0 36 36" aria-hidden="true">
                <circle cx="18" cy="18" r="15" fill="none" stroke="var(--track)" stroke-width="3.2" />
                <circle
                  v-if="bytesRead"
                  cx="18"
                  cy="18"
                  r="15"
                  fill="none"
                  stroke="var(--green)"
                  stroke-width="3.2"
                  :stroke-dasharray="hitRingDash"
                  stroke-linecap="round"
                />
              </svg>
              <span class="ring-val">{{ bytesRead ? `${Math.round(localShare)}%` : '—' }}</span>
            </div>
            <div class="ring-body">
              <div class="ring-title-row">
                <strong>本地命中</strong>
                <span class="muted">近 24h</span>
              </div>
              <div v-if="bytesRead" class="ring-nums num">
                <span>本地 {{ size(recentTotals.local) }}</span>
                <span>回源 {{ size(recentTotals.origin) }}</span>
              </div>
              <span v-else class="muted ring-empty">暂无播放读取</span>
            </div>
          </section>

          <section class="card ring-card-wrap">
            <div class="ring-card">
              <div class="ring">
                <svg viewBox="0 0 36 36" aria-hidden="true">
                  <circle cx="18" cy="18" r="15" fill="none" stroke="var(--track)" stroke-width="3.2" />
                  <circle
                    v-if="quotaPercent > 0"
                    cx="18"
                    cy="18"
                    r="15"
                    fill="none"
                    :stroke="cacheLimit && taskBytes >= cacheLimit ? 'var(--danger)' : 'var(--accent)'"
                    stroke-width="3.2"
                    :stroke-dasharray="quotaRingDash"
                    stroke-linecap="round"
                  />
                </svg>
                <span class="ring-val">{{ cacheLimit ? `${quotaPercent}%` : '—' }}</span>
              </div>
              <div class="ring-body">
                <div class="ring-title-row">
                  <strong>缓存空间</strong>
                  <button type="button" class="link-btn" @click="emit('showTasks')">管理 ›</button>
                </div>
                <div class="ring-nums num">
                  <span>已用 {{ size(taskBytes) }}</span>
                  <span v-if="cacheLimit">上限 {{ size(cacheLimit) }}</span>
                </div>
              </div>
            </div>
          </section>
        </div>

        <!-- Live Flows: Playback + Single Download Queue -->
        <div class="home-flows">
          <section class="card">
            <div class="card-head">
              <h2>最近播放</h2>
              <div v-if="hasReadCoverage" class="head-legend">
                <span><i class="swatch chart-cached" aria-hidden="true"></i>本地</span>
                <span><i class="swatch chart-active" aria-hidden="true"></i>回源</span>
              </div>
            </div>
            <div v-if="!playback.length" class="empty-block">
              <span class="muted">暂无播放记录</span>
            </div>
            <div v-else class="stack-list">
              <div v-for="item in playback" :key="item.id || item.path" class="playback-row">
                <div class="playback-top">
                  <div class="playback-name">
                    <strong class="ellipsis" :title="item.path">{{ playbackTitle(item) }}</strong>
                    <span v-if="item.active_requests" class="tag blue">正在播放</span>
                    <span v-else class="muted">{{ relativeTime(item.last_seen_ms) }}</span>
                  </div>
                  <div class="playback-nums num">
                    <span class="text-green">{{ size(item.local_bytes) }}</span>
                    <span class="muted">{{ size(item.upstream_bytes) }}</span>
                  </div>
                </div>
                <div
                  v-if="item.read_coverage"
                  class="data-strip playback-coverage"
                  role="img"
                  aria-label="播放读取分布"
                >
                  <span
                    v-for="(run, index) in item.read_coverage.match(/0+|1+|2+/g)"
                    :key="index"
                    :class="run[0] === '1' ? 'chart-cached' : run[0] === '2' ? 'chart-active' : 'chart-unread'"
                    :style="{ flexGrow: run.length }"
                  ></span>
                </div>
              </div>
            </div>
          </section>

          <section class="card">
            <template v-if="activePreview.length">
              <div class="card-head">
                <div class="head-meta">
                  <h2>下载队列</h2>
                  <span v-if="currentSpeed" class="tag blue num">{{ size(currentSpeed) }}/s</span>
                </div>
                <button type="button" class="btn ghost sm" @click="emit('showTasks')">全部 ›</button>
              </div>
              <div class="stack-list">
                <div v-for="job in activePreview" :key="job.id" class="mini-job">
                  <div class="mini-job-top">
                    <strong class="ellipsis">{{ taskLabel(job) }}</strong>
                    <div class="mini-job-end">
                      <span v-if="job.total" class="muted num">{{ size(job.downloaded) }} / {{ size(job.total) }}</span>
                      <span v-if="job.eta_seconds" class="muted num">{{ duration(job.eta_seconds) }}</span>
                      <button
                        v-if="canControlDownload(job.state, 'pause') || canControlDownload(job.state, 'resume')"
                        type="button"
                        class="btn sm"
                        :disabled="busyJobId === job.id"
                        @click="toggleJob(job)"
                      >{{ canControlDownload(job.state, 'pause') ? '暂停' : '继续' }}</button>
                    </div>
                  </div>
                  <div v-if="job.total" class="data-strip thin" aria-hidden="true">
                    <span class="chart-active" :style="{ flexGrow: Math.min(job.downloaded, job.total) }"></span>
                    <span :style="{ flexGrow: Math.max(0, job.total - job.downloaded) }"></span>
                  </div>
                </div>
              </div>
            </template>
            <div v-else class="empty-block inline-empty">
              <div class="idle-dl">
                <strong>下载队列空闲</strong>
                <span v-if="completedCount" class="muted">已缓存 {{ completedCount }} 项</span>
              </div>
              <div class="head-actions">
                <button v-if="completedCount" type="button" class="btn ghost sm" @click="emit('showTasks')">查看缓存</button>
                <button type="button" class="btn sm" @click="emit('showLibrary')">去选片</button>
              </div>
            </div>
          </section>
        </div>
      </div>
    </template>
  </section>
</template>
