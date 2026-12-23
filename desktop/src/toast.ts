import { ref } from 'vue'

export type ToastKind = 'info' | 'success' | 'error'

export interface ToastItem {
  id: number
  text: string
  kind: ToastKind
}

export const toasts = ref<ToastItem[]>([])
let nextId = 1
const timers = new Map<number, number>()

export function dismissToast(id: number) {
  const timer = timers.get(id)
  if (timer) {
    window.clearTimeout(timer)
    timers.delete(id)
  }
  toasts.value = toasts.value.filter(item => item.id !== id)
}

export function showToast(raw: string, kind: ToastKind = 'info') {
  const text = raw.trim().replace(/。$/, '')
  if (!text) return
  const existing = toasts.value.find(item => item.text === text && item.kind === kind)
  if (existing) dismissToast(existing.id)
  const id = nextId++
  toasts.value = [...toasts.value.slice(-2), { id, text, kind }]
  const delay = kind === 'error' ? 4500 : 2600
  timers.set(id, window.setTimeout(() => dismissToast(id), delay))
}
