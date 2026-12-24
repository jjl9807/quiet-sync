<script lang="ts">
  import {
    Laptop,
    Smartphone,
    Tablet,
    Globe,
    KeyRound,
    Plus,
    ChevronRight,
    MonitorSmartphone,
    RefreshCw,
  } from '@lucide/svelte'
  import { api, type DeviceList } from './api'
  import { t, date } from './i18n.svelte'
  import { session } from './session.svelte'
  import Resource from './Resource.svelte'
  import Modal from './Modal.svelte'

  let target = $state<{ label: string; path: string; name?: string }>()
  let busy = $state(false),
    error = $state('')
  const load = () => api<DeviceList>('devices')
  function revoke(path: string, label: string, name?: string) {
    error = ''
    target = { label, path, name }
  }
  async function confirm(refresh: () => Promise<void>) {
    if (!target) return
    busy = true
    try {
      await api(target.path, 'DELETE')
      target = undefined
      await refresh()
    } catch (e) {
      error = await session.error(e)
    } finally {
      busy = false
    }
  }

  function deviceIcon(platform: string) {
    if (/ios|android|phone/i.test(platform)) return Smartphone
    if (/tablet|ipad/i.test(platform)) return Tablet
    if (/web/i.test(platform)) return Globe
    return Laptop
  }
</script>

<Resource {load}>
  {#snippet children(list, refresh)}
    <div class="stack">
      <section>
        <div class="group-title">
          <h2>{t('Connected devices', '已连接的设备')}</h2>
          <button class="icon" aria-label={t('Refresh', '刷新')} onclick={refresh}>
            <RefreshCw size={16} />
          </button>
          <button class="primary" onclick={() => session.authorize({ operation: 'pair' })}>
            <Plus size={17} />{t('Pair Device', '配对设备')}
          </button>
        </div>
        <div class="panel">
          {#each list.devices as device (device.device_id)}
            {const Icon = $derived(deviceIcon(device.platform))}
            {const name = $derived(device.device_name || device.device_id)}
            <details>
              <summary class="row">
                <Icon size={18} />
                <div class="grow">
                  {name}<small>
                    {device.platform} · {t('Last active ', '上次活跃 ')}{date(device.last_seen)}
                  </small>
                </div>
                <small>
                  {t(
                    device.sessions === 1 ? '1 session' : device.sessions + ' sessions',
                    device.sessions + ' 个会话',
                  )}
                </small>
                <ChevronRight size={16} />
              </summary>
              {#each list.sessions.filter((item) => item.device_id === device.device_id) as item}
                <div class="row inset">
                  <div class="grow">
                    {item.device_name || item.platform}
                    {item.app_version}
                    <small>{t('Signed in ', '登录时间 ')}{date(item.created)}</small>
                    <small>{t('Last active ', '上次活跃 ')}{date(item.last_seen)}</small>
                  </div>
                  <button
                    class="link danger"
                    onclick={() =>
                      revoke(
                        'sessions/' + encodeURIComponent(item.id),
                        t('Revoke Session', '撤销会话'),
                        name,
                      )}
                  >
                    {t('Revoke Session', '撤销会话')}
                  </button>
                </div>
              {/each}
              <div class="row inset">
                <button
                  class="link danger"
                  onclick={() =>
                    revoke(
                      'devices/' + encodeURIComponent(device.device_id),
                      t('Remove Device', '移除设备'),
                      name,
                    )}
                >
                  {t('Remove Device', '移除设备')}
                </button>
              </div>
            </details>
          {:else}
            <div class="empty">
              <MonitorSmartphone size={38} strokeWidth={1.4} />{t('No devices paired', '暂无已配对设备')}
            </div>
          {/each}
        </div>
        {#if list.devices.length}
          <button
            class="link danger below"
            onclick={() => revoke('devices', t('Sign Out All Devices', '断开所有设备'))}
          >
            {t('Sign Out All Devices', '断开所有设备')}
          </button>
        {/if}
      </section>
      <section>
        <h2>{t('Personal key', '个人密钥')}</h2>
        <div class="panel">
          <div class="row">
            <KeyRound size={18} />
            <div class="grow">
              {session.account!.key_rotated_at
                ? t('Last rotated', '上次轮换')
                : t('No key created', '尚未创建密钥')}
              {#if session.account!.key_rotated_at}<small>
                  {date(session.account!.key_rotated_at)}
                </small>{/if}
            </div>
            <button class="secondary" onclick={() => session.authorize({ operation: 'rotate_key' })}>
              {session.account!.key_rotated_at
                ? t('Rotate Key', '轮换密钥')
                : t('Create Key', '创建密钥')}
            </button>
          </div>
        </div>
      </section>
    </div>
    {#if target}
      <Modal title={target.label} close={() => (target = undefined)} {busy}>
        <p>
          {target.name
            ? t('End access for ' + target.name + '?', '确认撤销“' + target.name + '”的访问权限？')
            : t(
                'Disconnect every paired device? Your web session will stay active.',
                '断开所有已配对设备？网页将保持登录。',
              )}
        </p>
        {#if error}<p role="alert">{error}</p>{/if}
        <div class="actions">
          <button class="secondary" disabled={busy} onclick={() => (target = undefined)}>
            {t('Cancel', '取消')}
          </button>
          <button class="primary destructive" disabled={busy} onclick={() => confirm(refresh)}>
            {target.label}
          </button>
        </div>
      </Modal>
    {/if}
  {/snippet}
</Resource>
