<script lang="ts">
  import { untrack } from 'svelte'
  import { api } from './api'
  import { session } from './session.svelte'
  import { t } from './i18n.svelte'
  import Avatar from './Avatar.svelte'
  const user = $derived(session.account!)
  let name = $state(untrack(() => user.name))
  let email = $state(untrack(() => user.email || ''))
  let picture = $state(untrack(() => user.picture || ''))
  let busy = $state(false),
    error = $state(''),
    saved = $state(false)
  const dirty = $derived(
    name !== user.name || email !== (user.email || '') || picture !== (user.picture || ''),
  )
  async function save() {
    busy = true
    error = ''
    try {
      await api('account', 'PATCH', { name, email, picture })
      await session.refresh()
      saved = true
    } catch (e) {
      error = await session.error(e)
    } finally {
      busy = false
    }
  }
</script>

<form
  class="stack"
  onsubmit={(e) => {
    e.preventDefault()
    save()
  }}
  oninput={() => (saved = false)}
>
  <div class="panel">
    <div class="row identity">
      <Avatar large />
      <div class="grow">
        <h2>{user.name || user.username || t('Your account', '你的账户')}</h2>
        {#if user.username}<span>@{user.username}</span>{:else if user.email}<span>
            {user.email}
          </span>{/if}
      </div>
    </div>
    <label class="row form-row">
      <span>{t('Display name', '显示名称')}</span><input
        autocomplete="name"
        bind:value={name}
        disabled={busy}
      />
    </label>
    <label class="row form-row">
      <span>{t('Email', '邮箱')}</span><input
        type="email"
        autocomplete="email"
        bind:value={email}
        placeholder={t('Optional', '选填')}
        disabled={busy}
      />
    </label>
    <label class="row form-row">
      <span>{t('Picture URL', '头像网址')}</span><input
        type="url"
        pattern="https://.+"
        placeholder="https://"
        bind:value={picture}
        disabled={busy}
      />
    </label>
  </div>
  {#if error}<p role="alert">{error}</p>{/if}
  <div class="actions">
    {#if saved && !dirty}<span role="status">{t('Changes saved', '已保存')}</span>{/if}
    <button class="primary" disabled={busy || !dirty}>{t('Save Changes', '保存更改')}</button>
  </div>
</form>
