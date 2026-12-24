<script lang="ts">
  import { UserRound, Mail } from '@lucide/svelte'
  import { api, ApiError } from './api'
  import { message, t } from './i18n.svelte'
  import { session } from './session.svelte'
  import Password from './Password.svelte'
  let register = $state(false)
  let username = $state(''),
    password = $state(''),
    email = $state('')
  let busy = $state(false)
  let error = $state('')

  async function submit(provider?: string) {
    busy = true
    error = session.alert = session.status = ''
    try {
      if (provider) {
        await session.external(provider, { action: 'login' })
        return
      }
      await api(register ? 'auth/register' : 'auth/login', 'POST', {
        username,
        password,
        email: register && email ? email : undefined,
      })
      password = ''
      await session.signedIn()
    } catch (e) {
      error =
        e instanceof ApiError && e.status === 401
          ? t('Incorrect username or password.', '用户名或密码错误。')
          : e instanceof ApiError && e.status === 409
            ? t('This username is taken.', '该用户名已被使用。')
            : message(e)
      busy = false
    }
  }
</script>

<section class="auth-card" aria-label={t('Quiet Sync account', 'Quiet Sync 账户')}>
  <img class="app-icon" src="/favicon.svg" alt="" width="48" height="48" />
  <h1>{register ? t('Create Account', '创建账户') : 'Quiet Sync'}</h1>
  {#if session.download}<p class="intro">
      {t('Sign in to download your export.', '请登录以下载导出文件。')}
    </p>{/if}
  {#if session.status}<p role="status">{session.status}</p>{/if}
  {#if error || session.alert}<p role="alert">{error || session.alert}</p>{/if}
  {#if session.methods.password}
    <form
      class="auth-form"
      onsubmit={(e) => {
        e.preventDefault()
        submit()
      }}
    >
      <div class="credentials">
        <label class="field">
          <UserRound size={18} />
          <input
            autocomplete="username"
            autocapitalize="none"
            spellcheck="false"
            bind:value={username}
            aria-label={t('Username', '用户名')}
            placeholder={t('Username', '用户名')}
            required
          />
        </label>
        {#if register}
          <label class="field">
            <Mail size={18} /><input
              type="email"
              autocomplete="email"
              bind:value={email}
              aria-label={t('Email', '邮箱')}
              placeholder={t('Email (optional)', '邮箱（可选）')}
            />
          </label>
        {/if}
        {#key register}<Password bind:value={password} fresh={register} icon />{/key}
      </div>
      <button class="primary big" disabled={busy} type="submit">
        {register ? t('Create Account', '创建账户') : t('Sign In', '登录')}
      </button>
    </form>
  {/if}
  {#if !register && session.methods.providers.length}
    {#if session.methods.password}<div class="separator">{t('or', '或')}</div>{/if}
    <div class="providers">
      {#each session.methods.providers as provider}
        <button class="secondary big" disabled={busy} onclick={() => submit(provider.id)}>
          {t('Continue with ' + provider.name, '使用 ' + provider.name + ' 登录')}
        </button>
      {/each}
    </div>
  {/if}
  {#if session.methods.registration && session.methods.password}
    <button
      class="link alternate"
      disabled={busy}
      onclick={() => {
        register = !register
        password = error = session.status = session.alert = ''
      }}
    >
      {register ? t('Back to Sign In', '返回登录') : t('Create Account', '创建账户')}
    </button>
  {/if}
</section>
