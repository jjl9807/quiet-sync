import { expect, test as base } from '@playwright/test'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { access, mkdtemp, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'

async function loopback() {
  const server = createServer().listen(0, '127.0.0.1')
  await once(server, 'listening')
  const address = server.address()
  server.close()
  await once(server, 'close')
  if (!address || typeof address === 'string') throw new Error('Missing test port')
  return `127.0.0.1:${address.port}`
}

// Exercise the embedded assets with a new database and object store for each browser context.
export const test = base.extend<{ settings: string }>({
  settings: ['auth.password.allow_registration = true', { option: true }],
  baseURL: async ({ settings }, use) => {
    const binary = resolve(process.env.QUIET_SYNC_BIN ?? '../target/debug/quiet-sync')
    await access(binary)
    const address = await loopback()
    const origin = `http://${address}`
    const cwd = await mkdtemp(join(tmpdir(), 'quiet-sync-web-'))
    try {
      await writeFile(
        join(cwd, 'config.toml'),
        `server.public_url = "${origin}"\nserver.listen = "${address}"\nobservability.log_level = "warn"\n${settings}\n`,
      )
      const child = spawn(binary, ['serve'], { cwd, stdio: ['ignore', 'ignore', 'inherit'] })
      const closed = once(child, 'close')
      try {
        await expect
          .poll(async () => {
            if (child.exitCode !== null) throw new Error('Test server exited before readiness')
            return fetch(`${origin}/ready`).then(
              (res) => res.ok,
              () => false,
            )
          })
          .toBe(true)
        await use(origin)
      } finally {
        child.kill()
        await closed
      }
    } finally {
      await rm(cwd, { recursive: true, force: true })
    }
  },
})
