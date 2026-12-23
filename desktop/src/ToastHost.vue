<script setup lang="ts">
import { dismissToast, toasts } from './toast'
</script>

<template>
  <Teleport to="body">
    <div class="toast-host" aria-live="polite" aria-atomic="false">
      <TransitionGroup name="toast">
        <button
          v-for="item in toasts"
          :key="item.id"
          type="button"
          class="toast-item"
          :class="`toast-${item.kind}`"
          role="status"
          @click="dismissToast(item.id)"
        >
          <span class="toast-dot" aria-hidden="true"></span>
          <span>{{ item.text }}</span>
        </button>
      </TransitionGroup>
    </div>
  </Teleport>
</template>
