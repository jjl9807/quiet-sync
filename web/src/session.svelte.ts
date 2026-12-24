import { api, ApiError, type Account, type Identity, type Methods } from './api'
import { message, t } from './i18n.svelte'

export const sections = ['profile', 'security', 'devices', 'storage', 'data'] as const
export type Section = (typeof sections)[number]
export type Action =
  | { operation: 'pair' | 'rotate_key' | 'delete_account' }
  | { operation: 'bind'; provider: string }
  | { operation: 'unbind'; identity: Identity }

type Request =
  { action: 'login' } | { action: 'bind' } | { action: 'reauth'; operation: Action['operation'] }
type ReturnTo = { download: boolean; section: Section; user?: string; action?: Action; created: number }
const returnKey = 'quiet-sync-return'
const channel = typeof BroadcastChannel !== 'undefined' ? new BroadcastChannel('quiet-sync') : null

function section(): Section {
  return sections.find((p) => location.hash === '#' + p) ?? 'profile'
}

class SessionState {
  account = $state<Account | null>(null)
  methods = $state<Methods>({ password: false, registration: false, providers: [] })
  page = $state<Section>(section())
  loading = $state(true)
  failed = $state(false)
  alert = $state('')
  status = $state('')
  verify = $state<Action>()
  verified = $state(false)
  download = location.search === '?download=1'
  get local() {
    return Boolean(this.methods.password && this.account?.username)
  }
  get bound() {
    return this.methods.providers.filter((p) =>
      this.account?.identities.some((i) => i.provider === p.id),
    )
  }

  authorize(action: Action) {
    this.verified = false
    this.verify = action
  }

  reset(notice = '') {
    this.account = null
    this.verify = undefined
    this.verified = false
    this.page = 'profile'
    this.download = false
    sessionStorage.removeItem(returnKey)
    this.status = notice
    this.alert = ''
    history.replaceState(null, '', '/')
    channel?.postMessage('changed')
  }

  async logout() {
    try {
      await api('auth/logout', 'POST')
      this.reset()
    } catch (error) {
      if (error instanceof ApiError && error.status === 401) this.reset()
      else this.alert = message(error)
    }
  }

  async refresh() {
    const next = await api<Account>('account')
    if (this.account && this.account.id !== next.id) {
      location.replace('/')
      return
    }
    this.account = next
  }

  async error(error: unknown, password = false) {
    if (error instanceof ApiError && error.status === 401) {
      if (password) {
        try {
          await this.refresh()
          return t('Incorrect password.', '密码错误。')
        } catch (check) {
          if (!(check instanceof ApiError && check.status === 401)) return message(check)
        }
      }
      this.reset()
      this.alert = message(error)
    }
    return message(error)
  }

  async external(provider: string, request: Request, action?: Action) {
    const next = await api<{ url: string }>(
      'auth/start/' + encodeURIComponent(provider),
      'POST',
      request,
    )
    const info: ReturnTo = {
      section: this.page,
      download: this.download,
      user: this.account?.id,
      action,
      created: Date.now(),
    }
    sessionStorage.setItem(returnKey, JSON.stringify(info))
    location.assign(next.url)
  }

  async signedIn() {
    await this.refresh()
    channel?.postMessage('changed')
    if (this.download) location.replace('/exports/download')
    else history.replaceState(null, '', '/#' + this.page)
  }

  async init() {
    this.failed = false
    this.loading = true
    try {
      this.methods = await api<Methods>('auth/methods')
      try {
        await this.refresh()
      } catch (error) {
        if (!(error instanceof ApiError && error.status === 401)) throw error
        this.account = null
      }

      if (location.pathname === '/auth/complete' || location.pathname === '/auth/failed') {
        const saved = sessionStorage.getItem(returnKey)
        sessionStorage.removeItem(returnKey)
        const flow: ReturnTo | null = saved ? JSON.parse(saved) : null
        if (flow && sections.includes(flow.section)) this.page = flow.section
        this.download = Boolean(flow?.download)
        if (
          location.pathname === '/auth/failed' ||
          !this.account ||
          (flow?.user && flow.user !== this.account.id)
        ) {
          this.alert = t('Could not verify your identity. Please try again.', '身份验证失败，请重试。')
        } else if (flow?.action && flow.user && Date.now() - flow.created < 300_000) {
          // Require an explicit confirmation after the external round trip.
          this.verified = true
          this.verify = flow.action
        } else if (!flow?.user) channel?.postMessage('changed')
        history.replaceState(
          null,
          '',
          this.account ? '/#' + this.page : this.download ? '/?download=1' : '/',
        )
      }
      if (this.account && this.download && !this.alert) location.replace('/exports/download')
    } catch {
      this.failed = true
    } finally {
      this.loading = false
    }
  }
}

export const session = new SessionState()
if (channel) channel.onmessage = () => location.reload()
window.addEventListener('pageshow', (e) => {
  if (e.persisted) location.reload()
})
window.addEventListener('hashchange', () => {
  session.page = section()
  session.alert = ''
  session.status = ''
  session.verify = undefined
})
