<script setup lang="ts">
import { computed } from 'vue'

export interface Props {
  label: string
  count: number
  tone?: 'info' | 'warn'
}

const props = withDefaults(defineProps<Props>(), { tone: 'info' })

const emit = defineEmits<{
  (e: 'select', id: number): void
}>()

function formatLabel(label: string): string {
  return label.trim().toUpperCase()
}

function nextCount(count: number): number {
  return count + 1
}

const shown = computed(() => `${formatLabel(props.label)} (${nextCount(props.count)})`)

function onClick(): void {
  emit('select', props.count)
}
</script>

<template>
  <button class="child" :data-tone="props.tone" @click="onClick">
    <slot name="icon" />
    {{ shown }}
    <slot />
  </button>
</template>

<style scoped>
.child {
  padding: 4px 8px;
  border-radius: 4px;
}
.child[data-tone='warn'] {
  color: #b45309;
}
</style>
