<script context="module" lang="ts">
  export const TONES = ['info', 'warn'] as const
</script>

<script lang="ts">
  import type { Snippet } from 'svelte'

  interface Props {
    label: string
    count: number
    tone?: (typeof TONES)[number]
    onselect?: (id: number) => void
    icon?: Snippet
  }

  let { label, count, tone = 'info', onselect, icon }: Props = $props()

  function formatLabel(value: string): string {
    return value.trim().toUpperCase()
  }

  function nextCount(value: number): number {
    return value + 1
  }

  const shown = $derived(`${formatLabel(label)} (${nextCount(count)})`)
</script>

{#snippet badge(text: string)}
  <span class="badge">{text}</span>
{/snippet}

<button class="child" data-tone={tone} onclick={() => onselect?.(count)}>
  {#if icon}{@render icon()}{/if}
  {@render badge(shown)}
</button>

<style>
  .child {
    padding: 4px 8px;
    border-radius: 4px;
  }
  .badge {
    font-weight: 600;
  }
</style>
