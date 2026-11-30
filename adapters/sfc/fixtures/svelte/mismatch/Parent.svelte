<script lang="ts">
  import Child from '../valid/Child.svelte'
</script>

<!-- prop mismatch: `count` must be a number and required `label` is missing -->
<Child count="three" />
