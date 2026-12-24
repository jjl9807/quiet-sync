<script lang="ts">
  import { Folder, Trash2, RefreshCw } from '@lucide/svelte'
  import { api, type Library, type Space } from './api'
  import { session } from './session.svelte'
  import { t, date, size } from './i18n.svelte'
  import Modal from './Modal.svelte'
  import Resource from './Resource.svelte'

  const load = () => api<Space>('space/overview')
  let target = $state<Library>(),
    busy = $state(false),
    error = $state('')
  const remove = $derived(
    target?.purge_at ? t('Delete Permanently', '永久删除') : t('Move to Trash', '移到回收站'),
  )
  async function change(lib: Library, refresh: () => Promise<void>, restore = false) {
    busy = true
    error = ''
    try {
      const suffix = restore ? '/undelete' : lib.purge_at ? '/purge' : ''
      await api('libraries/' + encodeURIComponent(lib.id) + suffix, suffix ? 'POST' : 'DELETE')
      target = undefined
      await refresh()
    } catch (e) {
      error = await session.error(e)
    } finally {
      busy = false
    }
  }
</script>

<Resource {load}>
  {#snippet children(data, refresh)}
    {const usage = $derived(data.usage)}
    {const used = $derived(usage.current + usage.history)}
    {const parts = $derived([
      { name: t('Current', '当前版本'), bytes: usage.current, color: 'var(--primary)' },
      {
        name: t('History & trash', '历史与回收站'),
        bytes: usage.history - usage.pending,
        color: 'var(--ring)',
      },
      { name: t('Pending', '待提交'), bytes: usage.pending, color: 'var(--pending)' },
    ])}
    <div class="stack">
      <div class="panel usage">
        <div class="group-title">
          <div class="grow"><strong>{size(used)}</strong> {t('used', '已用')}</div>
          <span>
            {usage.quota === null ? t('Unlimited', '不限额') : t('Quota ', '配额 ') + size(usage.quota)}
          </span>
          <button class="icon" aria-label={t('Refresh', '刷新')} onclick={refresh}>
            <RefreshCw size={16} />
          </button>
        </div>
        {#if used || usage.quota !== null}
          <div class="meter" aria-hidden="true">
            {#each parts as part}
              <div
                style:background={part.color}
                style:width={(part.bytes * 100) / Math.max(1, usage.quota ?? 0, used) + '%'}
              ></div>
            {/each}
          </div>
        {/if}
        <div class="legend">
          {#each parts as part}
            <div><i style:background={part.color}></i>{part.name}<small>{size(part.bytes)}</small></div>
          {/each}
        </div>
      </div>
      {#if error && !target}<p role="alert">{error}</p>{/if}
      {#each [data.active, data.trash] as items, index}
        <section>
          <h2>{index ? t('Trash', '回收站') : t('Libraries', '笔记库')}</h2>
          <div class="panel">
            {#each items as lib (lib.id)}
              <div class="row library">
                <Folder size={18} />
                <div class="grow">
                  {lib.name}<small>
                    {size(lib.bytes)} · {t(
                      lib.files === 1 ? '1 file' : lib.files + ' files',
                      lib.files + ' 个文件',
                    )}
                  </small>
                  {#if lib.purge_at}<small>{t('Deletes ', '清除时间 ')}{date(lib.purge_at)}</small>{/if}
                </div>
                {#if lib.purge_at}<button
                    class="link"
                    disabled={busy}
                    onclick={() => change(lib, refresh, true)}
                  >
                    {t('Restore', '恢复')}
                  </button>{/if}
                <button
                  class="icon danger"
                  disabled={busy}
                  aria-label={(lib.purge_at
                    ? t('Delete Permanently', '永久删除')
                    : t('Move to Trash', '移到回收站')) +
                    ' · ' +
                    lib.name}
                  onclick={() => {
                    target = lib
                    error = ''
                  }}
                >
                  <Trash2 size={18} />
                </button>
              </div>
            {:else}
              <div class="empty small">
                {index
                  ? t('Trash is empty', '回收站为空')
                  : t('No synced libraries', '暂无同步的笔记库')}
              </div>
            {/each}
          </div>
        </section>
      {/each}
    </div>
    {#if target}
      <Modal
        title={remove}
        close={() => {
          target = undefined
          error = ''
        }}
        {busy}
      >
        <p>
          {target.purge_at
            ? t(
                'Permanently delete “' +
                  target.name +
                  '” and its entire history? This cannot be undone.',
                '永久删除“' + target.name + '”及其所有历史版本？此操作无法撤销。',
              )
            : t(
                'Move “' + target.name + '” to the trash? Sync will stop on all devices.',
                '将“' + target.name + '”移到回收站？所有设备都将停止同步这个笔记库。',
              )}
        </p>
        {#if error}<p role="alert">{error}</p>{/if}
        <div class="actions">
          <button class="secondary" disabled={busy} onclick={() => (target = undefined)}>
            {t('Cancel', '取消')}
          </button>
          <button class="primary destructive" disabled={busy} onclick={() => change(target!, refresh)}>
            {remove}
          </button>
        </div>
      </Modal>
    {/if}
  {/snippet}
</Resource>
