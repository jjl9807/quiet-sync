<script lang="ts">
  import { ShieldCheck, KeyRound, Link2 } from '@lucide/svelte'
  import { api } from './api'
  import { session } from './session.svelte'
  import { t } from './i18n.svelte'
  import Password from './Password.svelte'
  import Modal from './Modal.svelte'

  const account = $derived(session.account!)
  const canRemove = $derived(session.local || account.identities.length > 1)
  let changing = $state(false),
    busy = $state(false)
  let current = $state(''),
    password = $state(''),
    confirm = $state(''),
    error = $state('')
  function close() {
    changing = false
    current = password = confirm = error = ''
  }

  async function change() {
    if (password !== confirm) {
      error = t('Passwords do not match.', '两次输入的密码不一致。')
      return
    }
    busy = true
    error = ''
    try {
      await api('account/password', 'POST', { old_password: current, new_password: password })
      session.reset(t('Password changed. Sign in again.', '密码已修改，请重新登录。'))
    } catch (e) {
      error = await session.error(e, true)
    } finally {
      busy = false
    }
  }
</script>

<div class="stack">
  {#if session.local}
    <section>
      <h2>{t('Password', '密码')}</h2>
      <div class="panel">
        <div class="row">
          <KeyRound size={18} />
          <div class="grow">{account.username}</div>
          <button class="secondary" onclick={() => (changing = true)}>
            {t('Change Password', '修改密码')}
          </button>
        </div>
      </div>
    </section>
  {/if}
  {#if session.methods.providers.length}
    <section>
      <h2>{t('Connected accounts', '关联账户')}</h2>
      <div class="panel">
        {#each account.identities as identity}
          <div class="row">
            <ShieldCheck size={18} />
            <div class="grow">
              {session.methods.providers.find((p) => p.id === identity.provider)?.name ||
                identity.provider}
              <small>{identity.subject}</small>
            </div>
            {#if canRemove}
              <button
                class="link danger"
                onclick={() => session.authorize({ operation: 'unbind', identity })}
              >
                {t('Disconnect', '解除关联')}
              </button>
            {/if}
          </div>
        {:else}
          <p class="empty">{t('No connected accounts', '暂无关联账户')}</p>
        {/each}
      </div>
    </section>
    <section>
      <h2>{t('Add a sign-in method', '添加登录方式')}</h2>
      <div class="panel">
        {#each session.methods.providers as provider}
          <div class="row">
            <Link2 size={18} />
            <div class="grow">{provider.name}</div>
            <button
              class="secondary"
              onclick={() => session.authorize({ operation: 'bind', provider: provider.id })}
            >
              {t('Connect', '关联')}
            </button>
          </div>
        {/each}
      </div>
    </section>
  {/if}
</div>

{#if changing}
  <Modal title={t('Change Password', '修改密码')} {busy} {close}>
    <form
      class="modal-form"
      onsubmit={(e) => {
        e.preventDefault()
        change()
      }}
    >
      <Password bind:value={current} label={t('Current password', '当前密码')} />
      <Password bind:value={password} fresh label={t('New password', '新密码')} />
      <Password bind:value={confirm} fresh label={t('Confirm new password', '确认新密码')} />
      <p>
        {t(
          'Changing your password signs you out of all browsers.',
          '修改密码后，所有浏览器都需要重新登录。',
        )}
      </p>
      {#if error}<p role="alert">{error}</p>{/if}
      <div class="actions">
        <button class="primary" disabled={busy}>{t('Change Password', '修改密码')}</button>
      </div>
    </form>
  </Modal>
{/if}
