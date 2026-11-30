<script setup lang="ts">
import { ref } from 'vue'
import Child from './Child.vue'

const total = ref(3)

function onSelect(id: number): void {
  total.value = id + 1
}
</script>

<template>
  <section class="parent">
    <Child label="Apples" :count="total" tone="warn" @select="onSelect">
      <template #icon><span aria-hidden="true">*</span></template>
      fresh
    </Child>
  </section>
</template>

<style>
.parent {
  display: flex;
  gap: 8px;
}
</style>
