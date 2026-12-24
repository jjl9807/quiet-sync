import { expect, type Page } from '@playwright/test'
import { test } from './server'

const provider = `
    [[auth.providers]]
    type = "oauth2"
    id = "team"
    name = "Team Login"
    client_id = "test"
    client_secret = "example"
    authorization_url = "https://identity.invalid/authorize"
    token_url = "https://identity.invalid/token"
    userinfo_url = "https://identity.invalid/user"
    user_id_pointer = "/id"
  `

test.use({ settings: `auth.password.enabled = false\n${provider}` })

async function cancelNextLogin(page: Page, baseURL: string) {
  // Simulate only the provider's cancel button. The server still owns the flow and handles its callback.
  await page.route(
    'https://identity.invalid/authorize?*',
    async (route) => {
      const args = new URL(route.request().url()).searchParams
      const callback = new URL(args.get('redirect_uri')!)
      expect(callback.href).toBe(`${baseURL}/auth/callback/team`)
      callback.searchParams.set('state', args.get('state')!)
      callback.searchParams.set('error', 'access_denied')
      await route.fulfill({ status: 302, headers: { Location: callback.href } })
    },
    { times: 1 },
  )
}

test('external-only login hides local credentials and handles cancellation', async ({
  page,
  baseURL,
}) => {
  await cancelNextLogin(page, baseURL!)
  await page.goto('/')
  const login = page.getByRole('button', { name: /Team Login/ })
  await expect(login).toBeVisible()
  await expect(page.getByLabel('Password')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Create Account' })).toHaveCount(0)
  await login.click()
  await expect(page.getByRole('alert')).toBeVisible()
  await expect(login).toBeVisible()
  expect((await page.request.get('/api/account')).status()).toBe(401)
})

test.describe('mixed sign-in', () => {
  test.use({ settings: `auth.password.allow_registration = true\n${provider}` })

  test('external sign-in returns to the pending export for confirmation', async ({
    page,
    request,
    baseURL,
  }) => {
    // Create the archive in a separate session so that the download starts signed out.
    const headers = { Origin: baseURL!, 'X-Quiet-Sync': '1' }
    const user = { username: 'lin', password: 'Quiet test account' }
    await expect(await request.post('/api/auth/register', { headers, data: user })).toBeOK()
    const job = await request.post('/api/exports', { headers, data: { history: false } })
    await expect(job).toBeOK()
    await expect
      .poll(async () => {
        const list = await request.get('/api/exports')
        return (await list.json()).exports[0].status
      })
      .toBe('ready')
    const detail = await request.get(`/api/exports/${(await job.json()).id}`)
    await page.goto((await detail.json()).url)
    await expect(page).toHaveURL('/?download=1')
    await expect(page.getByLabel('Password', { exact: true })).toBeVisible()
    const login = page.getByRole('button', { name: /Team Login/ })
    await cancelNextLogin(page, baseURL!)
    await login.click()
    await expect(page.getByRole('alert')).toBeVisible()
    await expect(page).toHaveURL('/?download=1')

    // Rust tests exercise the provider exchange. Simulate its successful return with a real owner session.
    await page.route('https://identity.invalid/authorize?*', async (route) => {
      const args = new URL(route.request().url()).searchParams
      expect(args.get('redirect_uri')).toBe(`${baseURL}/auth/callback/team`)
      await expect(await page.request.post('/api/auth/login', { headers, data: user })).toBeOK()
      await route.fulfill({ status: 302, headers: { Location: `${baseURL}/auth/complete` } })
    })
    await login.click()
    await expect(page).toHaveURL('/exports/download')
    const saved = page.waitForEvent('download')
    await page.getByRole('button', { name: /Download ZIP/i }).click()
    const download = await saved
    expect(download.suggestedFilename()).toMatch(/\.zip$/)
    expect(await download.failure()).toBeNull()
    expect((await page.request.get('/exports/download')).status()).toBe(404)
  })
})

test('the last identity stays connected and returning to Devices requires confirmation', async ({
  page,
  baseURL,
}) => {
  // Stub the external session and its APIs. Use the real provider configuration and navigate through the embedded callback page.
  await page.route('/api/account', (route) =>
    route.fulfill({
      json: {
        id: 'external',
        username: null,
        identities: [{ provider: 'team', subject: 'alice' }],
        key_rotated_at: null,
      },
    }),
  )
  await page.route('/api/devices', (route) => route.fulfill({ json: { devices: [], sessions: [] } }))
  await page.route('/api/auth/start/team', async (route) => {
    expect(route.request().postDataJSON()).toEqual({ action: 'reauth', operation: 'pair' })
    await route.fulfill({ json: { url: `${baseURL}/auth/complete` } })
  })
  let pairRequests = 0
  await page.route('/api/pair', async (route) => {
    pairRequests++
    expect(route.request().method()).toBe('POST')
    await route.fulfill({
      json: {
        code: 'qp_example',
        link: `${baseURL}/pair#qp_example`,
        expires: Date.now() + 60_000,
        qr_svg: '<svg xmlns="http://www.w3.org/2000/svg"/>',
      },
    })
  })

  await page.goto('/#security')
  await expect(page.getByText('alice', { exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: 'Disconnect' })).toHaveCount(0)
  await page.getByRole('link', { name: 'Devices' }).click()
  await page.getByRole('button', { name: 'Pair Device' }).click()
  const dialog = page.getByRole('dialog')
  const callback = page.waitForRequest('/auth/complete')
  await dialog.getByRole('button', { name: 'Verify with Team Login' }).click()
  await callback
  const confirm = dialog.getByRole('button', { name: 'Pair Device' })
  await expect(confirm).toBeVisible()
  await expect(page).toHaveURL('/#devices')
  await expect(page.getByRole('heading', { name: 'Devices', level: 1 })).toBeVisible()
  expect(pairRequests).toBe(0)
  await confirm.click()
  await expect(dialog.getByLabel('Code', { exact: true })).toHaveValue('qp_example')
  expect(pairRequests).toBe(1)
})
