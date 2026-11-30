<script lang="ts">
  import Child from './Child.svelte'

  let total = $state(3)

  function onSelect(id: number): void {
    total = id + 1
  }
</script>

<section class="parent">
  <Child label="Apples" count={total} tone="warn" onselect={onSelect}>
    {#snippet icon()}<span aria-hidden="true">*</span>{/snippet}
  </Child>
</section>

<style>
  .parent {
    display: flex;
    gap: 8px;
  }
</style>
