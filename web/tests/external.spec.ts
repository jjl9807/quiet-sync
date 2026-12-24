import { expect } from '@playwright/test'
import { test } from './server'

test.use({
  settings: `
    auth.password.enabled = false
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
  `,
})

test('external-only login hides local credentials and handles cancellation', async ({
  page,
  baseURL,
}) => {
  // Simulate only the provider's cancel button. The server still owns the flow and handles its callback.
  await page.route('https://identity.invalid/authorize?*', async (route) => {
    const args = new URL(route.request().url()).searchParams
    const callback = new URL(args.get('redirect_uri')!)
    expect(callback.href).toBe(`${baseURL}/auth/callback/team`)
    callback.searchParams.set('state', args.get('state')!)
    callback.searchParams.set('error', 'access_denied')
    await route.fulfill({ status: 302, headers: { Location: callback.href } })
  })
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
