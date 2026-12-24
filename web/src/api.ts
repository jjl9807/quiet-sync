export type Provider = { id: string; name: string }
export type Methods = { password: boolean; registration: boolean; providers: Provider[] }
export type Identity = { provider: string; subject: string }
export type Account = {
  id: string
  username: string | null
  name: string
  email: string | null
  picture: string | null
  identities: Identity[]
  key_rotated_at: number | null
  allow_account_deletion: boolean
}
export type Pairing = { link: string; qr_svg: string; code?: string; expires?: number; key?: string }
export type Device = {
  device_id: string
  device_name: string
  last_seen: number
  platform: string
  sessions: number
}
export type Session = Omit<Device, 'sessions'> & {
  id: string
  kind: string
  created: number
  app_version: string
}
export type DeviceList = { devices: Device[]; sessions: Session[] }
export type Library = {
  id: string
  name: string
  files: number
  bytes: number
  updated: number
  purge_at?: number
}
export type Space = {
  active: Library[]
  trash: Library[]
  usage: { current: number; history: number; pending: number; quota: number | null }
}
export type Archive = {
  id: string
  history: boolean
  status: 'ready' | 'running' | 'expired' | 'failed' | 'cancelled'
  created: number
  expires: number | null
  bytes: number
  files: number
  url: string | null
}

export class ApiError extends Error {
  constructor(public status: number) {
    super(String(status))
  }
}

// Only the browser's same-origin session authenticates account requests.
export async function api<T = void>(
  path: string,
  method: 'GET' | 'POST' | 'PATCH' | 'DELETE' = 'GET',
  body?: object,
): Promise<T> {
  const response = await fetch('/api/' + path, {
    method,
    mode: 'same-origin',
    redirect: 'error',
    headers: method === 'GET' ? {} : { 'Content-Type': 'application/json', 'X-Quiet-Sync': '1' },
    body: body ? JSON.stringify(body) : undefined,
  })
  if (!response.ok) throw new ApiError(response.status)
  return response.json()
}
