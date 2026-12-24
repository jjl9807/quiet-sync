<script lang="ts">
  import { onMount } from 'svelte'
  import { CircleUserRound, ShieldCheck, Laptop, HardDrive, FolderDown, LogOut } from '@lucide/svelte'
  import { locale, setLanguage, t } from './i18n.svelte'
  import { session, sections } from './session.svelte'
  import Login from './Login.svelte'
  import Language from './Language.svelte'
  import PairLink from './PairLink.svelte'
  import Profile from './Profile.svelte'
  import Security from './Security.svelte'
  import Devices from './Devices.svelte'
  import Storage from './Storage.svelte'
  import Data from './Data.svelte'
  import Avatar from './Avatar.svelte'
  import Authorize from './Authorize.svelte'

  const pairing = location.pathname === '/pair'
  const pages = $derived({
    profile: {
      icon: CircleUserRound,
      title: t('Profile', '个人资料'),
      short: t('Profile', '资料'),
      component: Profile,
    },
    security: {
      icon: ShieldCheck,
      title: t('Sign-In & Security', '登录与安全'),
      short: t('Security', '安全'),
      component: Security,
    },
    devices: {
      icon: Laptop,
      title: t('Devices', '设备与配对'),
      short: t('Devices', '设备'),
      component: Devices,
    },
    storage: {
      icon: HardDrive,
      title: t('Storage', '存储与笔记库'),
      short: t('Storage', '存储'),
      component: Storage,
    },
    data: {
      icon: FolderDown,
      title: t('Data & Privacy', '数据与隐私'),
      short: t('Data', '数据'),
      component: Data,
    },
  })
  const active = $derived(pages[session.page])
  let revision = $state(0)
  onMount(() => {
    setLanguage(locale.language)
    if (!pairing) session.init()
  })
</script>

<svelte:head><title>{session.account ? active.title + ' · ' : ''}Quiet Sync</title></svelte:head>

{#if !pairing && session.loading}
  <main class="guest">
    <div class="spinner" role="status" aria-label={t('Loading', '加载中')}></div>
  </main>
{:else if pairing || !session.account}
  <div class="scene" aria-hidden="true"></div>
  <div class="language-corner"><Language /></div>
  <main class="guest">
    {#if pairing}
      <PairLink />
    {:else if session.failed}
      <section class="auth-card">
        <img class="app-icon" src="/favicon.svg" alt="" width="48" height="48" />
        <h1>Quiet Sync</h1>
        <p role="alert">{t('Could not load your account.', '无法加载账户信息。')}</p>
        <button class="primary" onclick={() => session.init()}>{t('Retry', '重试')}</button>
      </section>
    {:else}<Login />{/if}
  </main>
{:else}
  <div class="workspace">
    <aside>
      <div class="brand"><img src="/favicon.svg" width="24" height="24" alt="" />Quiet Sync</div>
      <nav aria-label={t('Account', '账户')}>
        {#each sections as id}
          {const page = $derived(pages[id])}
          <a
            href={'#' + id}
            aria-label={page.title}
            aria-current={session.page === id ? 'page' : undefined}
          >
            <page.icon size={18} />
            <span class="full">{page.title}</span>
            <span class="short">{page.short}</span>
          </a>
        {/each}
      </nav>
      <div class="user">
        <Avatar />
        <div class="grow">
          <span>
            {session.account.name ||
              session.account.username ||
              session.account.email ||
              t('Account', '账户')}
          </span>
          {#if session.account.email && (session.account.name || session.account.username)}
            <small>{session.account.email}</small>
          {/if}
        </div>
        <button
          class="icon"
          aria-label={t('Sign Out', '退出登录')}
          title={t('Sign Out', '退出登录')}
          onclick={() => session.logout()}
        >
          <LogOut size={18} />
        </button>
      </div>
    </aside>
    <main class="settings">
      <header>
        <h1>{active.title}</h1>
        <Language />
      </header>
      {#if session.alert}<p role="alert">{session.alert}</p>{/if}
      {#key session.page + revision}
        <active.component />
      {/key}
    </main>
  </div>
  {#if session.verify}
    <Authorize action={session.verify} done={() => revision++} />
  {/if}
{/if}
