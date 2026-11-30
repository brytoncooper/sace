<script setup lang="ts">
import Child from '../valid/Child.vue'
</script>

<template>
  <!-- prop mismatch: `count` must be a number and required `label` is missing -->
  <Child count="three" />
</template>
