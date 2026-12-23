<script setup lang="ts">
import { computed, nextTick, onUnmounted, ref } from 'vue'
import { post } from './api'
import { encodeQr, qrSvgPath } from './qr'

const props = withDefaults(defineProps<{
  value: string
  passcode?: string
  placement?: 'right' | 'top'
}>(), {
  placement: 'right',
})

const anchor = ref<HTMLElement>()
const card = ref<HTMLElement>()
const open = ref(false)
const modal = ref(false)
const pos = ref({ left: 0, top: 0 })
const ticket = ref('')
let showTimer = 0
let hideTimer = 0
let refreshTimer = 0
let requestId = 0

const qrContent = computed(() => {
  if (!props.value) return ''
  if (!ticket.value) return props.value
  return `${props.value.replace(/\/+$/, '')}/#qr=${ticket.value}`
})
const matrix = computed(() => (qrContent.value ? encodeQr(qrContent.value) : null))
const pathData = computed(() => (matrix.value ? qrSvgPath(matrix.value) : ''))
const viewBox = computed(() => {
  const s = matrix.value?.size ?? 25
  return `-2 -2 ${s + 4} ${s + 4}`
})
const displayUrl = computed(() => props.value.replace(/^https?:\/\//, ''))

function isCompactTouch() {
  return window.matchMedia('(max-width: 760px), (hover: none)').matches
}

function clearTimers() {
  window.clearTimeout(showTimer)
  window.clearTimeout(hideTimer)
  window.clearTimeout(refreshTimer)
}

function closeNow() {
  requestId++
  clearTimers()
  open.value = false
  modal.value = false
  ticket.value = ''
}

function updatePosition() {
  if (!anchor.value || !card.value) return
  const rect = anchor.value.getBoundingClientRect()
  const cw = card.value.offsetWidth
  const ch = card.value.offsetHeight
  const margin = 12
  let left = 0
  let top = 0
  if (props.placement === 'right') {
    left = rect.right + 10
    top = rect.bottom - ch
    if (left + cw > window.innerWidth - margin) {
      left = Math.max(margin, rect.left - cw - 10)
    }
  } else {
    left = rect.right - cw
    top = rect.top - ch - 10
    if (top < margin) {
      top = rect.bottom + 10
    }
  }
  left = Math.max(margin, Math.min(window.innerWidth - cw - margin, left))
  top = Math.max(margin, Math.min(window.innerHeight - ch - margin, top))
  pos.value = { left, top }
}

async function fetchTicket(id: number) {
  if (!props.passcode) {
    ticket.value = ''
    return
  }
  try {
    const result = await post('/qr-ticket', {})
    if (id !== requestId) return
    ticket.value = result.ticket
    const refreshDelay = Math.max(15, (result.expires_in_seconds || 120) - 15) * 1000
    window.clearTimeout(refreshTimer)
    refreshTimer = window.setTimeout(() => {
      if (open.value) void fetchTicket(id)
    }, refreshDelay)
  } catch {
    if (id === requestId) ticket.value = ''
  }
}

async function openNow(asModal: boolean) {
  if (!props.value) return
  const id = ++requestId
  await fetchTicket(id)
  if (id !== requestId) return
  modal.value = asModal
  open.value = true
  if (!asModal) {
    await nextTick()
    updatePosition()
  }
}

function scheduleOpen() {
  if (!props.value || isCompactTouch()) return
  window.clearTimeout(hideTimer)
  if (open.value) return
  showTimer = window.setTimeout(() => {
    void openNow(false)
  }, 90)
}

function scheduleClose() {
  if (modal.value || isCompactTouch()) return
  window.clearTimeout(showTimer)
  hideTimer = window.setTimeout(closeNow, 140)
}

function onAnchorClick() {
  if (!isCompactTouch()) return
  if (open.value) closeNow()
  else void openNow(true)
}

function onKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape') closeNow()
}

onUnmounted(closeNow)
</script>

<template>
  <span
    ref="anchor"
    class="qr-anchor"
    @click="onAnchorClick"
    @mouseenter="scheduleOpen"
    @mouseleave="scheduleClose"
    @focusin="scheduleOpen"
    @focusout="scheduleClose"
    @keydown="onKeydown"
  >
    <slot />
  </span>
  <Teleport to="body">
    <Transition name="qr-pop">
      <div
        v-if="open && matrix && modal"
        class="qr-backdrop"
        role="dialog"
        aria-modal="true"
        aria-label="手机管理页二维码"
        @click.self="closeNow"
        @keydown="onKeydown"
      >
        <div class="qr-sheet">
          <div class="qr-section-scan">
            <div class="qr-frame qr-frame-lg">
              <svg class="qr-svg qr-svg-lg" :viewBox="viewBox" shape-rendering="crispEdges" aria-hidden="true">
                <path :d="pathData" fill="#111318" />
              </svg>
            </div>
            <div class="qr-scan-text">
              <strong>{{ ticket ? '扫码免密登录' : '扫码打开管理页' }}</strong>
              <span v-if="ticket" class="muted">2 分钟内单次有效</span>
            </div>
          </div>
          <div class="qr-manual">
            <span class="qr-manual-head">浏览器手动打开</span>
            <div class="qr-manual-row">
              <span class="muted">地址</span>
              <code class="qr-url">{{ displayUrl }}</code>
            </div>
            <div v-if="passcode" class="qr-manual-row">
              <span class="muted">密码</span>
              <code class="qr-pin">{{ passcode }}</code>
            </div>
          </div>
          <button type="button" class="btn full" @click="closeNow">关闭</button>
        </div>
      </div>
      <div
        v-else-if="open && matrix"
        ref="card"
        class="qr-popover"
        :style="{ left: `${pos.left}px`, top: `${pos.top}px` }"
        role="tooltip"
        @mouseenter="scheduleOpen"
        @mouseleave="scheduleClose"
      >
        <div class="qr-section-scan">
          <div class="qr-frame">
            <svg class="qr-svg" :viewBox="viewBox" shape-rendering="crispEdges" aria-hidden="true">
              <path :d="pathData" fill="#111318" />
            </svg>
          </div>
          <div class="qr-scan-text">
            <strong>{{ ticket ? '扫码免密登录' : '扫码打开管理页' }}</strong>
            <span v-if="ticket" class="muted">2 分钟内单次有效</span>
          </div>
        </div>
        <div class="qr-manual">
          <span class="qr-manual-head">浏览器手动打开</span>
          <div class="qr-manual-row">
            <span class="muted">地址</span>
            <code class="qr-url">{{ displayUrl }}</code>
          </div>
          <div v-if="passcode" class="qr-manual-row">
            <span class="muted">密码</span>
            <code class="qr-pin">{{ passcode }}</code>
          </div>
        </div>
      </div>
    </Transition>
  </Teleport>
</template>
