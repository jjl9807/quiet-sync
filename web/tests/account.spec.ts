import { expect, type Page } from '@playwright/test'
import { readFile } from 'node:fs/promises'
import { test } from './server'

const username = 'lin'
const password = 'Quiet test account'

async function credentials(page: Page, secret = password) {
  await page.getByLabel('Username', { exact: true }).fill(username)
  await page.getByLabel('Password', { exact: true }).fill(secret)
}

async function register(page: Page) {
  await page.goto('/')
  const create = page.getByRole('button', { name: 'Create Account', exact: true })
  await create.click()
  await credentials(page)
  await create.click()
  await expect(page.getByRole('link', { name: 'Profile' })).toBeVisible()
}

async function verify(page: Page) {
  const dialog = page.getByRole('dialog')
  await dialog.getByLabel('Password', { exact: true }).fill(password)
  await dialog.getByRole('button', { name: 'Continue' }).click()
}

test('profile edits and the language choice survive reloads', async ({ page }) => {
  await page.goto('/')
  await page.getByTitle('Language').selectOption('zh')
  await expect(page.getByLabel('密码', { exact: true })).toHaveAttribute('placeholder', '密码')
  await page.getByTitle('语言').selectOption('en')
  await register(page)
  const name = page.getByLabel('Display name', { exact: true })
  await name.fill('林')
  await page.getByLabel('Email', { exact: true }).fill('lin@example.org')
  await page.getByRole('button', { name: 'Save Changes' }).click()
  await expect(page.getByText('Changes saved')).toBeVisible()
  await page.reload()
  await expect(name).toHaveValue('林')
  await expect(page.getByLabel('Email', { exact: true })).toHaveValue('lin@example.org')
  await page.getByTitle('Language').selectOption('zh')
  await expect(page.locator('html')).toHaveAttribute('lang', /^zh/)
  await page.reload()
  await expect(page.locator('html')).toHaveAttribute('lang', /^zh/)
  await expect(page.getByLabel('显示名称')).toHaveValue('林')
})

test.describe('self-service deletion disabled', () => {
  test.use({
    settings: 'auth.password.allow_registration = true\ndata.allow_account_deletion = false',
  })

  test('changing a password signs out the browser and requires the new password', async ({ page }) => {
    await register(page)
    await page.getByRole('link', { name: 'Sign-In & Security' }).click()
    await page.getByRole('button', { name: 'Change Password' }).click()
    const dialog = page.getByRole('dialog')
    const next = 'Changed test password'
    await dialog.getByLabel('Current password', { exact: true }).fill(password)
    await dialog.getByLabel('New password', { exact: true }).fill(next)
    await dialog.getByLabel('Confirm new password', { exact: true }).fill(next)
    await dialog.getByRole('button', { name: 'Change Password' }).click()
    await credentials(page)
    const signIn = page.getByRole('button', { name: 'Sign In', exact: true })
    await signIn.click()
    await expect(page.getByRole('alert')).toContainText('Incorrect')
    await credentials(page, next)
    await signIn.click()
    await page.getByRole('link', { name: 'Data & Privacy' }).click()
    await expect(page.getByRole('button', { name: 'Export Data' })).toBeVisible()
    await expect(page.getByRole('button', { name: 'Delete Account' })).toHaveCount(0)
  })
})

test.describe('default server settings', () => {
  test.use({ settings: '' })

  test('pairing links clear the fragment and registration is opt-in', async ({ page }) => {
    await page.goto('/pair#qp_example')
    await expect(page.getByRole('button', { name: 'Copy Pairing Link' })).toBeVisible()
    await expect(page).toHaveURL('/pair')
    await page.reload()
    await expect(page.getByRole('link', { name: 'Go to Account' })).toBeVisible()
    await expect(page.getByRole('button', { name: 'Copy Pairing Link' })).toHaveCount(0)
    await page.getByRole('link', { name: 'Go to Account' }).click()
    await expect(page.getByRole('button', { name: 'Sign In' })).toBeVisible()
    await expect(page.getByRole('button', { name: 'Create Account' })).toHaveCount(0)
  })
})

test('one-time pairing admits a device and only its owner can manage its library', async ({
  page,
  request,
  baseURL,
}) => {
  await register(page)
  await page.getByRole('link', { name: 'Devices' }).click()
  await page.getByRole('button', { name: 'Pair Device' }).click()
  await verify(page)
  const dialog = page.getByRole('dialog')
  const qr = dialog.getByRole('img', { name: /QR code/i })
  await expect(qr).toBeVisible()
  await expect.poll(() => qr.evaluate((img: HTMLImageElement) => img.naturalWidth)).toBeGreaterThan(0)
  const code = await dialog.getByLabel('Code', { exact: true }).inputValue()
  await dialog.getByRole('button', { name: 'Done' }).click()
  const headers = { 'Quiet-Protocol': '4' }
  const pair = () =>
    request.post('/v1/auth/pair', {
      headers,
      data: { secret: code, device_id: 'notebook', device_name: 'Test Laptop', platform: 'cli' },
    })
  const device = await pair()
  expect(device.status()).toBe(200)
  expect((await pair()).status()).toBe(401)
  const { token } = await device.json()
  const authorized = { ...headers, Authorization: `Bearer ${token}` }
  const library = await request.post('/v1/libraries', {
    headers: authorized,
    data: { name: 'Field notes', format: 6 },
  })
  expect(library.status()).toBe(201)
  const { id } = await library.json()
  // The request fixture has its own cookie jar, separate from the owner's page.
  const other = { Origin: baseURL!, 'X-Quiet-Sync': '1' }
  const registration = await request.post('/api/auth/register', {
    headers: other,
    data: { username: 'chen', password },
  })
  expect(registration.ok()).toBe(true)
  expect(await (await request.get('/api/space/overview')).json()).toMatchObject({
    active: [],
    trash: [],
  })
  expect((await request.delete('/api/libraries/' + id, { headers: other })).status()).toBe(404)
  await page.reload()
  await page.locator('summary').filter({ hasText: 'Test Laptop' }).click()
  await page.getByRole('button', { name: 'Revoke Session' }).click()
  await dialog.getByRole('button', { name: 'Revoke Session' }).click()
  await expect(page.getByText('No devices paired')).toBeVisible()
  expect((await request.get('/v1/me', { headers: authorized })).status()).toBe(401)
  await page.getByRole('link', { name: 'Storage' }).click()
  await expect(page.getByText('Unlimited', { exact: true })).toBeVisible()
  const trash = page.getByRole('button', { name: 'Move to Trash · Field notes' })
  await trash.click()
  await dialog.getByRole('button', { name: 'Move to Trash' }).click()
  await expect(page.getByRole('button', { name: 'Restore' })).toBeVisible()
  expect(await (await request.get('/api/space/overview')).json()).toMatchObject({
    active: [],
    trash: [],
  })
  await page.getByRole('button', { name: 'Restore' }).click()
  await expect(trash).toBeVisible()
})

test('a rotated key disappears when another tab signs out', async ({ page, context }) => {
  await register(page)
  await page.getByRole('link', { name: 'Devices' }).click()
  await page.getByRole('button', { name: 'Create Key' }).click()
  await verify(page)
  const dialog = page.getByRole('dialog')
  const key = dialog.getByLabel('Personal key', { exact: true })
  const first = await key.inputValue()
  await dialog.getByRole('button', { name: 'Done' }).click()
  await page.getByRole('button', { name: 'Rotate Key' }).click()
  await dialog.getByRole('button', { name: 'Rotate Key' }).click()
  await verify(page)
  const second = await key.inputValue()
  expect(second.startsWith('qk_') && second !== first).toBe(true)
  const other = await context.newPage()
  await other.goto('/')
  await other.getByRole('button', { name: 'Sign Out', exact: true }).click()
  await expect(page.getByRole('button', { name: 'Sign In', exact: true })).toBeVisible()
  await expect(key).toHaveCount(0)
})

test('a signed-out export resumes after login and downloads a ZIP', async ({ page, baseURL }) => {
  await register(page)
  await page.getByRole('link', { name: 'Data & Privacy' }).click()
  await page.getByRole('button', { name: 'Export Data' }).click()
  const dialog = page.getByRole('dialog')
  await dialog.getByLabel('Include version history').check()
  await dialog.getByRole('button', { name: 'Create Export' }).click()
  await page.getByRole('button', { name: 'Download' }).click()
  await expect(page).toHaveURL('/exports/download')
  const logout = await page.request.post('/api/auth/logout', {
    headers: { Origin: baseURL!, 'X-Quiet-Sync': '1' },
  })
  expect(logout.ok()).toBe(true)
  await page.reload()
  await credentials(page)
  await page.getByRole('button', { name: 'Sign In', exact: true }).click()
  await expect(page).toHaveURL('/exports/download')
  const saved = page.waitForEvent('download')
  await page.getByRole('button', { name: /Download ZIP/i }).click()
  const download = await saved
  expect(download.suggestedFilename()).toMatch(/\.zip$/)
  const bytes = await readFile(await download.path())
  expect(bytes.subarray(0, 2).toString()).toBe('PK')
  expect((await page.request.get('/exports/download')).status()).toBe(404)
})

async function expectMobileWidth(page: Page) {
  const overflow = await page
    .locator('html, main, nav, dialog[open]')
    .evaluateAll((elements) =>
      elements.filter((el) => el.scrollWidth > el.clientWidth).map((el) => el.tagName),
    )
  expect(overflow).toEqual([])
}

test('mobile users can switch languages, navigate and confirm account deletion', async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 })
  await register(page)
  const sections = [
    ['Profile', username, '个人资料', username],
    ['Sign-In & Security', 'Password', '登录与安全', '密码'],
    ['Devices', 'Connected devices', '设备与配对', '已连接的设备'],
    ['Storage', 'Libraries', '存储与笔记库', '笔记库'],
    ['Data & Privacy', 'Data export', '数据与隐私', '数据导出'],
  ]
  for (const language of ['en', 'zh']) {
    if (language === 'zh') await page.getByTitle('Language').selectOption('zh')
    for (const [en, heading, zh, translated] of sections) {
      await page.getByRole('link', { name: language === 'en' ? en : zh }).click()
      const name = language === 'en' ? heading : translated
      await expect(page.getByRole('heading', { name, level: 2, exact: true })).toBeVisible()
      await expectMobileWidth(page)
    }
  }
  await page.getByTitle('语言').selectOption('en')
  await page.getByRole('button', { name: 'Delete Account' }).click()
  await page.getByRole('dialog').getByRole('button', { name: 'Delete Account' }).click()
  await expect(page.getByRole('dialog').getByLabel('Password', { exact: true })).toBeVisible()
  await expectMobileWidth(page)
  await verify(page)
  await expect(page.getByRole('button', { name: 'Sign In', exact: true })).toBeVisible()
  await expectMobileWidth(page)
  expect((await page.request.get('/api/account')).status()).toBe(401)
})
