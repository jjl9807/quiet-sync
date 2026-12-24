<script lang="ts">
  import { Eye, EyeOff, LockKeyhole } from '@lucide/svelte'
  import { t } from './i18n.svelte'
  let {
    value = $bindable(),
    label,
    fresh = false,
    icon = false,
  }: { value: string; label?: string; fresh?: boolean; icon?: boolean } = $props()
  const prompt = $derived(label ?? t('Password', '密码'))
  let visible = $state(false)
</script>

<div class="field">
  {#if icon}<LockKeyhole size={18} />{/if}
  <input
    bind:value
    type={visible ? 'text' : 'password'}
    aria-label={prompt}
    placeholder={prompt}
    autocomplete={fresh ? 'new-password' : 'current-password'}
    required
  />
  <button
    class="icon"
    type="button"
    aria-label={visible ? t('Hide password', '隐藏密码') : t('Show password', '显示密码')}
    onclick={() => (visible = !visible)}
  >
    {#if visible}<EyeOff size={18} />{:else}<Eye size={18} />{/if}
  </button>
</div>
