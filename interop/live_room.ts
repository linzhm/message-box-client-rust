// The pinned application owns all room control, delivery and authentication.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { createServer } from 'node:http'
import { createInterface } from 'node:readline'
import type { Socket } from 'node:net'
import { PrivateKey, ProtoWallet } from '@bsv/sdk'
import { attachMessageBoxWebSockets, closeMessageBoxWebSockets, createMessageBoxContext } from '@reference/compose'
import { createInteropDatabase } from './test_database'

async function main() {
  const executable = process.env.LIVE_TEST
  assert(executable)
  const db = await createInteropDatabase()
  const wallet = new ProtoWallet(new PrivateKey(3))
  const server = createServer()
  const sockets: Socket[] = []
  server.on('connection', socket => sockets.push(socket))
  const io = attachMessageBoxWebSockets(server, createMessageBoxContext({ knex: db, wallet }))
  assert(io)
  try {
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    const address = server.address()
    assert(address && typeof address !== 'string')
    const child = spawn(executable, ['--ignored', '--exact', 'encrypted_room_rejoins_after_drop', '--nocapture'], {
      stdio: ['ignore', 'pipe', 'inherit'], env: { LIVE_ADDR: '127.0.0.1:' + address.port },
      timeout: 60000,
    })
    const exited = once(child, 'exit')
    let dropped = false
    for await (const line of createInterface({ input: child.stdout })) {
      console.log(line)
      if (line === 'DROP_SECOND_CONNECTION') {
        assert.equal(sockets.length, 2)
        sockets[1].destroy()
        dropped = true
      }
    }
    const [code] = await exited
    assert.equal(code, 0)
    assert(dropped)
    assert.equal(sockets.length, 3)
    const rows = await db('messages').select('body', 'messageId', 'sender', 'recipient')
    assert.deepEqual(rows.map(row => row.messageId).sort(), ['after-ab','after-ba','before-ab','before-ba'])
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
    console.log('PASS four stored ciphertexts, two Rust listeners, one transport reconnect')
  } finally {
    for (const socket of sockets) socket.destroy()
    await closeMessageBoxWebSockets(io)
    server.close()
    await db.destroy()
  }
}
main().catch(error => { console.error(error); process.exitCode = 1 })
