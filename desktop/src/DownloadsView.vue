<script setup lang="ts">
import { computed, nextTick, ref, watch } from 'vue'
import { ApiError, jobAction, post } from './api'
import type { Download, ManagedMedia, MediaItem, Snapshot } from './api'
import {
  attentionStates, canControlDownload, downloadSpeed, duration,
  inProgressStates, jobTitle, reorderStates, size, waitingStates,
} from './downloads'
import type { DownloadControl } from './downloads'
import DownloadRow from './DownloadRow.vue'

const props = defineProps<{ snapshot?: Snapshot; visible: boolean }>()
const emit = defineEmits<{
  refresh: []
  notice: [message: string, kind?: 'info' | 'success' | 'error']
  showLibrary: []
}>()

type Filter = 'active' | 'complete' | 'all'
const selected = ref<Filter>('active')
const userPickedFilter = ref(false)
const searchText = ref('')
const sortBySize = ref(false)
const picked = ref(new Set<string>())
const batchBusy = ref(false)
const confirmingDelete = ref(false)
const confirmDeleteButton = ref<HTMLButtonElement>()
const selectionLocked = computed(() => batchBusy.value || confirmingDelete.value)
const openMenu = ref('')
const expanded = ref(new Set<string>())
const seriesBySeason = ref(new Map<string, MediaItem>())
const retrySeriesAt = new Map<string, number>()
let resolvingSeries = false
let supportsSeries = true

const downloads = computed(() => (props.snapshot?.downloads ?? []).filter(job => job.state !== 'removed'))
const automation = computed(() => props.snapshot?.automation)

const activeJobs = computed(() => downloads.value.filter(job => inProgressStates.has(job.state)))
const completeJobs = computed(() => downloads.value.filter(job => job.state === 'complete'))

const filters = computed(() => [
  { key: 'active' as const, label: '进行中', count: activeJobs.value.length },
  { key: 'complete' as const, label: '已缓存', count: completeJobs.value.length },
  { key: 'all' as const, label: '全部', count: downloads.value.length },
])

const reorderable = computed(() => downloads.value.filter(job => reorderStates.has(job.state)))
const reorderIndex = computed(() => new Map(reorderable.value.map((job, index) => [job.id, index])))
const queueOrder = computed(() =>
  new Map(downloads.value.filter(job => job.state === 'queued').map((job, index) => [job.id, index + 1])),
)

const managed = computed(() => {
  const entries = new Map<string, ManagedMedia[]>()
  for (const item of automation.value?.managed ?? []) {
    const group = entries.get(item.download_id) ?? []
    group.push(item)
    entries.set(item.download_id, group)
  }
  return entries
})

const filteredTasks = computed(() => {
  let list: Download[]
  if (selected.value === 'active') {
    list = [...activeJobs.value].sort((a, b) => {
      const rank = (job: Download) =>
        attentionStates.has(job.state) ? 0
          : job.state === 'downloading' ? 1
            : waitingStates.has(job.state) ? 2 : 3
      return rank(a) - rank(b)
    })
  } else if (selected.value === 'complete') {
    list = [...completeJobs.value]
  } else {
    list = [...downloads.value]
  }

  const term = searchText.value.trim().toLowerCase()
  if (term) {
    list = list.filter(job => {
      const title = jobTitle(job, managed.value.get(job.id) ?? []).toLowerCase()
      return title.includes(term) || job.path.toLowerCase().includes(term)
    })
  }
  return list
})

const pickedTasks = computed(() => filteredTasks.value.filter(job => picked.value.has(job.id)))
const allPicked = computed(() => filteredTasks.value.length > 0 && pickedTasks.value.length === filteredTasks.value.length)
const commands = [['pause', '暂停'], ['resume', '继续'], ['cancel', '停止下载'], ['delete', '删除缓存']] as const
const batchActions = computed(() =>
  commands
    .map(([command, label]) => ({
      command, label, jobs: pickedTasks.value.filter(job => canControlDownload(job.state, command)),
    }))
    .filter(action => action.jobs.length),
)
const deletableCount = computed(() => batchActions.value.find(action => action.command === 'delete')?.jobs.length ?? 0)

function chooseFilter(filter: Filter) {
  userPickedFilter.value = true
  if (filter === selected.value) return
  picked.value.clear()
  confirmingDelete.value = false
  selected.value = filter
}

function pickTask(id: string, value: boolean) {
  if (value) picked.value.add(id)
  else picked.value.delete(id)
}

function pickTasks(jobs: Download[], event: Event) {
  const value = (event.currentTarget as HTMLInputElement).checked
  for (const job of jobs) pickTask(job.id, value)
}

async function runBatch(command: DownloadControl) {
  if (batchBusy.value) return
  const action = batchActions.value.find(item => item.command === command)
  if (!action) return
  openMenu.value = ''
  if (command === 'delete' && !confirmingDelete.value) {
    confirmingDelete.value = true
    await nextTick()
    confirmDeleteButton.value?.focus()
    return
  }
  confirmingDelete.value = false
  batchBusy.value = true
  let completed = 0
  try {
    for (const job of action.jobs) {
      if (!picked.value.has(job.id)) continue
      try {
        await jobAction(job, command)
        picked.value.delete(job.id)
        completed++
      } catch {
        // Keep failed items selected for retry.
      }
    }
    const result = command === 'delete' ? '已请求删除' : `已${action.label}`
    const incomplete = action.jobs.length - completed
    emit('notice', `${result} ${completed} 项${incomplete ? `，${incomplete} 项未成功` : ''}`, incomplete ? 'error' : 'success')
  } finally {
    batchBusy.value = false
    emit('refresh')
  }
}

type EpisodeTask = { job: Download; entry: ManagedMedia }
type SeriesGroup = { key: string; title: string; episodes: EpisodeTask[]; totalBytes: number }

function episodeSelection(episodes: EpisodeTask[]) {
  const checked = episodes.every(({ job }) => picked.value.has(job.id))
  return { checked, indeterminate: !checked && episodes.some(({ job }) => picked.value.has(job.id)) }
}

function seasonKey(entry: ManagedMedia) {
  return `${entry.session_id}/${entry.item.parent_guid}`
}

async function resolveSeries() {
  if (!props.visible || resolvingSeries || !supportsSeries) return
  resolvingSeries = true
  try {
    for (const entry of automation.value?.managed ?? []) {
      if (!props.visible) break
      const item = entry.item
      if (item.kind !== 'Episode' || !item.parent_guid) continue
      const key = seasonKey(entry)
      if (seriesBySeason.value.has(key) || (retrySeriesAt.get(key) ?? 0) > Date.now()) continue
      try {
        const series = await post('/library/series', { session_id: entry.session_id, item_guid: item.parent_guid })
        seriesBySeason.value.set(key, series)
        if (expanded.value.delete(key)) {
          expanded.value.add(`${entry.session_id}/${series.guid}`)
          openMenu.value = ''
        }
      } catch (error) {
        if (error instanceof ApiError && error.status === 404) {
          supportsSeries = false
          break
        }
        retrySeriesAt.set(key, Date.now() + 60_000)
      }
    }
  } finally {
    resolvingSeries = false
  }
}

const groups = computed(() => {
  const groupMap = new Map<string, SeriesGroup>()
  const rows: (Download | SeriesGroup)[] = []
  for (const job of filteredTasks.value) {
    const entry = managed.value.get(job.id)?.find(({ item }) => item.kind === 'Episode' && item.parent_guid)
    if (!entry) {
      rows.push(job)
      continue
    }
    const season = seasonKey(entry)
    const series = seriesBySeason.value.get(season)
    const key = series ? `${entry.session_id}/${series.guid}` : season
    let group = groupMap.get(key)
    if (!group) {
      group = { key, title: series?.title || entry.item.tv_title || '', episodes: [], totalBytes: 0 }
      groupMap.set(key, group)
      rows.push(group)
    }
    group.episodes.push({ job, entry })
    group.totalBytes += job.downloaded
  }
  if (selected.value === 'complete' && sortBySize.value) {
    rows.sort((a, b) => {
      const sizeA = 'episodes' in a ? a.totalBytes : a.downloaded
      const sizeB = 'episodes' in b ? b.totalBytes : b.downloaded
      return sizeB - sizeA
    })
  }
  return rows
})

function groupTitle(group: SeriesGroup) {
  if (group.title) return group.title
  const first = group.episodes[0].entry.item
  if (first.title && group.episodes.every(({ entry }) => entry.item.title === first.title)) return first.title
  return `${seasonTitle(first.season_number)} ${first.title || first.guid}`
}

function seasonTitle(season: number) {
  return season ? `第 ${season} 季` : '未分季'
}

function seasons(group: SeriesGroup) {
  const bySeason = new Map<number, EpisodeTask[]>()
  for (const episode of group.episodes) {
    const number = episode.entry.item.season_number
    const season = bySeason.get(number) ?? []
    season.push(episode)
    bySeason.set(number, season)
  }
  return [...bySeason].sort(([a], [b]) => a - b).map(([number, episodes]) => ({
    number,
    episodes: episodes.sort((a, b) => a.entry.item.episode_number - b.entry.item.episode_number),
  }))
}

function groupBadges(group: SeriesGroup) {
  const states = new Map<string, string>()
  for (const { job, entry } of group.episodes) {
    const current = states.get(entry.item.guid)
    if (!current || job.state === 'complete' || (current !== 'complete' && job.state === 'downloading')) {
      states.set(entry.item.guid, job.state)
    }
  }
  const values = [...states.values()]
  const count = (state: string) => values.filter(value => value === state).length
  return [
    count('downloading') ? { text: `${count('downloading')} 下载中`, cls: 'blue' } : null,
    count('queued') ? { text: `${count('queued')} 排队`, cls: '' } : null,
    count('paused') ? { text: `${count('paused')} 暂停`, cls: 'amber' } : null,
    count('failed') ? { text: `${count('failed')} 失败`, cls: 'red' } : null,
    count('complete') ? { text: `${count('complete')} 已缓存`, cls: 'green' } : null,
  ].filter((item): item is { text: string; cls: string } => Boolean(item))
}

function toggleSeries(key: string) {
  if (!expanded.value.delete(key)) expanded.value.add(key)
  openMenu.value = ''
}

watch(() => props.visible, visible => {
  if (!visible) {
    openMenu.value = ''
    confirmingDelete.value = false
  } else {
    if (!userPickedFilter.value && activeJobs.value.length === 0 && completeJobs.value.length > 0) {
      selected.value = 'complete'
    }
    void resolveSeries()
  }
})
watch(() => props.snapshot, () => {
  if (!userPickedFilter.value && selected.value === 'active' && activeJobs.value.length === 0 && completeJobs.value.length > 0) {
    selected.value = 'complete'
  }
}, { immediate: true })
watch(automation, () => void resolveSeries(), { immediate: true })
watch(filteredTasks, values => {
  if (openMenu.value && !values.some(job => job.id === openMenu.value.split(':')[1])) openMenu.value = ''
  if (picked.value.size) {
    const visibleIds = new Set(values.map(job => job.id))
    for (const id of picked.value) if (!visibleIds.has(id)) picked.value.delete(id)
  }
})

function closeMenu(id: string) {
  if (openMenu.value === id) openMenu.value = ''
}

const totalSpeed = computed(() => downloadSpeed(downloads.value))
const taskBytes = computed(() => downloads.value.reduce((sum, job) => sum + job.downloaded, 0))
const cacheLimit = computed(() => automation.value?.cache_limit_bytes ?? 0)
const quotaPercent = computed(() => {
  if (!cacheLimit.value) return 0
  return Math.min(100, Math.round(100 * taskBytes.value / cacheLimit.value))
})

const policyTag = computed(() => {
  const policy = automation.value?.policy
  if (!policy) return ''
  const yielding = automation.value?.downloads_yielding ?? (automation.value?.playing && policy.pause_during_playback)
  if (yielding) return totalSpeed.value > 0 ? '正在缓存播放片段' : '播放优先，后台下载暂缓'
  return policy.bytes_per_second ? `限速 ${size(policy.bytes_per_second)}/s` : ''
})

function notes(job: Download) {
  const policy = automation.value?.policy
  const parts: string[] = []
  for (const entry of managed.value.get(job.id) ?? []) {
    if (entry.keep) parts.push('已永久保留')
    else if (entry.completed_at && policy?.cleanup_enabled && !policy.local_history && policy.retention_seconds !== null) {
      const deadline = (entry.completed_at + policy.retention_seconds) * 1000
      const hoursLeft = Math.max(0, Math.round((deadline - Date.now()) / 3_600_000))
      parts.push(hoursLeft < 24 ? `${hoursLeft} 小时后自动清理` : `${Math.round(hoursLeft / 24)} 天后自动清理`)
    }
  }
  return [...new Set(parts)].join(' ')
}

function describe(job: Download) {
  if (job.waiting_reason === 'playback') return '正在播放其他影片，后台下载暂缓'
  if (job.retry_at) return `将于 ${new Date(job.retry_at * 1000).toLocaleTimeString()} 自动重试`
  return job.error?.replace(/。$/, '') || ''
}

function transfer(job: Download) {
  if (job.bytes_per_second) {
    return {
      primary: `${size(job.bytes_per_second)}/s`,
      secondary: duration(job.eta_seconds),
    }
  }
  const place = queueOrder.value.get(job.id)
  return {
    primary: place ? `第 ${place} 位` : '—',
    secondary: '',
  }
}

function badge(job: Download) {
  if (job.state === 'downloading') return 'blue'
  if (job.state === 'complete') return 'green'
  if (job.state === 'failed') return 'red'
  if (['paused', 'waiting_login', 'waiting_space', 'retry_wait'].includes(job.state)) return 'amber'
  return ''
}
</script>

<template>
  <section data-view="tasks" class="flex-view">
    <header class="page-head">
      <h1 tabindex="-1">下载与缓存</h1>
      <div v-if="snapshot" class="quota-inline">
        <span v-if="policyTag" class="tag blue">{{ policyTag }}</span>
        <span class="num muted">{{ size(taskBytes) }}<template v-if="cacheLimit"> / {{ size(cacheLimit) }}</template></span>
        <div v-if="cacheLimit" class="quota-bar" aria-label="任务缓存占用">
          <i :class="{ full: taskBytes >= cacheLimit }" :style="{ width: `${quotaPercent}%` }"></i>
        </div>
      </div>
    </header>

    <template v-if="snapshot">
      <div class="tasks-toolbar">
        <div class="seg" role="tablist" aria-label="任务筛选">
          <button
            v-for="item in filters"
            :key="item.key"
            type="button"
            role="tab"
            :aria-selected="selected === item.key"
            :class="{ active: selected === item.key }"
            :disabled="selectionLocked"
            @click="chooseFilter(item.key)"
          >
            <span>{{ item.label }}</span>
            <span class="seg-count">{{ item.count }}</span>
          </button>
        </div>

        <div class="tasks-tools-end">
          <span v-if="totalSpeed" class="speed-pill num">{{ size(totalSpeed) }}/s</span>
          <button
            v-if="selected === 'complete' && completeJobs.length > 1"
            type="button"
            class="btn sm"
            :class="{ active: sortBySize }"
            @click="sortBySize = !sortBySize"
          >{{ sortBySize ? '按占用降序' : '默认排序' }}</button>
          <input
            v-if="downloads.length > 5"
            v-model="searchText"
            type="search"
            class="filter-input"
            placeholder="筛选片名"
            aria-label="筛选片名"
          >
        </div>
      </div>

      <div class="table-card">
        <div v-if="pickedTasks.length || selectionLocked" class="batch-strip">
          <span class="batch-label" role="status">{{ batchBusy ? '正在处理…' : `已选 ${pickedTasks.length} 项` }}</span>
          <div class="batch-btns">
            <template v-if="confirmingDelete">
              <button
                ref="confirmDeleteButton"
                type="button"
                class="btn sm danger-fill"
                :disabled="!deletableCount"
                @click="runBatch('delete')"
              >确认删除 {{ deletableCount }} 项本地缓存</button>
              <button type="button" class="btn sm" @click="confirmingDelete = false">取消</button>
            </template>
            <template v-else>
              <button
                v-for="{ command, label, jobs } in batchActions"
                :key="command"
                type="button"
                class="btn sm"
                :class="{ danger: command === 'delete' }"
                :disabled="batchBusy"
                @click="runBatch(command)"
              >{{ label }}（{{ jobs.length }}）</button>
              <button type="button" class="btn ghost sm" :disabled="batchBusy" @click="picked.clear()">清空</button>
            </template>
          </div>
        </div>

        <div v-if="filteredTasks.length" class="table-scroll" tabindex="0" role="region" aria-label="下载任务列表">
          <table class="data-table download-table" aria-label="下载任务">
            <thead>
              <tr>
                <th scope="col" class="col-check">
                  <input
                    type="checkbox"
                    aria-label="全选当前列表"
                    :checked="allPicked"
                    :indeterminate="!allPicked && pickedTasks.length > 0"
                    :disabled="selectionLocked"
                    @change="pickTasks(filteredTasks, $event)"
                  >
                </th>
                <th scope="col">{{ selected === 'complete' ? '已缓存影片' : '影片 / 剧集' }}</th>
                <th v-if="selected !== 'complete'" scope="col" class="col-state">状态</th>
                <th scope="col" class="col-progress">{{ selected === 'complete' ? '占用空间' : '缓存量' }}</th>
                <th v-if="selected === 'complete'" scope="col" class="col-rate">清理计划</th>
                <th v-else scope="col" class="col-rate">速率 / 队列</th>
                <th scope="col" class="col-end">操作</th>
              </tr>
            </thead>
            <tbody id="downloads">
              <template v-for="row in groups" :key="'episodes' in row ? row.key : row.id">
                <template v-if="'episodes' in row">
                  <tr class="task-series">
                    <td class="col-check">
                      <input
                        type="checkbox"
                        :aria-label="`选择 ${groupTitle(row)}`"
                        :disabled="selectionLocked"
                        v-bind="episodeSelection(row.episodes)"
                        @change="pickTasks(row.episodes.map(({ job }) => job), $event)"
                      >
                    </td>
                    <td :colspan="selected === 'complete' ? 4 : 5">
                      <div class="series-head">
                        <button
                          type="button"
                          class="series-toggle"
                          :aria-expanded="expanded.has(row.key)"
                          @click="toggleSeries(row.key)"
                        >
                          <span class="caret" aria-hidden="true">{{ expanded.has(row.key) ? '▾' : '▸' }}</span>
                          <strong>{{ groupTitle(row) }}</strong>
                          <span class="muted num">{{ size(row.totalBytes) }}</span>
                        </button>
                        <div class="series-tags">
                          <span v-for="item in groupBadges(row)" :key="item.text" class="tag" :class="item.cls">
                            {{ item.text }}
                          </span>
                        </div>
                      </div>
                    </td>
                  </tr>
                  <template v-if="expanded.has(row.key)">
                    <template v-for="season in seasons(row)" :key="season.number">
                      <tr class="task-season">
                        <td class="col-check">
                          <input
                            type="checkbox"
                            :aria-label="`选择 ${groupTitle(row)} ${seasonTitle(season.number)}`"
                            :disabled="selectionLocked"
                            v-bind="episodeSelection(season.episodes)"
                            @change="pickTasks(season.episodes.map(({ job }) => job), $event)"
                          >
                        </td>
                        <td :colspan="selected === 'complete' ? 4 : 5" class="season-label">{{ seasonTitle(season.number) }}</td>
                      </tr>
                      <DownloadRow
                        v-for="{ job, entry } in season.episodes"
                        :key="job.id"
                        :job="job"
                        :managed="managed.get(job.id) ?? []"
                        :episode-item="entry.item"
                        :series-title="groupTitle(row)"
                        :cached-mode="selected === 'complete'"
                        :notes="notes(job)"
                        :description="describe(job)"
                        :transfer-primary="transfer(job).primary"
                        :transfer-secondary="transfer(job).secondary"
                        :badge="badge(job)"
                        :position="reorderIndex.get(job.id) ?? -1"
                        :queue-length="reorderable.length"
                        :selected="picked.has(job.id)"
                        :batch-busy="selectionLocked"
                        :open-menu="openMenu"
                        @select="pickTask(job.id, $event)"
                        @open="openMenu = $event"
                        @close="closeMenu($event)"
                        @refresh="emit('refresh')"
                        @notice="(msg, kind) => emit('notice', msg, kind)"
                      />
                    </template>
                  </template>
                </template>
                <DownloadRow
                  v-else
                  :job="row"
                  :managed="managed.get(row.id) ?? []"
                  :cached-mode="selected === 'complete'"
                  :notes="notes(row)"
                  :description="describe(row)"
                  :transfer-primary="transfer(row).primary"
                  :transfer-secondary="transfer(row).secondary"
                  :badge="badge(row)"
                  :position="reorderIndex.get(row.id) ?? -1"
                  :queue-length="reorderable.length"
                  :selected="picked.has(row.id)"
                  :batch-busy="selectionLocked"
                  :open-menu="openMenu"
                  @select="pickTask(row.id, $event)"
                  @open="openMenu = $event"
                  @close="closeMenu($event)"
                  @refresh="emit('refresh')"
                  @notice="(msg, kind) => emit('notice', msg, kind)"
                />
              </template>
            </tbody>
          </table>
        </div>

        <div v-else class="empty-block center-empty">
          <p class="muted">
            {{ searchText.trim()
              ? '没有匹配的片名'
              : selected === 'active'
                ? '当前没有进行中的下载'
                : selected === 'complete'
                  ? '还没有已缓存的影片'
                  : '暂无下载记录' }}
          </p>
          <button v-if="!searchText.trim() && selected !== 'complete'" type="button" class="btn sm" @click="emit('showLibrary')">
            去媒体库选片
          </button>
        </div>
      </div>
    </template>
  </section>
</template>
