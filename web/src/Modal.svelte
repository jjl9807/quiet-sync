<script lang="ts">
  import { onMount, type Snippet } from 'svelte'
  import { X } from '@lucide/svelte'
  import { t } from './i18n.svelte'
  let {
    title,
    close,
    children,
    busy = false,
  }: { title: string; close: () => void; children: Snippet; busy?: boolean } = $props()
  let dialog: HTMLDialogElement
  onMount(() => {
    dialog.showModal()
    return () => dialog.close()
  })
</script>

<dialog
  bind:this={dialog}
  aria-label={title}
  oncancel={(e) => {
    e.preventDefault()
    if (!busy) close()
  }}
>
  <div class="dialog-title">
    <h2>{title}</h2>
    <button
      type="button"
      class="icon close"
      aria-label={t('Close', '关闭')}
      disabled={busy}
      onclick={close}
    >
      <X size={17} />
    </button>
  </div>
  {@render children()}
</dialog>
