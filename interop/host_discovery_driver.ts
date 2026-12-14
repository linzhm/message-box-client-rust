// Adapts the ordinary TS advertisement authority test without creating a signature.
import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { PushDrop, Transaction, Utils, type WalletInterface } from '@bsv/sdk'
import { decodeCanonicalPushDrop } from '@bsv/sdk/script/templates/PushDropValidation'
import { MessageBoxClient } from '@reference/messagebox-client'
import { normalizeOverlayMessageBoxHost } from '@reference/host'

async function main() {
  const identityKey = '02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5'
  const advertisedHost = 'https://messages.example.org'
  const messageBox = 'inbox'
  const wallet = { async getPublicKey() { return { publicKey: identityKey } } } as WalletInterface
  // Public DER syntax (r=1, s=1), used as placeholder evidence. It is not a
  // signature for this payload and no wallet signing method is supplied.
  const placeholder = [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01]
  const fields = [Utils.toArray(identityKey, 'hex'), Utils.toArray(advertisedHost, 'utf8'), placeholder]
  const protocol = [1, 'messagebox advertisement'] as [1, string]
  const script = await new PushDrop(wallet).lock(fields, protocol, '1', 'anyone', false, false)
  assert.deepEqual(decodeCanonicalPushDrop(script, {
    fieldCount: 3, maximumFieldBytes: 2048, maximumPayloadBytes: 2161,
  }).fields, fields)
  assert.equal(normalizeOverlayMessageBoxHost(advertisedHost), advertisedHost)

  const transaction = new Transaction()
  transaction.addOutput({ satoshis: 1, lockingScript: script })
  const answer = { type: 'output-list', outputs: [{ beef: transaction.toBEEF(), outputIndex: 0 }] }
  const question = { service: 'ls_messagebox', query: { identityKey } }
  const client = new MessageBoxClient({ host: 'http://127.0.0.1:5002', walletClient: wallet })
  let calls = 0
  ;(client as unknown as { lookupResolver: { query: (value: unknown) => Promise<typeof answer> } }).lookupResolver = {
    async query(value) {
      calls++
      assert.deepEqual(value, question)
      return answer
    },
  }
  const advertisements = await client.queryAdvertisements(identityKey)
  assert.deepEqual(advertisements, [])
  assert.equal(await client.resolveHostForRecipient(identityKey), 'http://127.0.0.1:5002')
  assert.equal(calls, 2)

  const fixture = JSON.parse(await readFile(new URL('./fixtures/host-discovery-v1.json', import.meta.url), 'utf8'))
  assert.deepEqual(fixture, {
    upstream: '0eb7779e792bfe724a8ec5c7076c59704eccc414',
    recipient: identityKey, messageBox, advertisedHost, question, answer,
    txid: transaction.id('hex'), signature: 'placeholder-unverified',
  })
  console.log('TS: identity-only query and canonical advertisement decoded; unverified signature rejected')
}
main().catch(error => { console.error(error); process.exitCode = 1 })
