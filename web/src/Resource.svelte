<script lang="ts" generics="T">
  import { onMount, type Snippet } from 'svelte'
  import { session } from './session.svelte'
  import { t } from './i18n.svelte'
  let {
    load,
    children,
    poll,
  }: {
    load: () => Promise<T>
    children: Snippet<[T, () => Promise<void>]>
    poll?: (value: T) => boolean
  } = $props()
  let data = $state.raw<T>()
  let error = $state('')
  let generation = 0
  let timer: ReturnType<typeof setTimeout>

  async function refresh() {
    const count = ++generation
    clearTimeout(timer)
    error = ''
    try {
      const result = await load()
      if (count !== generation) return
      data = result
      if (poll?.(result)) timer = setTimeout(refresh, 2500)
    } catch (e) {
      if (count === generation) error = await session.error(e)
    }
  }

  onMount(() => {
    refresh()
    return () => {
      generation++
      clearTimeout(timer)
    }
  })
</script>

<svelte:window onfocus={refresh} />
{#if error}
  <div class="row">
    <p role="alert" class="grow">{error}</p>
    <button class="secondary" onclick={refresh}>{t('Retry', '重试')}</button>
  </div>
{:else if data !== undefined}
  {@render children(data, refresh)}
{:else}
  <div class="spinner" role="status" aria-label={t('Loading', '加载中')}></div>
{/if}
