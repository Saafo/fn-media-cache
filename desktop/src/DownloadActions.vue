<script setup lang="ts">
import { computed, nextTick, ref, watch } from 'vue'
import { errorText, jobAction, post } from './api'
import type { Download, DownloadCommand, ManagedMedia } from './api'
import { canControlDownload } from './downloads'
import TaskPopover from './TaskPopover.vue'

const props = defineProps<{
  job: Download
  managed: ManagedMedia[]
  position: number
  queueLength: number
  menuOpen: boolean
  batchBusy: boolean
}>()
const emit = defineEmits<{
  refresh: []
  notice: [message: string, kind?: 'info' | 'success' | 'error']
  toggleMenu: []
  closeMenu: []
}>()

const running = ref(false)
const busy = computed(() => running.value || props.batchBusy)
const confirming = ref(false)
const confirmButton = ref<HTMLButtonElement>()
const removeButton = ref<HTMLButtonElement>()
const canPause = computed(() => canControlDownload(props.job.state, 'pause'))
const canResume = computed(() => canControlDownload(props.job.state, 'resume'))
const canCancel = computed(() => canControlDownload(props.job.state, 'cancel'))
const canDelete = computed(() => canControlDownload(props.job.state, 'delete'))
const canManage = computed(() => canDelete.value && props.managed.length > 0)
const singleManaged = computed(() => props.managed.length === 1 ? props.managed[0] : undefined)

watch(() => props.menuOpen, open => {
  if (!open) confirming.value = false
})
watch(() => props.job.state, () => {
  emit('closeMenu')
})

async function run(operation: () => Promise<unknown>, message = '') {
  if (busy.value) return
  running.value = true
  try {
    await operation()
    emit('closeMenu')
    if (message) emit('notice', message, 'success')
    emit('refresh')
  } catch (error) {
    emit('notice', errorText(error), 'error')
  } finally {
    running.value = false
  }
}

function command(kind: DownloadCommand) {
  return run(() => jobAction(props.job, kind))
}

function resume() {
  return run(async () => {
    if (props.job.state === 'removed') {
      for (const entry of props.managed) {
        const result = await post('/library/download', { session_id: entry.session_id, item_guids: [entry.item.guid] })
        if (result.results.some(row => row.ok)) return
      }
    }
    await jobAction(props.job, 'resume')
  })
}

function retain(entry: ManagedMedia, field: 'keep' | 'completed') {
  const identity = { session_id: entry.session_id, item_guid: entry.item.guid }
  const msg = field === 'keep'
    ? (entry.keep ? '已取消永久保留' : '已设为永久保留')
    : (entry.completed_at ? '已标记为未看完' : '已标记为看完')
  return run(() => post('/managed/retention', {
    ...identity,
    ...(field === 'keep' ? { keep: !entry.keep } : { completed: !entry.completed_at }),
  }), msg)
}

async function askDelete(value: boolean) {
  confirming.value = value
  await nextTick()
  if (value) confirmButton.value?.focus()
  else removeButton.value?.focus()
}

function remove() {
  return run(async () => {
    await jobAction(props.job, 'delete')
    confirming.value = false
    emit('closeMenu')
  }, '已请求删除本地缓存')
}
</script>

<template>
  <div class="row-actions">
    <button
      v-if="job.state === 'complete' && singleManaged"
      type="button"
      class="btn sm"
      :class="{ pinned: singleManaged.keep }"
      :disabled="busy"
      @click="retain(singleManaged, 'keep')"
    >{{ singleManaged.keep ? '已保留' : '保留' }}</button>
    <button v-else-if="canResume" type="button" class="btn sm" :disabled="busy" @click="resume">
      {{ job.state === 'removed' ? '重新下载' : '继续' }}
    </button>
    <button v-else-if="canPause" type="button" class="btn sm" :disabled="busy" @click="command('pause')">暂停</button>

    <TaskPopover
      v-if="canManage || canCancel || canDelete || position >= 0"
      :open="menuOpen"
      label="更多操作"
      trigger-class="btn ghost sm icon-more"
      @toggle="emit('toggleMenu')"
      @close="emit('closeMenu')"
    >
      <template #trigger><span aria-hidden="true">⋯</span></template>
      <div class="task-menu">
        <button v-if="canPause && canResume" type="button" :disabled="busy" @click="command('pause')">暂停</button>
        <template v-if="canManage">
          <template v-for="entry in managed" :key="entry.session_id + '/' + entry.item.guid">
            <button
              v-if="!(job.state === 'complete' && singleManaged)"
              type="button"
              :disabled="busy"
              @click="retain(entry, 'keep')"
            >
              {{ entry.keep ? '取消永久保留' : '永久保留' }}{{ managed.length > 1 ? ` ${entry.item.title || entry.item.guid}` : '' }}
            </button>
            <button type="button" title="只影响本地缓存自动清理" :disabled="busy" @click="retain(entry, 'completed')">
              {{ entry.completed_at ? '标记未看完' : '标记已看完' }}{{ managed.length > 1 ? ` ${entry.item.title || entry.item.guid}` : '' }}
            </button>
          </template>
        </template>
        <button v-if="position > 1" type="button" :disabled="busy" @click="command('first')">移到队首</button>
        <button v-if="position > 0" type="button" :disabled="busy" @click="command('up')">提前一位</button>
        <button v-if="position >= 0 && position < queueLength - 1" type="button" :disabled="busy" @click="command('down')">推后一位</button>
        <button v-if="canCancel" type="button" :disabled="busy" @click="command('cancel')">停止下载（保留已下）</button>
        <template v-if="canDelete">
          <button v-if="!confirming" ref="removeButton" type="button" class="danger" :disabled="busy" @click="askDelete(true)">
            删除本地缓存
          </button>
          <div v-else class="confirm-box">
            <p class="muted">仅删除本机缓存文件，不影响服务器影片</p>
            <div class="confirm-btns">
              <button ref="confirmButton" type="button" class="btn sm danger-fill" :disabled="busy" @click="remove">确认删除</button>
              <button type="button" class="btn sm" :disabled="busy" @click="askDelete(false)">取消</button>
            </div>
          </div>
        </template>
      </div>
    </TaskPopover>
  </div>
</template>
