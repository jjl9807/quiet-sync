<script lang="ts">
  import { t } from './i18n.svelte'
  import Copy from './Copy.svelte'
  const link = location.href
  const valid = /^#q[pk]_[A-Za-z0-9_-]+$/.test(location.hash)
  history.replaceState(null, '', '/pair')
</script>

<section class="auth-card">
  <img class="app-icon" src="/favicon.svg" alt="" width="48" height="48" />
  <h1>Quiet Sync</h1>
  {#if valid}
    <p>
      {t(
        'Paste the pairing link into Quiet on the device you want to connect.',
        '将配对链接粘贴到要连接的设备上的 Quiet 中。',
      )}
    </p>
    <Copy value={link} label={t('Copy Pairing Link', '复制配对链接')} />
  {:else}
    <p>{t('Open the complete pairing link in Quiet.', '请在 Quiet 中打开完整的配对链接。')}</p>
  {/if}
  <a class="link alternate" href="/">{t('Go to Account', '前往账户')}</a>
</section>
