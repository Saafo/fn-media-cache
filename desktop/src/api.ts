export type JobState =
  | 'queued' | 'downloading' | 'complete' | 'paused' | 'failed'
  | 'waiting_space' | 'waiting_login' | 'retry_wait' | 'deleting' | 'removed' | 'cancelled'

export interface Download {
  id: string
  path: string
  state: JobState
  downloaded: number
  total: number | null
  bytes_per_second: number
  eta_seconds: number | null
  retry_at: number | null
  waiting_reason: 'playback' | null
  error: string | null
}

export interface MediaItem {
  guid: string
  title: string
  kind: string
  parent_guid?: string
  tv_title?: string
  season_number: number
  episode_number: number
  watched?: boolean | null
}

export interface ManagedMedia {
  download_id: string
  session_id: string
  item: MediaItem
  media_guid?: string
  keep: boolean
  completed_at: number | null
}

export interface Policy {
  auto_prefetch: boolean
  incognito: boolean
  local_history: boolean
  prefetch_count: number
  prefetch_after_seconds?: number
  bytes_per_second: number
  pause_during_playback: boolean
  prevent_idle_sleep: boolean
  cleanup_enabled: boolean
  cleanup_previous_episodes?: boolean
  retention_seconds: number | null
  playback_cooldown_seconds: number
  reserved_disk_bytes: number
  cache_limit_bytes: number | null
  scheduler_interval_seconds: number
  route_result_ttl_seconds: number
  route_timeout_seconds: number
  route_sample_bytes: number
  retry_max_attempts: number
  retry_base_seconds: number
  retry_max_seconds: number
  session_check_seconds: number
  resume_detection_seconds: number
}

export interface Automation {
  policy: Policy
  managed: ManagedMedia[]
  playing: boolean
  downloads_yielding?: boolean
  prevent_idle_sleep_supported?: boolean
  cross_season_cleanup_supported?: boolean
  optional_retention_supported?: boolean
  playback_range_cache_supported?: boolean
  cache_limit_bytes: number
}

export interface PlaybackReading {
  id: string
  download_id: string | null
  path: string
  item?: MediaItem
  active_requests: number
  local_bytes: number
  upstream_bytes: number
  last_seen_ms?: number
  read_coverage?: string
}

export interface Stats {
  upstream_outage?: { primary: string; active: string | null } | null
  requests: number
  cache_hits: number
  cache_bytes: number
  origin_bytes: number
  external_redirects: number
  playback_totals?: { local_bytes: number; upstream_bytes: number }
  playback_recent_24h?: { local_bytes: number; upstream_bytes: number }
  playback: PlaybackReading[]
}

export interface Snapshot {
  stats: Stats
  downloads: Download[]
  automation: Automation
}

export interface Routes {
  measuring: boolean
  selected: string | null
  measured_at_ms: number | null
  results: {
    origin: string
    status: 'unmeasured' | 'ready' | 'failed' | 'mismatch'
    mib_per_second: number | null
    elapsed_ms: number | null
    error: string | null
  }[]
}

export interface ProxyRequest {
  id: number
  timestamp_ms: number
  method: string
  client_ip?: string
  path: string
  status: number | null
  total: number | null
  observation_id: string | null
  pending: boolean
}

export interface Session {
  id: string
  origin: string
  status: string
}

export interface CatalogPage {
  items: MediaItem[]
  has_more: boolean
}

export interface ServerSettings {
  upstream: string
  upstream_alternates: string[]
  proxy_port: number
  admin_port: number
  lan_access: boolean
  admin_passcode: string
  cache_dir?: string
  log_max_megabytes: number
  log_keep_files: number
}

export interface DesktopStatus {
  configured: boolean
  running: boolean
  settings: ServerSettings
  lan_ip: string | null
  proxy_address: string
  admin_address: string
  local_proxy_address: string
  local_admin_address: string
  cache_dir: string
  default_cache_dir: string
  custom_cache_dir: boolean
  last_error: string | null
}

export interface ConnectionInfo {
  upstream: string
  upstream_alternates: string[]
  proxy_port: number
  admin_port: number
  lan_access: boolean
  admin_passcode: string
  cache_dir: string
  custom_cache_dir: boolean
}

export interface HealthInfo {
  ok: boolean
  version?: string
  passcode_enabled?: boolean
}

export type DownloadCommand = 'pause' | 'resume' | 'cancel' | 'delete' | 'up' | 'down' | 'first'

interface Reads {
  '/stats': Stats
  '/connection': ConnectionInfo
  '/downloads': Download[]
  '/automation': Automation
  '/routes': Routes
  '/proxy-requests': ProxyRequest[]
  '/sessions': Session[]
}

interface Writes {
  '/connection': [
    { upstream_alternates: string[]; admin_passcode?: string },
    { connection: ConnectionInfo; token?: string },
  ]
  '/qr-ticket': [Record<string, never>, { ticket: string; expires_in_seconds: number }]
  '/downloads': [{ observation_id: string; paused?: boolean }, { id: string }]
  '/automation/policy': [Omit<Policy, 'prevent_idle_sleep'> & { prevent_idle_sleep?: boolean }, { ok: boolean }]
  '/library/search': [{ session_id: string; page: number; query: string }, CatalogPage]
  '/library/browse': [{ session_id: string; page: number; item_guid: string }, CatalogPage]
  '/library/series': [{ session_id: string; item_guid: string }, MediaItem]
  '/library/download': [
    { session_id: string; item_guids: string[] },
    { results: { item_guid: string; ok: boolean; id?: string }[] },
  ]
  '/managed/retention': [{ session_id: string; item_guid: string; keep?: boolean; completed?: boolean }, { ok: boolean }]
  '/routes/probe': [Record<string, never>, unknown]
  [path: `/downloads/${string}/cache-samples`]: [Record<string, never>, { downloaded_bytes: number }]
  [path: `/downloads/${string}/${DownloadCommand}`]: [Record<string, never>, { ok: boolean }]
}

interface DesktopCalls {
  service_status: [undefined, DesktopStatus]
  save_server: [{ settings: ServerSettings }, DesktopStatus]
  open_logs: [undefined, null]
  open_cache_dir: [undefined, null]
  pick_cache_dir: [undefined, string | null]
  change_cache_dir: [{ cacheDir: string | null; migrate: boolean }, DesktopStatus]
  admin_request: [{ path: string; body: unknown }, { status: number; body: unknown }]
}

declare global {
  interface Window {
    __TAURI__?: { core: { invoke: <T>(command: string, args?: Record<string, unknown>) => Promise<T> } }
    __FN_MEDIA_CACHE_OVERLAY__?: boolean
  }
}

const TOKEN_STORAGE_KEY = 'fn-media-cache-web-token'
const bridge = window.__TAURI__?.core
let token = ''

export const isDesktop = Boolean(bridge)
export const hasOverlayTitlebar = isDesktop && window.__FN_MEDIA_CACHE_OVERLAY__ === true

export function storeToken(value: string, persist = true) {
  token = value
  if (isDesktop || !persist) return
  try {
    if (value) window.localStorage.setItem(TOKEN_STORAGE_KEY, value)
    else window.localStorage.removeItem(TOKEN_STORAGE_KEY)
  } catch {
    // Ignore storage failures in restricted browsing modes.
  }
}

export function loadStoredToken(): string {
  if (isDesktop) return ''
  try {
    const saved = window.localStorage.getItem(TOKEN_STORAGE_KEY) || ''
    token = saved
    return saved
  } catch {
    return ''
  }
}

export function desktopCall<K extends keyof DesktopCalls>(
  command: K,
  args: DesktopCalls[K][0],
): Promise<DesktopCalls[K][1]> {
  if (!bridge) throw new Error('桌面服务不可用')
  return bridge.invoke(command, args)
}

export class ApiError extends Error {
  constructor(public readonly status: number, body: unknown) {
    const detail = typeof body === 'string' && /^[\u3400-\u9fff]/.test(body) ? body.replace(/。$/, '') : ''
    const message = status === 401
      ? '访问密码无效'
      : status === 429
        ? '尝试次数过多，请稍后再试'
        : `请求失败（${status}）`
    super(detail || message)
  }
}

export function errorText(error: unknown): string {
  const raw = error instanceof Error ? error.message : String(error)
  return raw.replace(/。$/, '')
}

export async function fetchHealth(): Promise<HealthInfo | null> {
  if (isDesktop) return null
  try {
    const response = await fetch('/health')
    if (!response.ok) return null
    return await response.json() as HealthInfo
  } catch {
    return null
  }
}

export async function webLogin(passcode: string): Promise<string> {
  const response = await fetch('/api/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ passcode }),
  }).catch(() => { throw new Error('连不上后台服务') })
  if (!response.ok) throw new ApiError(response.status, await response.text())
  const data = await response.json() as { ok: boolean; token?: string }
  if (!data.token) throw new Error('登录响应无效')
  return data.token
}

export async function webTicketLogin(ticket: string): Promise<string> {
  const response = await fetch('/api/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ ticket }),
  }).catch(() => { throw new Error('连不上后台服务') })
  if (!response.ok) throw new ApiError(response.status, await response.text())
  const data = await response.json() as { ok: boolean; token?: string }
  if (!data.token) throw new Error('登录响应无效')
  return data.token
}

async function request<T>(path: string, body?: unknown): Promise<T> {
  if (bridge) {
    const result = await desktopCall('admin_request', { path, body: body ?? null })
    if (result.status < 200 || result.status >= 300) throw new ApiError(result.status, result.body)
    return result.body as T
  }
  const response = await fetch(`/api${path}`, {
    method: body === undefined ? 'GET' : 'POST',
    headers: {
      Authorization: `Bearer ${token}`,
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  }).catch(() => { throw new Error('连不上后台服务') })
  if (!response.ok) throw new ApiError(response.status, await response.text())
  return response.json() as Promise<T>
}

export function get<K extends keyof Reads>(path: K) {
  return request<Reads[K]>(path)
}

export function post<K extends keyof Writes>(path: K, body: Writes[K][0]) {
  return request<Writes[K][1]>(path, body)
}

export function jobAction(job: Download, command: DownloadCommand) {
  return post(`/downloads/${job.id}/${command}`, {})
}

export async function copyText(text: string): Promise<boolean> {
  if (!text) return false
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text)
      return true
    }
  } catch {
    // Fall back to execCommand for plain HTTP LAN origins.
  }
  try {
    const textarea = document.createElement('textarea')
    textarea.value = text
    textarea.setAttribute('readonly', '')
    textarea.style.position = 'fixed'
    textarea.style.opacity = '0'
    textarea.style.pointerEvents = 'none'
    document.body.appendChild(textarea)
    textarea.select()
    textarea.setSelectionRange(0, textarea.value.length)
    const ok = document.execCommand('copy')
    document.body.removeChild(textarea)
    return ok
  } catch {
    return false
  }
}
