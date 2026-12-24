<script lang="ts">
  import { api, type Pairing } from './api'
  import { session, type Action } from './session.svelte'
  import { t, date } from './i18n.svelte'
  import Copy from './Copy.svelte'
  import Password from './Password.svelte'
  import Modal from './Modal.svelte'
  let { action, done }: { action: Action; done: () => void } = $props()
  let pair = $state<Pairing>(),
    busy = $state(false),
    password = $state(''),
    error = $state('')
  let confirmed = $state(false)
  let expired = $state(false)
  const key = $derived(action.operation === 'rotate_key')
  const remove = $derived(action.operation === 'delete_account')
  const unbind = $derived(action.operation === 'unbind')
  const warning = $derived(remove || unbind || (key && session.account!.key_rotated_at !== null))
  const approve = $derived(session.verified || (!confirmed && warning))
  const title = $derived(
    {
      delete_account: t('Delete Account', '注销账户'),
      unbind: t('Disconnect', '解除关联'),
      rotate_key: session.account!.key_rotated_at
        ? t('Rotate Key', '轮换密钥')
        : t('Create Key', '创建密钥'),
      bind: t('Connect Account', '关联账户'),
      pair: t('Pair Device', '配对设备'),
    }[action.operation],
  )

  $effect(() => {
    if (!pair?.expires) return
    const until = pair.expires
    const timer = setInterval(() => {
      expired = Date.now() >= until
    }, 1000)
    return () => clearInterval(timer)
  })

  function close() {
    session.verify = undefined
    session.verified = false
    if (pair) done()
  }

  async function perform() {
    switch (action.operation) {
      case 'pair':
      case 'rotate_key':
        pair = await api<Pairing>(key ? 'pair/key' : 'pair', 'POST')
        if (key) await session.refresh()
        break
      case 'delete_account':
        await api('account', 'DELETE', { confirm: true })
        session.reset(t('Your account is being deleted.', '账户正在注销。'))
        break
      case 'unbind':
        await api('account/identities', 'DELETE', action.identity)
        await session.refresh()
        close()
        break
      case 'bind':
        await session.external(action.provider, { action: 'bind' })
        break
    }
  }

  async function verify(provider?: string) {
    if (!session.verified && !confirmed && warning) {
      confirmed = true
      return
    }
    error = ''
    busy = true
    let checking = false
    try {
      if (provider) {
        await session.external(provider, { action: 'reauth', operation: action.operation }, action)
        return
      }
      if (!session.verified) {
        checking = true
        await api('auth/reauth', 'POST', { password, operation: action.operation })
        checking = false
      }
      password = ''
      await perform()
    } catch (e) {
      if (!checking) session.verified = false
      error = await session.error(e, checking)
    } finally {
      busy = false
    }
  }
</script>

<Modal
  title={pair
    ? key
      ? t('Personal Key', '个人密钥')
      : t('Pair Device', '配对设备')
    : approve
      ? title
      : t('Verify Identity', '验证身份')}
  {busy}
  {close}
>
  {#if pair}
    <div class="pairing">
      {#if expired}
        <p role="alert">
          {t('This code has expired. Pair again for a new code.', '配对码已过期，请重新配对。')}
        </p>
      {:else}
        <img
          class="qr"
          src={'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(pair.qr_svg)}
          alt={t('Pairing QR code', '配对二维码')}
        />
        <p>
          {key
            ? t('Save this key now. It will not be shown again.', '请立即保存密钥，关闭后无法再次查看。')
            : t('Single use · Expires ', '仅限一次 · 过期时间 ') + date(pair.expires!)}
        </p>
        <input
          aria-label={key ? t('Personal key', '个人密钥') : t('Code', '配对码')}
          readonly
          value={pair.code || pair.key}
          onfocus={(e) => e.currentTarget.select()}
        />
        <div class="copy-row">
          <Copy
            label={key ? t('Copy Key', '复制密钥') : t('Copy Code', '复制配对码')}
            value={pair.key || pair.code!}
          />
          <Copy label={t('Copy Link', '复制链接')} value={pair.link} />
        </div>
      {/if}
      <button class="primary big" disabled={busy} onclick={close}>{t('Done', '完成')}</button>
    </div>
  {:else}
    <form
      class="modal-form"
      onsubmit={(e) => {
        e.preventDefault()
        verify()
      }}
    >
      {#if approve}
        {#if remove}
          <p>
            {t(
              'All libraries, history, exports and sign-in methods will be permanently removed. This cannot be undone.',
              '所有笔记库、历史版本、导出文件和登录方式都将永久删除。此操作无法撤销。',
            )}
          </p>
        {:else if action.operation === 'unbind'}
          <p>{t('Remove this sign-in method?', '确认移除此登录方式？')} {action.identity.subject}</p>
        {:else if key && session.account!.key_rotated_at}
          <p>
            {t(
              'The current key and unused codes will stop working. Paired devices will stay connected.',
              '旧密钥和未使用的配对码将立即失效。已配对设备将保持连接。',
            )}
          </p>
        {/if}
        <div class="actions">
          <button type="button" class="secondary" onclick={close} disabled={busy}>
            {t('Cancel', '取消')}
          </button>
          <button class={['primary', { destructive: remove || unbind }]} disabled={busy}>{title}</button>
        </div>
      {:else}
        {#if !session.local && !session.bound.length}
          <p>
            {t(
              'Contact your server operator to restore a sign-in method.',
              '请联系服务部署者恢复登录方式。',
            )}
          </p>
        {:else if key && !session.account!.key_rotated_at}
          <p>
            {t('Creating a key invalidates unused pairing codes.', '创建密钥会使未使用的配对码失效。')}
          </p>
        {/if}
        {#if session.local}
          <Password bind:value={password} />
          <button class="primary big" disabled={busy}>{t('Continue', '继续')}</button>
        {/if}
        {#each session.bound as provider}
          <button
            type="button"
            class="secondary big"
            disabled={busy}
            onclick={() => verify(provider.id)}
          >
            {t('Verify with ' + provider.name, '使用 ' + provider.name + ' 验证')}
          </button>
        {/each}
      {/if}
    </form>
  {/if}
  {#if error}<p role="alert">{error}</p>{/if}
</Modal>
