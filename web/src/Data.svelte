<script lang="ts">
  import { Archive as ArchiveIcon, FileArchive, UserRoundMinus } from '@lucide/svelte'
  import { api, type Archive } from './api'
  import { session } from './session.svelte'
  import { t, date, size } from './i18n.svelte'
  import Modal from './Modal.svelte'
  import Resource from './Resource.svelte'

  let show = $state(false),
    history = $state(false),
    busy = $state(false),
    error = $state('')
  const load = async () => (await api<{ exports: Archive[] }>('exports')).exports
  const running = (items: Archive[]) => items.some((item) => item.status === 'running')
  const states = $derived({
    running: t('Preparing…', '正在打包…'),
    expired: t('Expired', '已过期'),
    cancelled: t('Cancelled', '已取消'),
    failed: t('Failed', '失败'),
    ready: t('Ready', '已就绪'),
  })

  async function create(refresh: () => Promise<void>) {
    busy = true
    error = ''
    try {
      await api('exports', 'POST', { history, tz_offset: -new Date().getTimezoneOffset() })
      show = false
      await refresh()
    } catch (e) {
      error = await session.error(e)
    } finally {
      busy = false
    }
  }

  async function download(item: Archive, refresh: () => Promise<void>) {
    busy = true
    error = ''
    try {
      const job = await api<Archive>('exports/' + encodeURIComponent(item.id))
      if (job.url) location.assign(job.url)
      else await refresh()
    } catch (e) {
      error = await session.error(e)
    } finally {
      busy = false
    }
  }
</script>

<Resource {load} poll={running}>
  {#snippet children(items, refresh)}
    <div class="stack">
      <section>
        <h2>{t('Data export', '数据导出')}</h2>
        <div class="panel">
          <div class="row">
            <ArchiveIcon size={18} />
            <div class="grow">
              {t('All active libraries', '所有使用中的笔记库')}
              <small>{t('Notes and attachments in a ZIP archive', '包含笔记和附件的 ZIP 归档')}</small>
            </div>
            <button
              class="primary"
              disabled={busy || running(items)}
              onclick={() => {
                error = ''
                show = true
              }}
            >
              {t('Export Data', '导出数据')}
            </button>
          </div>
        </div>
      </section>
      {#if error && !show}<p role="alert">{error}</p>{/if}
      {#if items.length}
        <section>
          <h2>{t('Recent exports', '最近导出')}</h2>
          <div class="panel">
            {#each items as item (item.id)}
              <div class="row">
                <FileArchive size={18} />
                <div class="grow">
                  {date(item.created)}
                  <small>
                    {item.history
                      ? t('Includes history', '包含历史版本')
                      : t('Current files', '当前文件')}{item.bytes ? ' · ' + size(item.bytes) : ''}
                  </small>
                  {#if item.status === 'ready' && item.expires}<small>
                      {t('Expires ', '过期时间 ')}{date(item.expires)}
                    </small>{/if}
                </div>
                {#if item.status === 'ready'}
                  <button class="secondary" disabled={busy} onclick={() => download(item, refresh)}>
                    {t('Download', '下载')}
                  </button>
                {:else}<small role="status">{states[item.status]}</small>{/if}
              </div>
            {/each}
          </div>
        </section>
      {/if}
      {#if session.account!.allow_account_deletion}
        <section>
          <h2>{t('Account', '账户')}</h2>
          <div class="panel">
            <div class="row">
              <UserRoundMinus size={18} class="danger" />
              <div class="grow">
                {t('Permanent deletion', '永久注销')}<small>
                  {t('Removes your account and all synced data', '删除账户和所有同步数据')}
                </small>
              </div>
              <button
                class="link danger"
                onclick={() => session.authorize({ operation: 'delete_account' })}
              >
                {t('Delete Account', '注销账户')}
              </button>
            </div>
          </div>
        </section>
      {/if}
    </div>
    {#if show}
      <Modal
        title={t('Export Data', '导出数据')}
        {busy}
        close={() => {
          show = false
          error = ''
        }}
      >
        <label class="checkbox">
          <input type="checkbox" bind:checked={history} />{t('Include version history', '包含历史版本')}
        </label>
        {#if error}<p role="alert">{error}</p>{/if}
        <div class="actions">
          <button class="secondary" disabled={busy} onclick={() => (show = false)}>
            {t('Cancel', '取消')}
          </button>
          <button class="primary" disabled={busy} onclick={() => create(refresh)}>
            {t('Create Export', '创建导出')}
          </button>
        </div>
      </Modal>
    {/if}
  {/snippet}
</Resource>
