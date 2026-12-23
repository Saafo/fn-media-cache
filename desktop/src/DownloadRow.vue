<script setup lang="ts">
import { computed } from 'vue'
import type { Download, ManagedMedia, MediaItem } from './api'
import { episodeNumber, jobStates, jobTitle, size } from './downloads'
import DownloadActions from './DownloadActions.vue'

const props = defineProps<{
  job: Download
  managed: ManagedMedia[]
  episodeItem?: MediaItem
  seriesTitle?: string
  cachedMode?: boolean
  notes: string
  description: string
  transferPrimary: string
  transferSecondary: string
  badge: string
  position: number
  queueLength: number
  openMenu: string
  selected: boolean
  batchBusy: boolean
}>()
const emit = defineEmits<{
  refresh: []
  notice: [message: string, kind?: 'info' | 'success' | 'error']
  open: [key: string]
  close: [key: string]
  select: [value: boolean]
}>()

const epCode = computed(() => episodeNumber(props.episodeItem))
const displayTitle = computed(() => {
  const item = props.episodeItem
  if (item) {
    return item.title === props.seriesTitle || item.title === item.tv_title ? '' : item.title
  }
  return jobTitle(props.job, props.managed)
})
const fullLabel = computed(() => [epCode.value, displayTitle.value].filter(Boolean).join(' ') || props.job.path)
const amount = computed(() => {
  const { total, downloaded, state } = props.job
  if (state === 'complete') return size(total ?? downloaded)
  if (total) return `${size(downloaded)} / ${size(total)}`
  return downloaded ? size(downloaded) : '—'
})
const progressPercent = computed(() => {
  const { total, downloaded } = props.job
  if (!total) return 0
  return Math.min(100, Math.round(100 * downloaded / total))
})
const isErrorDesc = computed(() =>
  ['failed', 'waiting_space', 'waiting_login'].includes(props.job.state) && Boolean(props.description),
)
const actionKey = computed(() => `actions:${props.job.id}`)

function toggle(key: string) {
  if (props.openMenu === key) emit('close', key)
  else emit('open', key)
}
</script>

<template>
  <tr :data-id="job.id" :class="{ 'task-episode': Boolean(episodeItem) }">
    <td class="col-check">
      <input
        type="checkbox"
        :aria-label="`选择 ${fullLabel}`"
        :checked="selected"
        :disabled="batchBusy"
        @change="emit('select', ($event.currentTarget as HTMLInputElement).checked)"
      >
    </td>
    <td class="col-title">
      <div class="title-cell">
        <div class="row-title-line">
          <span v-if="epCode" class="tag ep-tag">{{ epCode }}</span>
          <strong class="row-title ellipsis" :title="fullLabel">{{ displayTitle || (epCode ? '' : job.path) }}</strong>
        </div>
        <div v-if="description || (!cachedMode && notes)" class="row-sublines">
          <span v-if="description" class="subline" :class="{ 'subline-err': isErrorDesc }">{{ description }}</span>
          <span v-if="!cachedMode && notes" class="subline">{{ notes }}</span>
        </div>
        <div class="mobile-sub">
          <span v-if="!cachedMode" class="tag" :class="badge">{{ jobStates[job.state] }}</span>
          <span v-else-if="notes" class="tag" :class="notes.includes('永久') ? 'green' : ''">{{ notes }}</span>
          <span class="muted num">{{ amount }}</span>
          <span v-if="!cachedMode && transferPrimary !== '—'" class="muted num">{{ transferPrimary }}</span>
        </div>
      </div>
    </td>
    <td v-if="!cachedMode" class="col-state">
      <span class="tag" :class="badge">{{ jobStates[job.state] }}</span>
    </td>
    <td class="col-progress">
      <div class="num">{{ amount }}</div>
      <div v-if="job.total && job.state !== 'complete'" class="prog-track" aria-label="下载进度">
        <i :class="badge" :style="{ width: `${progressPercent}%` }"></i>
      </div>
    </td>
    <td v-if="cachedMode" class="col-rate">
      <span v-if="notes" class="tag" :class="notes.includes('永久') ? 'green' : ''">{{ notes }}</span>
      <span v-else class="muted">手动管理</span>
    </td>
    <td v-else class="col-rate">
      <div class="num">{{ transferPrimary }}</div>
      <span v-if="transferSecondary" class="subline">{{ transferSecondary }}</span>
    </td>
    <td class="col-end">
      <DownloadActions
        :job="job"
        :managed="managed"
        :position="position"
        :queue-length="queueLength"
        :batch-busy="batchBusy"
        :menu-open="openMenu === actionKey"
        @toggle-menu="toggle(actionKey)"
        @close-menu="emit('close', actionKey)"
        @refresh="emit('refresh')"
        @notice="(msg, kind) => emit('notice', msg, kind)"
      />
    </td>
  </tr>
</template>
