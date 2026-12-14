// The pinned application owns all room control, delivery and authentication.
import assert from 'node:assert/strict'
import { spawn, execFileSync } from 'node:child_process'
import { once } from 'node:events'
import { createServer } from 'node:http'
import { createServer as secureServer } from 'node:https'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { X509Certificate } from 'node:crypto'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import { createInterface } from 'node:readline'
import type { Socket } from 'node:net'
import { PrivateKey, ProtoWallet } from '@bsv/sdk'
import { attachMessageBoxWebSockets, closeMessageBoxWebSockets, createMessageBoxContext } from '@reference/compose'
import { createInteropDatabase } from './test_database'

function certificate(dir: string) {
  const file = join(dir, 'key.pem')
  const cert = execFileSync('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt',
    'ec_paramgen_curve:P-256', '-nodes', '-days', '1', '-keyout', file,
    '-subj', '/CN=127.0.0.1', '-addext', 'subjectAltName=IP:127.0.0.1',
    '-addext', 'basicConstraints=critical,CA:FALSE'])
  writeFileSync(join(dir, 'root.der'), new X509Certificate(cert).raw)
  return { key: readFileSync(file), cert }
}

async function run(mode: string, dir: string) {
  const executable = process.env.LIVE_TEST
  assert(executable)
  const db = await createInteropDatabase()
  const wallet = new ProtoWallet(new PrivateKey(3))
  const server = mode === 'tls' ? secureServer(certificate(dir)) : createServer()
  const upgrades: Socket[] = []
  const polling = new Set<string>()
  const sessions = new Set<string>()
  const sockets: Socket[] = []
  server.on('connection', socket => sockets.push(socket))
  const io = attachMessageBoxWebSockets(server, createMessageBoxContext({ knex: db, wallet }))
  assert(io)
  server.prependListener('request', req => {
    const query = new URL(req.url!, 'http://127.0.0.1').searchParams
    const sid = query.get('sid')
    if (query.get('transport') === 'polling' && sid) polling.add(sid)
  })
  server.prependListener('upgrade', (req, socket) => {
    upgrades.push(socket as Socket)
    const query = new URL(req.url!, 'http://127.0.0.1').searchParams
    const sid = query.get('sid')
    if (sid && polling.has(sid)) sessions.add(sid)
  })
  try {
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    const address = server.address()
    assert(address && typeof address !== 'string')
    const child = spawn(executable, ['--ignored', '--exact', 'encrypted_room_rejoins_after_drop', '--nocapture'], {
      stdio: ['ignore', 'pipe', 'inherit'], env: { LIVE_MODE: mode, LIVE_ROOT: join(dir, 'root.der'), LIVE_ADDR: '127.0.0.1:' + address.port },
      timeout: 60000,
    })
    const exited = once(child, 'exit')
    let dropped = false
    for await (const line of createInterface({ input: child.stdout })) {
      console.log(line)
      if (line === 'DROP_SECOND_CONNECTION') {
        assert.equal(upgrades.length, 2)
        upgrades[1].destroy()
        dropped = true
      }
    }
    const [code] = await exited
    assert.equal(code, 0)
    assert(dropped)
    assert.equal(upgrades.length, 3)
    assert.equal(sessions.size, mode === 'direct' ? 0 : 3)
    const rows = await db('messages').select('body', 'messageId', 'sender', 'recipient')
    assert.deepEqual(rows.map(row => row.messageId).sort(), ['after-ab','after-ba','after-extra-ab','after-extra-ba',
      'before-ab','before-ba','before-extra-ab','before-extra-ba'])
    for (const row of rows) {
      const stored = JSON.parse(row.body)
      assert.equal(stored.payment, undefined)
      const { encryptedMessage } = JSON.parse(stored.message)
      assert.equal(typeof encryptedMessage, 'string')
      const forward = row.messageId.endsWith('-ab')
      const recipient = new PrivateKey(forward ? 4 : 2)
      assert.equal(row.recipient, recipient.toPublicKey().toString())
      assert.equal(row.sender, new PrivateKey(forward ? 2 : 4).toPublicKey().toString())
      const { plaintext } = await new ProtoWallet(recipient).decrypt({
        protocolID: [1, 'messagebox'], keyID: '1', counterparty: row.sender,
        ciphertext: Array.from(Buffer.from(encryptedMessage, 'base64')),
      })
      assert.equal(Buffer.from(plaintext).toString('utf8'), 'synthetic-' + row.messageId)
    }
    console.log('PASS', mode, 'eight ciphertexts, two rooms per listener, one reconnect')
  } finally {
    for (const socket of sockets) socket.destroy()
    await closeMessageBoxWebSockets(io)
    server.close()
    await db.destroy()
  }
}
async function main() {
  const dir = mkdtempSync(join(tmpdir(), 'live-loopback-'))
  try {
    for (const mode of ['direct', 'upgrade', 'tls']) await run(mode, dir)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

main().catch(error => { console.error(error); process.exitCode = 1 })
