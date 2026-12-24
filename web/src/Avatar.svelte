<script lang="ts">
  import { UserRound } from '@lucide/svelte'
  import { session } from './session.svelte'
  let { large = false }: { large?: boolean } = $props()
  let broken = $state('')
  const user = $derived(session.account!)
  const initial = $derived(Array.from((user.name || user.username || '').trim())[0]?.toUpperCase())
</script>

<div class={['avatar', { large }]} aria-hidden="true">
  {#if user.picture && user.picture !== broken}
    <img
      alt=""
      referrerpolicy="no-referrer"
      src={user.picture}
      onerror={(e) => (broken = e.currentTarget.getAttribute('src') || '')}
    />
  {:else if initial}{initial}{:else}<UserRound size={large ? 22 : 16} />{/if}
</div>
