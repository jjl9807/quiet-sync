<script lang="ts">
  import { Copy, Check } from '@lucide/svelte'
  import { t } from './i18n.svelte'
  import { onDestroy } from 'svelte'
  let { value, label }: { value: string; label: string } = $props()
  let copied = $state(false)
  let failed = $state(false)
  let timer: ReturnType<typeof setTimeout>
  onDestroy(() => clearTimeout(timer))
  async function copy() {
    try {
      await navigator.clipboard.writeText(value)
      copied = true
      clearTimeout(timer)
      timer = setTimeout(() => (copied = false), 1800)
    } catch {
      failed = true
    }
  }
</script>

<button class="secondary" type="button" onclick={copy}>
  {#if copied}<Check size={16} />{t('Copied', '已复制')}{:else}<Copy size={16} />{label}{/if}
</button>
{#if failed}<input aria-label={label} readonly {value} onfocus={(e) => e.currentTarget.select()} />{/if}
