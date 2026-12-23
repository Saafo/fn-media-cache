<script setup lang="ts">
import { computed, ref, shallowRef, watch } from 'vue'
import { copyText, errorText, get, isDesktop, post } from './api'
import type { DesktopStatus, MediaItem, Session, Snapshot } from './api'
import { episodeNumber, jobStates } from './downloads'

type CatalogLocation = { mode: 'search' | 'browse'; value: string; page: number; title: string; kind?: string }
const queueBatchSize = 20

const props = defineProps<{ snapshot: Snapshot; desktop?: DesktopStatus; visible: boolean }>()
const emit = defineEmits<{
  refresh: []
  notice: [message: string, kind?: 'info' | 'success' | 'error']
  showSettings: []
}>()

const sessions = shallowRef<Session[]>([])
const session = ref('')
const query = ref('')
const queryInput = ref<HTMLInputElement>()
const status = ref('')
const location = ref<CatalogLocation>(initialLocation())
const history = ref<CatalogLocation[]>([])
const items = shallowRef<MediaItem[]>([])
const selected = ref(new Set<string>())
const seasonEpisodes = ref(new Map<string, string[]>())
const selecting = ref(false)
const quickBusy = ref('')
const resultsScroll = ref<HTMLElement>()
const resultsTable = ref<HTMLTableElement>()
let selectionAnchor = ''
const hasMore = ref(false)
const loading = ref(false)
const submitting = ref(false)
let readingSessions = false
let requestSequence = 0

const sessionNames: Record<string, string> = {
  needs_login: '会话已过期，请在播放器重新登录',
  offline: '当前会话暂不可用',
  needs_attention: '会话待验证，请在播放器打开一次',
}
const locationTitle = (view: CatalogLocation) => view.title || (view.value ? `搜索「${view.value}」` : '媒体库')
const crumbs = computed(() => {
  const trail = [...history.value, location.value]
  if (trail[0].mode === 'search' && trail[0].value) trail.unshift(initialLocation())
  return trail
})
const currentSession = computed(() => sessions.value.find(entry => entry.id === session.value))
const sessionWarning = computed(() => {
  const current = currentSession.value
  if (!current) return ''
  return sessionNames[current.status] ?? ''
})
const indexedJobs = computed(() => {
  const jobs = new Map(props.snapshot.downloads.map(job => [job.id, job]))
  return new Map(
    props.snapshot.automation.managed
      .filter(entry => entry.session_id === session.value)
      .map(entry => [entry.item.guid, jobs.get(entry.download_id)]),
  )
})
const busy = computed(() => loading.value || submitting.value || selecting.value || Boolean(quickBusy.value))
const selectableRows = computed(() => items.value.filter(canSelect))
const queueablePlayableItems = computed(() => items.value.filter(item => playable(item) && canQueue(item.guid)))
const pageSelected = computed(() => selectableRows.value.length > 0 && selectableRows.value.every(checked))
const pagePartial = computed(() => !pageSelected.value && selectableRows.value.some(item => checked(item) || partial(item)))

function initialLocation(): CatalogLocation {
  return { mode: 'search', value: '', page: 1, title: '' }
}

function changeSession(id: string) {
  if (id === session.value) return
  session.value = id
  requestSequence++
  loading.value = false
  submitting.value = false
  selecting.value = false
  query.value = ''
  location.value = initialLocation()
  history.value = []
  items.value = []
  hasMore.value = false
  selected.value.clear()
  seasonEpisodes.value.clear()
  selectionAnchor = ''
  if (id) void load(location.value)
  else status.value = ''
}

async function pollSessions() {
  if (!props.visible || readingSessions) return
  readingSessions = true
  try {
    const next = await get('/sessions')
    if (!props.visible) return
    sessions.value = next
    if (!next.length) {
      changeSession('')
    } else if (!next.some(value => value.id === session.value)) {
      changeSession(next[0].id)
    }
  } catch (error) {
    if (props.visible && !session.value) status.value = errorText(error)
  } finally {
    readingSessions = false
  }
}

watch(() => props.snapshot, pollSessions)
watch(() => props.visible, pollSessions, { immediate: true })

function itemTag(item: MediaItem) {
  const types: Record<string, string> = {
    TV: '剧集', Season: '季', Movie: '电影', Video: '视频', Directory: '目录', MediaDB: '媒体库',
  }
  if (item.kind !== 'Episode') return types[item.kind] || item.kind
  return episodeNumber(item) || '剧集'
}

function itemJob(item: MediaItem) {
  const job = indexedJobs.value.get(item.guid)
  return job && job.state !== 'removed' ? job : undefined
}

const playable = (item: MediaItem) => ['Episode', 'Movie', 'Video'].includes(item.kind)

async function load(next: CatalogLocation, nextHistory = history.value) {
  if (!session.value || submitting.value || selecting.value) return
  const request = ++requestSequence
  loading.value = true
  status.value = '正在加载…'
  try {
    const base = { session_id: session.value, page: next.page }
    const result = next.mode === 'search'
      ? await post('/library/search', { ...base, query: next.value })
      : await post('/library/browse', { ...base, item_guid: next.value })
    if (request !== requestSequence) return
    history.value = nextHistory
    location.value = next
    if (next.mode === 'search') query.value = next.value
    items.value = result.items
    resultsScroll.value?.scrollTo(0, 0)
    hasMore.value = result.has_more
    selectionAnchor = ''
    if (next.kind === 'Season' && !result.has_more) {
      seasonEpisodes.value.set(next.value, result.items.filter(item => item.kind === 'Episode').map(item => item.guid))
    }
    status.value = result.items.length ? '' : '没有找到匹配影片'
  } catch (error) {
    if (request === requestSequence) status.value = errorText(error)
  } finally {
    if (request === requestSequence) loading.value = false
  }
}

function search() {
  void load({ ...initialLocation(), value: query.value.trim() }, [])
}

function clearSearch() {
  query.value = ''
  search()
  queryInput.value?.focus()
}

function openItem(item: MediaItem) {
  void load(
    { mode: 'browse', value: item.guid, page: 1, title: item.title || item.guid, kind: item.kind },
    [...history.value, location.value],
  )
}

function openCrumb(index: number) {
  void load(crumbs.value[index], crumbs.value.slice(0, index))
}

function canQueue(guid: string) {
  const job = indexedJobs.value.get(guid)
  return !job || ['removed', 'cancelled', 'failed'].includes(job.state)
}

function knownChoices(item: MediaItem) {
  return item.kind === 'Season' ? seasonEpisodes.value.get(item.guid) : [item.guid]
}

function canSelect(item: MediaItem) {
  if (!playable(item) && item.kind !== 'Season') return false
  return knownChoices(item)?.some(guid => canQueue(guid) || selected.value.has(guid)) ?? true
}

function checked(item: MediaItem) {
  const choices = knownChoices(item)?.filter(guid => canQueue(guid) || selected.value.has(guid)) ?? []
  return choices.length > 0 && choices.every(guid => selected.value.has(guid))
}

function partial(item: MediaItem) {
  return !checked(item) && Boolean(knownChoices(item)?.some(guid => selected.value.has(guid)))
}

async function loadSeason(guid: string, sessionId: string) {
  const episodes = new Set<string>()
  let page = 1
  do {
    const result = await post('/library/browse', { session_id: sessionId, item_guid: guid, page })
    for (const item of result.items) {
      if (item.kind === 'Episode') episodes.add(item.guid)
    }
    if (!result.has_more) return [...episodes]
    if (sessionId !== session.value) return []
    page++
  } while (page <= 1000)
  throw new Error('分集列表未读取完整')
}

async function selectRows(rows: MediaItem[], value: boolean) {
  if (!session.value || busy.value || !rows.length) return
  selecting.value = true
  const sessionId = session.value
  try {
    for (const item of rows) {
      let choices = knownChoices(item)
      if (!choices) {
        if (!value) continue
        choices = await loadSeason(item.guid, sessionId)
        if (sessionId !== session.value) return
        seasonEpisodes.value.set(item.guid, choices)
      }
      for (const guid of choices) {
        if (!value) selected.value.delete(guid)
        else if (canQueue(guid)) selected.value.add(guid)
      }
    }
  } catch (error) {
    if (sessionId === session.value) emit('notice', errorText(error), 'error')
  } finally {
    if (sessionId === session.value) selecting.value = false
  }
}

function selectRange(item: MediaItem, extend: boolean) {
  if (!extend || !selectionAnchor) {
    selectionAnchor = item.guid
    void selectRows([item], !checked(item))
    return
  }
  const rows = selectableRows.value
  const start = rows.findIndex(row => row.guid === selectionAnchor)
  const end = rows.findIndex(row => row.guid === item.guid)
  if (start < 0 || end < 0) {
    selectionAnchor = item.guid
    void selectRows([item], true)
    return
  }
  void selectRows(rows.slice(Math.min(start, end), Math.max(start, end) + 1), true)
}

function toggleCheckbox(event: MouseEvent, item?: MediaItem) {
  const input = event.currentTarget as HTMLInputElement
  const wasChecked = item ? checked(item) : pageSelected.value
  input.checked = wasChecked
  input.indeterminate = item ? partial(item) : pagePartial.value
  if (item) selectRange(item, event.shiftKey)
  else void selectRows(selectableRows.value, !wasChecked)
}

function listKeys(event: KeyboardEvent) {
  const input = event.target
  if (busy.value) return
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'a') {
    event.preventDefault()
    void selectRows(selectableRows.value, true)
    return
  }
  if (!(input instanceof HTMLInputElement) || input.type !== 'checkbox') return
  const rows = selectableRows.value
  const index = rows.findIndex(item => item.guid === input.dataset.guid)
  if (index < 0) return
  if (event.shiftKey && event.key === ' ') {
    event.preventDefault()
    selectRange(rows[index], true)
    return
  }
  const step = event.key === 'ArrowDown' ? 1 : event.key === 'ArrowUp' ? -1 : 0
  if (!step || !rows[index + step]) return
  event.preventDefault()
  const next = rows[index + step]
  const inputs = resultsTable.value?.querySelectorAll<HTMLInputElement>('input[data-guid]')
  Array.from(inputs ?? []).find(element => element.dataset.guid === next.guid)?.focus()
  if (event.shiftKey) {
    selectionAnchor ||= rows[index].guid
    selectRange(next, true)
  }
}

function clearSelection() {
  selected.value.clear()
  selectionAnchor = ''
}

async function enqueueGuids(guids: string[], fromSelection = false) {
  if (!session.value || !guids.length) return
  const request = requestSequence
  const sessionId = session.value
  let added = 0
  let skipped = 0
  let failed = 0
  let interrupted = false
  try {
    for (let offset = 0; offset < guids.length; offset += queueBatchSize) {
      const batch = guids.slice(offset, offset + queueBatchSize).filter(guid => {
        if (canQueue(guid)) return true
        if (fromSelection) selected.value.delete(guid)
        skipped++
        return false
      })
      if (!batch.length) continue
      const result = await post('/library/download', { session_id: sessionId, item_guids: batch })
      if (request !== requestSequence) return
      const successful = new Set(result.results.filter(row => row.ok).map(row => row.item_guid))
      for (const guid of batch) {
        if (!successful.has(guid)) {
          failed++
          continue
        }
        selected.value.delete(guid)
        added++
      }
      emit('refresh')
    }
  } catch {
    interrupted = true
  } finally {
    if (request === requestSequence) {
      emit('refresh')
      const parts = [
        added ? `已加入队列 ${added} 项` : '',
        skipped ? `跳过 ${skipped} 项已有任务` : '',
        failed ? `${failed} 项入队失败` : '',
        interrupted ? '入队中断，可重试剩余项' : '',
      ].filter(Boolean)
      if (parts.length) emit('notice', parts.join('，'), failed || interrupted ? 'error' : 'success')
    }
  }
}

async function enqueueSelected() {
  if (busy.value || !selected.value.size) return
  submitting.value = true
  try {
    await enqueueGuids([...selected.value], true)
  } finally {
    submitting.value = false
  }
}

async function quickCache(item: MediaItem) {
  if (busy.value || !session.value) return
  quickBusy.value = item.guid
  try {
    let guids = knownChoices(item)
    if (!guids) {
      guids = await loadSeason(item.guid, session.value)
      seasonEpisodes.value.set(item.guid, guids)
    }
    const pending = guids.filter(canQueue)
    if (!pending.length) {
      emit('notice', '该内容已在队列或已缓存')
      return
    }
    await enqueueGuids(pending)
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    quickBusy.value = ''
  }
}

async function cacheAllRemaining() {
  if (busy.value || !queueablePlayableItems.value.length) return
  submitting.value = true
  try {
    await enqueueGuids(queueablePlayableItems.value.map(item => item.guid))
  } finally {
    submitting.value = false
  }
}

function onRowClick(item: MediaItem, event: MouseEvent) {
  if (busy.value) return
  const target = event.target as HTMLElement | null
  if (target?.closest('button, input, label, a')) return
  if (!playable(item)) {
    openItem(item)
  } else if (canSelect(item)) {
    selectRange(item, event.shiftKey)
  }
}

async function copyProxy() {
  if (!props.desktop?.proxy_address) return
  const ok = await copyText(props.desktop.proxy_address)
  emit('notice', ok ? '已复制播放器代理地址' : '复制失败', ok ? 'success' : 'error')
}
</script>

<template>
  <section data-view="library" class="flex-view">
    <header class="page-head">
      <h1 tabindex="-1">媒体库</h1>
      <select
        v-if="sessions.length > 1"
        class="session-select"
        aria-label="播放会话"
        :value="session"
        :disabled="busy"
        @change="changeSession(($event.currentTarget as HTMLSelectElement).value)"
      >
        <option v-for="entry in sessions" :key="entry.id" :value="entry.id">
          {{ entry.origin.replace(/^https?:\/\//, '') }} ({{ entry.id.slice(0, 6) }})
        </option>
      </select>
    </header>

    <!-- No Active Session Guidance -->
    <div v-if="!sessions.length" class="card empty-card">
      <strong>还没有已连接的播放会话</strong>
      <p class="muted">先让飞牛播放器通过代理地址登录一次，片库会自动出现在这里</p>
      <div v-if="isDesktop && desktop?.proxy_address" class="copy-bar">
        <code>{{ desktop.proxy_address }}</code>
        <button type="button" class="btn sm primary" @click="copyProxy">复制代理地址</button>
      </div>
    </div>

    <template v-else>
      <div v-if="sessionWarning" class="banner banner-warn compact-banner" role="status">
        <div class="banner-body">
          <strong>{{ sessionWarning }}</strong>
        </div>
      </div>

      <form id="catalog-search" class="search-bar" @submit.prevent="search">
        <div class="search-field">
          <svg class="search-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
            <circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" />
          </svg>
          <input
            id="search-query"
            ref="queryInput"
            v-model="query"
            aria-label="搜索片名"
            placeholder="搜索片名或剧集"
            maxlength="200"
            :disabled="!session || submitting || selecting"
          >
          <button
            v-if="query || (location.mode === 'search' && location.value)"
            type="button"
            class="search-clear"
            aria-label="清除搜索"
            :disabled="!session || busy"
            @click="clearSearch"
          >×</button>
        </div>
        <button class="btn" :disabled="!session || busy">搜索</button>
      </form>

      <div class="table-card">
        <header class="card-head catalog-head">
          <nav id="catalog-title" aria-label="媒体库路径">
            <ol class="crumbs">
              <li v-for="(crumb, index) in crumbs" :key="`${crumb.mode}:${crumb.value}`">
                <span v-if="index" class="crumb-sep" aria-hidden="true">›</span>
                <span v-if="index === crumbs.length - 1" aria-current="page">{{ locationTitle(crumb) }}</span>
                <button v-else type="button" class="crumb-btn" :disabled="busy" @click="openCrumb(index)">
                  {{ locationTitle(crumb) }}
                </button>
              </li>
            </ol>
          </nav>
          <button
            v-if="location.kind === 'Season' && queueablePlayableItems.length > 1"
            type="button"
            class="btn sm"
            :disabled="busy"
            @click="cacheAllRemaining"
          >缓存本页剩余（{{ queueablePlayableItems.length }}）</button>
        </header>

        <p v-if="status" class="empty-block muted" role="status">{{ status }}</p>

        <div v-if="items.length" ref="resultsScroll" class="table-scroll">
          <table ref="resultsTable" class="data-table catalog-table" aria-label="媒体库列表" tabindex="0" @keydown="listKeys">
            <thead>
              <tr>
                <th v-if="selectableRows.length" scope="col" class="col-check">
                  <input
                    type="checkbox"
                    aria-label="全选当前页"
                    :checked="pageSelected"
                    :indeterminate="pagePartial"
                    :aria-disabled="busy"
                    @click="toggleCheckbox($event)"
                  >
                </th>
                <th scope="col">名称</th>
                <th scope="col" class="col-type">类型 / 集数</th>
                <th scope="col" class="col-end">操作</th>
              </tr>
            </thead>
            <tbody id="catalog">
              <tr
                v-for="item in items"
                :key="item.guid"
                class="clickable-row"
                @click="onRowClick(item, $event)"
              >
                <td v-if="selectableRows.length" class="col-check">
                  <input
                    v-if="playable(item) || item.kind === 'Season'"
                    :id="'pick-' + item.guid"
                    type="checkbox"
                    :aria-label="(item.kind === 'Season' ? '选择整季 ' : '选择 ') + (item.title || item.guid)"
                    :data-guid="item.guid"
                    :checked="checked(item)"
                    :indeterminate="partial(item)"
                    :disabled="!canSelect(item)"
                    :aria-disabled="busy"
                    @click="toggleCheckbox($event, item)"
                  >
                </td>
                <td class="col-title">
                  <div class="title-cell">
                    <label v-if="playable(item)" class="row-title" :for="'pick-' + item.guid">
                      {{ item.title || item.guid }}
                    </label>
                    <button
                      v-else
                      type="button"
                      class="dir-link"
                      :disabled="busy"
                      @click="openItem(item)"
                    >
                      <span>{{ item.title || item.guid }}</span>
                      <span class="dir-arrow" aria-hidden="true">›</span>
                    </button>
                    <div class="mobile-sub">
                      <span class="tag">{{ itemTag(item) }}</span>
                      <span v-if="item.watched" class="tag">已看</span>
                    </div>
                  </div>
                </td>
                <td class="col-type">
                  <span class="tag">{{ itemTag(item) }}</span>
                  <span v-if="item.watched" class="tag tag-gap">已看</span>
                </td>
                <td class="col-end">
                  <template v-if="itemJob(item)">
                    <span
                      class="tag"
                      :class="itemJob(item)?.state === 'complete' ? 'green' : itemJob(item)?.state === 'downloading' ? 'blue' : itemJob(item)?.state === 'failed' ? 'red' : ''"
                    >{{ jobStates[itemJob(item)!.state] }}</span>
                    <button
                      v-if="canQueue(item.guid)"
                      type="button"
                      class="btn sm action-gap"
                      :disabled="busy"
                      @click="quickCache(item)"
                    >{{ quickBusy === item.guid ? '入队中…' : '重试缓存' }}</button>
                  </template>
                  <button
                    v-else-if="playable(item) || item.kind === 'Season'"
                    type="button"
                    class="btn sm"
                    :disabled="busy"
                    @click="quickCache(item)"
                  >{{ quickBusy === item.guid ? '入队中…' : item.kind === 'Season' ? '缓存整季' : '缓存' }}</button>
                  <button
                    v-else
                    type="button"
                    class="btn ghost sm"
                    :disabled="busy"
                    @click="openItem(item)"
                  >打开</button>
                </td>
              </tr>
            </tbody>
          </table>
        </div>

        <footer
          v-if="selected.size || selecting || location.page > 1 || hasMore"
          class="card-foot catalog-foot"
          :class="{ 'batch-active': selected.size > 0 }"
        >
          <div class="pager">
            <button v-if="location.page > 1" type="button" class="btn sm" :disabled="busy" @click="load({ ...location, page: location.page - 1 })">上一页</button>
            <span v-if="location.page > 1 || hasMore" class="muted num">第 {{ location.page }} 页</span>
            <button v-if="hasMore" type="button" class="btn sm" :disabled="busy" @click="load({ ...location, page: location.page + 1 })">下一页</button>
          </div>

          <div class="batch-controls">
            <span v-if="selecting" class="muted">正在读取分集…</span>
            <span v-else-if="selected.size" class="batch-label">已选 {{ selected.size }} 项</span>
            <button v-if="selected.size" type="button" class="btn ghost sm" :disabled="busy" @click="clearSelection">清空</button>
            <button
              v-if="selected.size"
              id="download-selection"
              type="button"
              class="btn primary sm"
              :disabled="busy"
              @click="enqueueSelected"
            >{{ submitting ? '正在入队…' : `加入队列（${selected.size}）` }}</button>
          </div>
        </footer>
      </div>
    </template>
  </section>
</template>
