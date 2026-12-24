import assert from 'node:assert/strict'
import { execFile, spawn } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import { once } from 'node:events'
import { mkdir, mkdtemp, readFile, rm, stat, writeFile, unlink } from 'node:fs/promises'
import { createServer, request } from 'node:http'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { test } from 'node:test'
import { setTimeout as sleep } from 'node:timers/promises'
import { promisify } from 'node:util'

const MiB = 1024 * 1024
const chunkSuffix = ` blob ${8 * MiB}\n`
const headerSize = 40 + chunkSuffix.length
const execute = promisify(execFile)

async function daemon(t, command, args, options) {
  const child = spawn(command, args, options)
  await once(child, 'spawn')
  const closed = once(child, 'close')
  t.after(async () => {
    child.kill()
    await closed
  })
  return child
}

// Each client needs its own session bus and Secret Service, even with separate home directories.
async function device(t, home) {
  await mkdir(home, { mode: 0o700 })
  const env = {
    HOME: home,
    LANG: 'C.UTF-8',
    PATH: process.env.PATH,
    TMPDIR: home,
    XDG_RUNTIME_DIR: home,
    XDG_DATA_HOME: join(home, 'data'),
    XDG_CONFIG_HOME: join(home, 'config'),
    XDG_CACHE_HOME: join(home, 'cache'),
  }
  const options = { env, cwd: home }
  const bus = await daemon(t, 'dbus-daemon', ['--session', '--nofork', '--print-address=1'], options)
  env.DBUS_SESSION_BUS_ADDRESS = String((await once(bus.stdout, 'data'))[0]).trim()
  const ring = await daemon(
    t,
    'gnome-keyring-daemon',
    ['--foreground', '--components=secrets', '--unlock'],
    options,
  )
  ring.stdin.end('temporary-test-ring')
  await execute('gdbus', ['wait', '--session', '--timeout=5', 'org.freedesktop.secrets'], options)
  async function quiet(args, input = '') {
    const result = execute(process.env.QUIET_BIN ?? 'quiet', args, { ...options, timeout: 60000 })
    result.child.stdin.end(input)
    return (await result).stdout.trim()
  }
  assert.equal(await quiet(['--version']), 'quiet 0.2.16')
  await quiet(['telemetry', 'off'])
  return { quiet, sync: (...args) => quiet(['sync', ...args]), dir: join(home, 'Notes') }
}

async function instance(t, cwd) {
  // Stop the real process after it accepts the request and before the client sees the response.
  let child, closed, interrupt, dropped
  const chunks = []
  const downloads = new Map()
  const proxy = createServer((req, res) => {
    // Quiet sends each large blob in its own frame. Keep its header, never the payload.
    let header = ''
    if (
      req.url === '/v1/objects/upload' &&
      Number(req.headers['content-length']) === 8 * MiB + headerSize
    ) {
      req.on('data', (chunk) => {
        if (header.length === headerSize) return
        header += chunk.toString('latin1', 0, headerSize - header.length)
        if (header.length === headerSize) chunks.push(header)
      })
    }
    const upstream = request(
      { host: '127.0.0.1', port, path: req.url, method: req.method, headers: req.headers },
      (reply) => {
        if (reply.headers['quiet-object'] === 'blob') {
          downloads.set(req.url, Number(reply.headers['content-length']))
        }
        if (reply.statusCode === 200 && interrupt?.(req, header)) {
          interrupt = null
          dropped = header
          child.kill('SIGKILL')
          res.destroy()
          reply.destroy()
          return
        }
        res.writeHead(reply.statusCode, reply.headers)
        reply.on('error', () => res.destroy()).pipe(res)
      },
    )
    upstream.on('error', () => res.destroy())
    req.on('error', () => upstream.destroy()).pipe(upstream)
  })
  proxy.listen(0, '127.0.0.1')
  await once(proxy, 'listening')
  t.after(() => {
    proxy.close()
    proxy.closeAllConnections()
  })
  const origin = 'http://127.0.0.1:' + proxy.address().port
  const probe = createServer().listen(0, '127.0.0.1')
  await once(probe, 'listening')
  const { port } = probe.address()
  probe.close()
  const settings = process.env.QUIET_SYNC_TEST_BACKENDS
    ? await readFile(process.env.QUIET_SYNC_TEST_BACKENDS, 'utf8')
    : ''
  await writeFile(
    join(cwd, 'config.toml'),
    `server.public_url = "${origin}"
server.listen = "127.0.0.1:${port}"
observability.log_level = "warn"
auth.password.allow_registration = true
${settings}
`,
  )
  async function start() {
    child = spawn(resolve(process.env.QUIET_SYNC_BIN ?? 'target/release/quiet-sync'), ['serve'], {
      cwd,
      stdio: ['ignore', 'ignore', 'inherit'],
    })
    await once(child, 'spawn')
    closed = once(child, 'close')
    for (let i = 0; i < 100; i++) {
      assert.equal(child.exitCode, null)
      const ready = await fetch(`http://127.0.0.1:${port}/ready`, {
        signal: AbortSignal.timeout(2000),
      }).catch(() => null)
      if (ready?.ok) return
      await sleep(100)
    }
    assert.fail('Server failed readiness')
  }
  t.after(async () => {
    child.kill()
    await closed
  })
  await start()
  async function register(username) {
    const headers = { origin, 'x-quiet-sync': '1', 'content-type': 'application/json' }
    async function api(path, data, method = data ? 'POST' : 'GET') {
      const res = await fetch(origin + '/api/' + path, {
        method,
        headers,
        body: JSON.stringify(data),
      })
      assert.ok(res.ok, path + ' ' + res.status)
      const cookie = res.headers.get('set-cookie')
      if (cookie) headers.cookie = cookie.split(';')[0]
      const body = await res.text()
      return body && JSON.parse(body)
    }
    const password = 'Quiet test account'
    await api('auth/register', { username, password })
    await api('account', { name: 'Writer' }, 'PATCH')
    return {
      space: () => api('space/overview'),
      async pair(device) {
        await api('auth/reauth', { password, operation: 'pair' })
        const { link } = await api('pair', {})
        await device.quiet(['sync', 'connect', '-'], link + '\n')
      },
    }
  }
  return {
    register,
    origin,
    chunks,
    downloads,
    async crash(device, when) {
      interrupt = when
      await assert.rejects(device.sync('now', 'Notes'), /offline/)
      assert.equal(interrupt, null, 'expected the proxy to drop a successful response')
      assert.deepEqual(await closed, [null, 'SIGKILL'])
      await start()
      return dropped
    },
  }
}

async function sameFile(a, b, name) {
  const [original, copy] = await Promise.all([a, b].map((d) => readFile(join(d.dir, name))))
  assert.ok(original.equals(copy), name)
}

test('Quiet 0.2.16 sync survives interrupted uploads and lost commit responses', async (t) => {
  const cwd = await mkdtemp(join(tmpdir(), 'qs-'))
  try {
    const server = await instance(t, cwd)
    assert.match(await (await fetch(server.origin)).text(), /Quiet/)
    const alice = await server.register('alice')
    const a = await device(t, join(cwd, 'a'))
    const b = await device(t, join(cwd, 'b'))
    await alice.pair(a)
    await alice.pair(b)

    const note = '目录/note.md'
    await mkdir(join(a.dir, '目录/empty'), { recursive: true })
    await writeFile(join(a.dir, note), '# First\n')
    await a.quiet(['folders', 'add', a.dir])
    await a.quiet(['new', '记录', '--in', 'Notes', '--md', '# Test'])
    await a.sync('on', 'Notes')
    await b.sync('clone', 'Notes', b.dir)
    await sameFile(a, b, '记录.xml')
    await sameFile(a, b, note)
    assert.ok((await stat(join(b.dir, '目录/empty'))).isDirectory())
    const initial = await alice.space()

    // At the boundary Quiet sends one blob. One extra byte requires four chunks and a tail.
    await writeFile(join(a.dir, 'exact.pdf'), randomBytes(32 * MiB))
    await writeFile(join(a.dir, 'chunked.pdf'), randomBytes(32 * MiB + 1))
    const accepted = await server.crash(a, (_, header) => header.endsWith(chunkSuffix))
    const pending = await alice.space()
    assert.deepEqual(pending.active, initial.active)
    assert.ok(pending.usage.pending >= 8 * MiB)
    await a.sync('now', 'Notes')
    const published = await alice.space()
    assert.notEqual(published.active[0].head, initial.active[0].head)
    assert.equal(published.usage.pending, 0)
    // Other concurrent writes can survive the crash even if their replies never reached the proxy.
    assert.equal(server.chunks.filter((header) => header === accepted).length, 1)
    server.downloads.clear()
    await b.sync('now', 'Notes')
    assert.deepEqual(
      [...server.downloads.values()].sort((x, y) => x - y),
      [1, 8 * MiB, 8 * MiB, 8 * MiB, 8 * MiB, 32 * MiB],
    )
    await sameFile(a, b, 'exact.pdf')
    await sameFile(a, b, 'chunked.pdf')

    await writeFile(join(b.dir, note), '# Edited!\n')
    await unlink(join(b.dir, '记录.xml'))
    await server.crash(b, (req) => req.url.endsWith('/commit'))
    const committed = await alice.space()
    assert.notEqual(committed.active[0].head, published.active[0].head)
    await b.sync('now', 'Notes')
    await a.sync('now', 'Notes')
    assert.deepEqual(await alice.space(), committed)
    assert.equal(await readFile(join(a.dir, note), 'utf8'), '# Edited!\n')
    await assert.rejects(stat(join(a.dir, '记录.xml')), { code: 'ENOENT' })

    await a.sync('logout')
    const bob = await server.register('bob')
    await bob.pair(a)
    await a.sync('now')
    const status = JSON.parse(await a.sync('status', '--json'))
    assert.equal(status.folders[0].library, null)
    assert.equal(status.folders[0].state.state, 'off')
    assert.deepEqual(await bob.space(), {
      active: [],
      trash: [],
      usage: { current: 0, history: 0, pending: 0, quota: null },
    })
    await sameFile(a, b, note)

    // Only an explicit opt-in may publish the same files under the second account.
    await a.sync('on', 'Notes')
    const other = await bob.space()
    assert.notEqual(other.active[0].id, committed.active[0].id)
    assert.ok(other.usage.current > 64 * MiB)
    assert.equal(other.usage.pending, 0)
    assert.deepEqual(await alice.space(), committed)
  } finally {
    t.after(() => rm(cwd, { recursive: true, force: true }))
  }
})
