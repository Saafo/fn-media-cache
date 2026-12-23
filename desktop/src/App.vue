<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, shallowRef } from 'vue'
import {
  ApiError, copyText, desktopCall, errorText, fetchHealth, get,
  hasOverlayTitlebar, isDesktop, loadStoredToken, storeToken, webLogin, webTicketLogin,
} from './api'
import type { DesktopStatus, HealthInfo, Snapshot } from './api'
import { activeBadgeStates } from './downloads'
import { showToast } from './toast'
import DownloadsView from './DownloadsView.vue'
import LibraryView from './LibraryView.vue'
import OverviewView from './OverviewView.vue'
import QrPopover from './QrPopover.vue'
import SettingsView from './SettingsView.vue'
import ToastHost from './ToastHost.vue'

const pages = [
  ['overview', '首页', '首页'],
  ['library', '媒体库', '媒体库'],
  ['tasks', '下载与缓存', '下载'],
  ['settings', '设置', '设置'],
] as const
type Page = typeof pages[number][0]

const page = ref<Page>('overview')
const passcodeInput = ref('')
const showLoginPasscode = ref(false)
const useTokenLogin = ref(false)
const loggingIn = ref(false)
const loginError = ref('')
const restarting = ref(false)
const main = ref<HTMLElement>()
const snapshot = shallowRef<Snapshot>()
const desktop = shallowRef<DesktopStatus>()
const health = shallowRef<HealthInfo | null>(null)
const authenticated = ref(isDesktop)
let polling = false
let refreshPending = false
let pollingDesktop = false
let generation = 0
let pollTimer = 0
let desktopTimer = 0

const activeDownloadCount = computed(() =>
  (snapshot.value?.downloads ?? []).filter(job => activeBadgeStates.has(job.state)).length,
)

const serviceRunning = computed(() =>
  isDesktop ? Boolean(desktop.value?.running) : Boolean(snapshot.value),
)

const serviceLabel = computed(() => {
  if (!isDesktop) return snapshot.value ? '已连接' : '连接中'
  if (!desktop.value) return '后台不可用'
  if (desktop.value.running) return '代理运行中'
  return desktop.value.configured ? '后台已停止' : '待配置'
})

const currentTitle = computed(() => pages.find(([key]) => key === page.value)?.[1] ?? 'FN Media Cache')
const outage = computed(() => snapshot.value?.stats.upstream_outage)
const stripScheme = (value: string) => value.replace(/^https?:\/\//, '')

function notify(text = '', kind: 'info' | 'success' | 'error' = 'info') {
  if (!text) return
  showToast(text, kind)
}

async function copyAddress(url: string, label: string) {
  const ok = await copyText(url)
  showToast(ok ? `已复制${label}` : '复制失败，请手动选中复制', ok ? 'success' : 'error')
}

async function choose(next: Page) {
  if (next === page.value) return
  page.value = next
  await nextTick()
  if (next !== page.value) return
  const view = main.value?.querySelector<HTMLElement>(`[data-view="${next}"]`)
  view?.scrollTo(0, 0)
  view?.querySelector('h1')?.focus({ preventScroll: true })
}

function invalidate() {
  generation++
  snapshot.value = undefined
}

async function refresh(afterAction = false) {
  if (isDesktop ? !desktop.value?.running : !authenticated.value) return
  if (polling) {
    if (afterAction) refreshPending = true
    return
  }
  polling = true
  const current = generation
  try {
    const [stats, downloads, automation] = await Promise.all([get('/stats'), get('/downloads'), get('/automation')])
    if (current !== generation) return
    snapshot.value = { stats, downloads, automation }
    loginError.value = ''
  } catch (error) {
    if (current !== generation) return
    if (!isDesktop && error instanceof ApiError && error.status === 401) {
      authenticated.value = false
      storeToken('')
      invalidate()
      loginError.value = '登录已失效，请重新验证'
    } else if (afterAction) {
      showToast(errorText(error), 'error')
    }
  } finally {
    polling = false
    const refreshAgain = current !== generation || refreshPending
    refreshPending = false
    if (refreshAgain) void refresh()
  }
}

async function connect() {
  const value = passcodeInput.value.trim()
  if (!value || loggingIn.value) return
  loggingIn.value = true
  loginError.value = ''
  try {
    const sessionToken = await webLogin(value)
    passcodeInput.value = ''
    storeToken(sessionToken)
    authenticated.value = true
    invalidate()
    await refresh()
    showToast('已登录管理页', 'success')
  } catch (error) {
    loginError.value = errorText(error)
  } finally {
    loggingIn.value = false
  }
}

function logout() {
  authenticated.value = false
  storeToken('')
  invalidate()
  passcodeInput.value = ''
  loginError.value = ''
  showToast('已退出登录')
}

function applyDesktop(status: DesktopStatus | undefined, restarted = false) {
  if (Boolean(desktop.value?.running) !== Boolean(status?.running) || restarted) invalidate()
  desktop.value = status
  if (status?.running) void refresh()
}

async function updateDesktop() {
  if (pollingDesktop) return
  pollingDesktop = true
  const current = generation
  try {
    const status = await desktopCall('service_status', undefined)
    if (current === generation) applyDesktop(status)
  } catch {
    if (current === generation) applyDesktop(undefined)
  } finally {
    pollingDesktop = false
  }
}

async function retryService() {
  if (!desktop.value || restarting.value) return
  restarting.value = true
  try {
    const status = await desktopCall('save_server', { settings: desktop.value.settings })
    applyDesktop(status, true)
    showToast('后台已启动', 'success')
  } catch (error) {
    showToast(errorText(error), 'error')
  } finally {
    restarting.value = false
  }
}

async function openLogs() {
  try {
    await desktopCall('open_logs', undefined)
  } catch (error) {
    showToast(errorText(error), 'error')
  }
}

async function consumeQrHash(): Promise<boolean> {
  const hashMatch = window.location.hash.match(/^#qr=([0-9a-fA-F]{24})$/)
  if (!hashMatch) return false
  // Strip the single-use ticket from the address bar and history immediately.
  window.history.replaceState(null, '', window.location.pathname + window.location.search)
  loggingIn.value = true
  loginError.value = ''
  try {
    const sessionToken = await webTicketLogin(hashMatch[1])
    storeToken(sessionToken)
    authenticated.value = true
    invalidate()
    await refresh()
    showToast('扫码登录成功', 'success')
    return true
  } catch (error) {
    loginError.value = errorText(error)
    return false
  } finally {
    loggingIn.value = false
  }
}

function onHashChange() {
  if (!isDesktop) void consumeQrHash()
}

onMounted(async () => {
  pollTimer = window.setInterval(refresh, 1500)
  if (isDesktop) {
    void updateDesktop()
    desktopTimer = window.setInterval(updateDesktop, 3000)
    return
  }
  window.addEventListener('hashchange', onHashChange)
  health.value = await fetchHealth()
  if (health.value && health.value.passcode_enabled === false) {
    useTokenLogin.value = true
  }
  if (await consumeQrHash()) return
  const saved = loadStoredToken()
  if (saved) {
    authenticated.value = true
    void refresh()
  }
})

onUnmounted(() => {
  window.clearInterval(pollTimer)
  window.clearInterval(desktopTimer)
  window.removeEventListener('hashchange', onHashChange)
})
</script>

<template>
  <!-- Standalone Web / Mobile Login -->
  <div v-if="!isDesktop && !authenticated" class="login-screen">
    <form class="login-card" @submit.prevent="connect">
      <div class="login-brand">
        <svg class="brand-mark" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <rect width="24" height="24" rx="6" fill="var(--brand-bg)" />
          <path d="M12 4.5a7.5 7.5 0 1 0 7.2 9.6" stroke="var(--accent)" stroke-width="2.2" stroke-linecap="round" />
          <path d="M15.4 5.3a7.5 7.5 0 0 1 3.7 4.4" stroke="var(--brand-amber)" stroke-width="2.2" stroke-linecap="round" />
          <polygon points="10.2,8.8 15.8,12 10.2,15.2" fill="var(--accent)" />
        </svg>
        <div>
          <h1>FN Media Cache</h1>
          <p class="muted">{{ useTokenLogin ? '请粘贴服务端令牌' : '输入电脑端显示的访问密码' }}</p>
        </div>
      </div>

      <label class="field">
        <span>{{ useTokenLogin ? '服务端令牌' : '访问密码' }}</span>
        <div class="login-input-wrap">
          <input
            id="token"
            v-model="passcodeInput"
            :type="showLoginPasscode ? 'text' : 'password'"
            :maxlength="useTokenLogin ? 256 : 6"
            :placeholder="useTokenLogin ? 'data/admin-token' : '4–6 位密码'"
            autocomplete="current-password"
            autocapitalize="off"
            autocorrect="off"
            spellcheck="false"
            required
          >
          <button type="button" class="input-inline-btn" @click="showLoginPasscode = !showLoginPasscode">
            {{ showLoginPasscode ? '隐藏' : '显示' }}
          </button>
        </div>
      </label>

      <p v-if="loginError" class="inline-error" role="alert">{{ loginError }}</p>

      <button class="btn primary full" :disabled="loggingIn">
        {{ loggingIn ? '验证中…' : '登录' }}
      </button>
    </form>
    <ToastHost />
  </div>

  <!-- Main Application Shell -->
  <div v-else class="shell" :class="{ 'overlay-titlebar': hasOverlayTitlebar }">
    <div v-if="hasOverlayTitlebar" class="window-drag-region" data-tauri-drag-region aria-hidden="true"></div>

    <!-- Mobile Top Bar -->
    <header class="mobile-bar" :data-tauri-drag-region="hasOverlayTitlebar ? '' : undefined">
      <div class="mobile-brand">
        <svg class="brand-mark sm" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <rect width="24" height="24" rx="6" fill="var(--brand-bg)" />
          <path d="M12 4.5a7.5 7.5 0 1 0 7.2 9.6" stroke="var(--accent)" stroke-width="2.2" stroke-linecap="round" />
          <path d="M15.4 5.3a7.5 7.5 0 0 1 3.7 4.4" stroke="var(--brand-amber)" stroke-width="2.2" stroke-linecap="round" />
          <polygon points="10.2,8.8 15.8,12 10.2,15.2" fill="var(--accent)" />
        </svg>
        <strong>{{ currentTitle }}</strong>
      </div>
      <div class="mobile-bar-end">
        <span class="status-chip" :data-running="serviceRunning">
          <i class="status-dot" aria-hidden="true"></i>{{ serviceLabel }}
        </span>
        <button v-if="!isDesktop" type="button" class="btn ghost sm" @click="logout">退出</button>
      </div>
    </header>

    <!-- Desktop Sidebar -->
    <aside class="sidebar">
      <div class="brand">
        <svg class="brand-mark" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <rect width="24" height="24" rx="6" fill="var(--brand-bg)" />
          <path d="M12 4.5a7.5 7.5 0 1 0 7.2 9.6" stroke="var(--accent)" stroke-width="2.2" stroke-linecap="round" />
          <path d="M15.4 5.3a7.5 7.5 0 0 1 3.7 4.4" stroke="var(--brand-amber)" stroke-width="2.2" stroke-linecap="round" />
          <polygon points="10.2,8.8 15.8,12 10.2,15.2" fill="var(--accent)" />
        </svg>
        <span>FN Media Cache</span>
      </div>

      <nav class="side-nav" aria-label="主导航">
        <button
          v-for="[key, label] in pages"
          :key="key"
          type="button"
          :aria-current="page === key ? 'page' : undefined"
          @click="choose(key)"
        >
          <svg v-if="key === 'overview'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true">
            <path d="M3 10.5 12 3l9 7.5" /><path d="M5 9.5V20h14V9.5" />
          </svg>
          <svg v-else-if="key === 'library'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true">
            <rect x="3" y="4" width="18" height="16" rx="2" /><path d="M7 4v16M17 4v16M3 12h18" />
          </svg>
          <svg v-else-if="key === 'tasks'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true">
            <path d="M12 3v12m0 0 4-4m-4 4-4-4" /><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2" />
          </svg>
          <svg v-else viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true">
            <circle cx="12" cy="12" r="3" />
            <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
          </svg>
          <span>{{ label }}</span>
          <span v-if="key === 'tasks' && activeDownloadCount" class="nav-count">{{ activeDownloadCount }}</span>
        </button>
      </nav>

      <div class="service-card">
        <div class="service-head">
          <i class="status-dot" :data-running="serviceRunning" aria-hidden="true"></i>
          <strong id="service-state" :data-running="serviceRunning">{{ serviceLabel }}</strong>
          <button v-if="!isDesktop" type="button" class="link-btn logout-inline" @click="logout">退出</button>
        </div>
        <template v-if="isDesktop && desktop?.running">
          <button
            v-if="desktop.proxy_address"
            type="button"
            class="addr-pill"
            title="填进飞牛播放器或电视端服务器地址，点击复制"
            @click="copyAddress(desktop.proxy_address, '播放器代理地址')"
          >
            <span class="addr-top"><span class="addr-label">播放器代理</span></span>
            <code>{{ stripScheme(desktop.proxy_address) }}</code>
          </button>
          <QrPopover
            v-if="desktop.settings.lan_access && desktop.admin_address"
            :value="desktop.admin_address"
            :passcode="desktop.settings.admin_passcode"
            placement="right"
          >
            <button
              type="button"
              class="addr-pill addr-pill-qr"
              @click="copyAddress(desktop.admin_address, '手机管理页地址')"
            >
              <span class="addr-top">
                <span class="addr-label">手机管理页</span>
                <span class="addr-top-end">
                  <span v-if="desktop.settings.admin_passcode" class="pin-badge">密码 {{ desktop.settings.admin_passcode }}</span>
                  <svg class="addr-qr-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
                    <rect x="3" y="3" width="7" height="7" rx="1.2" />
                    <rect x="14" y="3" width="7" height="7" rx="1.2" />
                    <rect x="3" y="14" width="7" height="7" rx="1.2" />
                    <path d="M14 14h3v3h-3zM20 14v3M14 20h7" />
                  </svg>
                </span>
              </span>
              <code>{{ stripScheme(desktop.admin_address) }}</code>
            </button>
          </QrPopover>
        </template>
      </div>
    </aside>

    <!-- Main View Container -->
    <main ref="main" class="main-area">
      <!-- Persistent Global Banners -->
      <div v-if="isDesktop && desktop && desktop.configured && !desktop.running" class="banner banner-error" role="alert">
        <div class="banner-body">
          <strong>后台服务已停止</strong>
          <span>{{ desktop.last_error?.replace(/。$/, '') || '请检查地址、端口占用或查看运行日志' }}</span>
        </div>
        <div class="banner-actions">
          <button type="button" class="btn sm primary" :disabled="restarting" @click="retryService">
            {{ restarting ? '启动中…' : '重试启动' }}
          </button>
          <button type="button" class="btn sm" @click="openLogs">打开日志</button>
          <button type="button" class="btn sm ghost" @click="choose('settings')">检查设置</button>
        </div>
      </div>

      <div v-if="outage" class="banner banner-warn" role="status">
        <div class="banner-body">
          <strong>主线路暂时不可用</strong>
          <span>{{ outage.active ? `已切换到 ${outage.active}，恢复后会自动切回` : '所有线路连接失败，请检查服务器和网络' }}</span>
        </div>
      </div>

      <OverviewView
        class="view-scroll"
        v-show="page === 'overview'"
        :visible="page === 'overview'"
        :snapshot="snapshot"
        :desktop="desktop"
        @refresh="refresh(true)"
        @notice="notify"
        @show-tasks="choose('tasks')"
        @show-library="choose('library')"
        @show-settings="choose('settings')"
        @server-saved="applyDesktop($event, true)"
      />

      <LibraryView
        v-if="snapshot"
        v-show="page === 'library'"
        :visible="page === 'library'"
        :snapshot="snapshot"
        :desktop="desktop"
        @refresh="refresh(true)"
        @notice="notify"
        @show-settings="choose('settings')"
      />
      <section v-if="!snapshot && page === 'library'" data-view="library" class="view-scroll">
        <header class="page-head"><h1 tabindex="-1">媒体库</h1></header>
        <div class="card empty-card">
          <strong>{{ isDesktop && desktop && !desktop.configured ? '请先配置飞牛服务器' : '等待连接后台' }}</strong>
          <p class="muted">{{ isDesktop && desktop && !desktop.configured ? '在首页或设置中填写飞牛地址后即可浏览片库' : '后台启动后会自动加载媒体库' }}</p>
          <button v-if="isDesktop && desktop && !desktop.configured" type="button" class="btn primary" @click="choose('overview')">前往配置</button>
        </div>
      </section>

      <DownloadsView
        v-show="page === 'tasks'"
        :visible="page === 'tasks'"
        :snapshot="snapshot"
        @refresh="refresh(true)"
        @notice="notify"
        @show-library="choose('library')"
      />

      <SettingsView
        class="view-scroll"
        v-show="page === 'settings'"
        :visible="page === 'settings'"
        :desktop="desktop"
        :snapshot="snapshot"
        @refresh="refresh(true)"
        @notice="notify"
        @server-saved="applyDesktop($event, true)"
      />
    </main>

    <!-- Mobile Bottom Tab Bar -->
    <nav class="mobile-tabs" aria-label="主导航">
      <button
        v-for="[key, , shortLabel] in pages"
        :key="key"
        type="button"
        :aria-current="page === key ? 'page' : undefined"
        @click="choose(key)"
      >
        <span class="tab-icon-wrap">
          <svg v-if="key === 'overview'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
            <path d="M3 10.5 12 3l9 7.5" /><path d="M5 9.5V20h14V9.5" />
          </svg>
          <svg v-else-if="key === 'library'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
            <rect x="3" y="4" width="18" height="16" rx="2" /><path d="M7 4v16M17 4v16M3 12h18" />
          </svg>
          <svg v-else-if="key === 'tasks'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
            <path d="M12 3v12m0 0 4-4m-4 4-4-4" /><path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2" />
          </svg>
          <svg v-else viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
            <circle cx="12" cy="12" r="3" />
            <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
          </svg>
          <span v-if="key === 'tasks' && activeDownloadCount" class="tab-badge">{{ activeDownloadCount }}</span>
        </span>
        <span>{{ shortLabel }}</span>
      </button>
    </nav>

    <ToastHost />
  </div>
</template>
