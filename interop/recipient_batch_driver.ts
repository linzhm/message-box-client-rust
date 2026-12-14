// Pinned MessageBox paid batch through the normal client and post-auth handlers.
import assert from 'node:assert/strict'
import { readFile, writeFile } from 'node:fs/promises'
import { P2PKH, PrivateKey, ProtoWallet, PublicKey, Transaction } from '@bsv/sdk'
import { MessageBoxClient } from '@reference/messagebox-client'
import { KnexPaymentReplayStore } from '@reference/payment-replay'
import { postAuth } from '@reference/routes'
import { bindMessageBoxRuntime } from '@reference/runtime'
import { createInteropDatabase } from './test_database'
import { syntheticAction } from './synthetic_payment'

const upstream = '0eb7779e792bfe724a8ec5c7076c59704eccc414'
const host = 'http://127.0.0.1:5002'
const messageBox = 'recipient-paid-batch-v1'
const ciphertext = 'AAECAwQFBgcICQ=='
const body = { encryptedMessage: ciphertext }
const senderKey = new PrivateKey(22)
const sender = senderKey.toPublicKey().toString()
const operator = new PrivateKey(11).toPublicKey().toString()
const receiverKeys = [new PrivateKey(33), new PrivateKey(44)]
const fees = [19, 23]
const ids = ['11'.repeat(32), '22'.repeat(32)]
const recipients = receiverKeys.map(key => key.toPublicKey().toString())

type Exchange = { status: number; body: any }

async function dispatch(method: string, path: string, identityKey: string, fields: unknown): Promise<Exchange> {
  const route = postAuth.find(route => route.type === method.toLowerCase() && route.path === path)
  assert.ok(route, path)
  const exchange: Exchange = { status: 200, body: undefined }
  const res = {
    status(code: number) { exchange.status = code; return this },
    json(value: unknown) { exchange.body = value; return this },
  }
  await route.func({
    auth: { identityKey },
    ...(method === 'GET' ? { query: fields } : { body: fields }),
  } as never, res as never)
  return exchange
}

function connect(wallet: ProtoWallet, identity: string, onExchange?: (path: string, fields: any, result: Exchange) => void) {
  const client = new MessageBoxClient({
    host, walletClient: wallet, serverIdentityKeysByHost: { [host]: operator },
  })
  client.authFetch.fetch = async (url, options) => {
    const endpoint = new URL(String(url))
    assert.equal(endpoint.origin, host)
    const method = options?.method ?? 'GET'
    const fields = method === 'GET'
      ? { recipient: endpoint.searchParams.getAll('recipient'), messageBox: endpoint.searchParams.get('messageBox') }
      : JSON.parse(String(options?.body))
    const result = await dispatch(method, endpoint.pathname, identity, fields)
    onExchange?.(endpoint.pathname, fields, result)
    return Response.json(result.body, { status: result.status, headers: { 'x-bsv-auth-identity-key': operator } })
  }
  return client
}

async function main() {
  const db = await createInteropDatabase()
  try {
    await db.schema.createTable('payment_replays', table => {
      table.string('transaction_id').primary()
      table.timestamp('created_at').notNullable()
      table.timestamp('expires_at').nullable()
    })
    bindMessageBoxRuntime({
      knex: db, paymentReplayStore: new KnexPaymentReplayStore(db),
      async paymentTransactionVerifier(bytes) {
        const tx = Transaction.fromAtomicBEEF(bytes)
        assert.equal(tx.inputs[0].sourceTransaction?.inputs.length, 0)
        assert.deepEqual(tx.outputs.map(output => output.satoshis), fees)
        return true
      },
    })
    for (const [index, recipient] of recipients.entries()) {
      assert.equal((await dispatch('POST', '/permissions/set', recipient, {
        messageBox, recipientFee: fees[index],
      })).status, 200)
    }

    const wallet = new ProtoWallet(senderKey)
    // Fixed IDs through the normal batch HMAC call, with the transport injected.
    wallet.createHmac = async args => {
      assert.deepEqual(args.protocolID, [1, 'messagebox'])
      const index = recipients.indexOf(String(args.counterparty))
      assert.notEqual(index, -1)
      return { hmac: Array(32).fill(index === 0 ? 0x11 : 0x22) }
    }
    wallet.createAction = async ({ outputs, options, description }) => {
      assert.equal(description, 'MessageBox delivery payment (batch)')
      assert.equal(options?.randomizeOutputs, false)
      assert.equal(options?.acceptDelayedBroadcast, false)
      assert.deepEqual(outputs?.map(output => output.satoshis), fees)
      return syntheticAction(outputs!)
    }
    let request: any
    let quote: Exchange | undefined
    let sent: Exchange | undefined
    const client = connect(wallet, sender, (path, fields, result) => {
      if (path === '/permissions/quote') quote = result
      if (path === '/sendMessage') { request = fields; sent = result }
    })
    const input = process.env.MESSAGEBOX_PAID_BATCH_INPUT
    if (input == null) {
      const result = await client.sendMessageToRecipients({
        recipients, messageBox, body, skipEncryption: true, maximumPayment: 42,
      }, host)
      assert.equal(result.status, 'success')
      assert.deepEqual(result.sent, recipients.map((recipient, index) => ({ recipient, messageId: ids[index] })))
      assert.deepEqual(result.totals, { deliveryFees: 0, recipientFees: 42, totalForPayableRecipients: 42 })
    } else {
      const capture = JSON.parse(await readFile(input, 'utf8'))
      assert.equal(capture.upstream, upstream)
      request = capture.request
      assert.deepEqual(request.message, {
        recipients, messageBox, messageId: ids, body: JSON.stringify(body),
      })
      sent = await dispatch('POST', '/sendMessage', sender, request)
      assert.equal(sent.status, 200, JSON.stringify(sent.body))
      assert.deepEqual(sent.body.results, recipients.map((recipient, index) => ({ recipient, messageId: ids[index] })))
    }

    const anyone = (await new ProtoWallet('anyone').getPublicKey({ identityKey: true })).publicKey
    assert.deepEqual(
      request.payment.outputs.map((output: any) => [output.outputIndex, output.paymentRemittance.senderIdentityKey]),
      [[0, anyone], [1, anyone]],
    )
    const listed: Exchange[] = []
    const acknowledged: Exchange[] = []
    for (const [index, recipient] of recipients.entries()) {
      const receiverWallet = new ProtoWallet(receiverKeys[index])
      const expectedPayment = { ...request.payment, outputs: [request.payment.outputs[index]] }
      let accepted = false
      receiverWallet.internalizeAction = async ({ tx, outputs, description }) => {
        assert.equal(description, 'MessageBox delivery payment (batch)')
        assert.deepEqual(tx, expectedPayment.tx)
        assert.deepEqual(outputs, expectedPayment.outputs)
        const { derivationPrefix, derivationSuffix, senderIdentityKey } = expectedPayment.outputs[0].paymentRemittance
        const { publicKey } = await receiverWallet.getPublicKey({
          protocolID: [2, '3241645161d8'], keyID: derivationPrefix + ' ' + derivationSuffix,
          counterparty: senderIdentityKey, forSelf: true,
        })
        const output = Transaction.fromAtomicBEEF(tx).outputs[index]
        assert.equal(output.satoshis, fees[index])
        assert.equal(output.lockingScript.toHex(), new P2PKH().lock(PublicKey.fromString(publicKey).toAddress()).toHex())
        accepted = true
        return { accepted: true, isMerge: false }
      }
      // The public shared ciphertext is a dummy fixture. Receipt verifies the
      // raw envelope and never treats these bytes as a real encrypted message.
      receiverWallet.decrypt = async () => ({ plaintext: [] })
      const receiver = connect(receiverWallet, recipient, (path, _, result) => {
        if (path === '/listMessages' && !accepted) listed.push(result)
        if (path === '/acknowledgeMessage') {
          assert.ok(accepted)
          acknowledged.push(result)
        }
      })
      const rows = await receiver.listMessages({ messageBox, host })
      assert.equal(rows.length, 1)
      assert.equal(rows[0].messageId, ids[index])
      assert.equal(rows[0].paymentOutcome, 'internalized')
      const [stored] = listed[index].body.messages
      assert.deepEqual(JSON.parse(stored.body), { message: JSON.stringify(body), payment: expectedPayment })
      assert.equal(await receiver.acknowledgeMessage({ messageIds: [ids[index]], host }), 'success')
      assert.deepEqual(await receiver.listMessages({ messageBox, host }), [])
    }

    const replay = await dispatch('POST', '/sendMessage', sender, {
      ...request, message: { ...request.message, messageId: ['batch-replay-a', 'batch-replay-b'] },
    })
    assert.equal(replay.status, 409)
    assert.equal(replay.body.code, 'ERR_PAYMENT_REPLAYED')
    for (const recipient of recipients) {
      assert.deepEqual((await dispatch('POST', '/listMessages', recipient, { messageBox })).body.messages, [])
    }
    const claims = await db('payment_replays').select()
    assert.equal(claims.length, 1)
    assert.equal(claims[0].expires_at, null)
    assert.equal(await db.schema.hasTable('message_payment_intents'), false)

    const output = process.env.MESSAGEBOX_PAID_BATCH_OUTPUT
    if (output != null) {
      assert.ok(quote)
      assert.ok(sent)
      await writeFile(output, JSON.stringify({
        upstream, sender, operator, recipients, fees, ids, ciphertext, request, quote, sent, listed, acknowledged,
      }, null, 2) + '\n', { flag: 'wx' })
    }
    const freeBox = 'free-batch-regression'
    wallet.createAction = async () => { throw new Error('free batch must not create a payment') }
    const free = await client.sendMessageToRecipients({
      recipients, messageBox: freeBox, body, skipEncryption: true, maximumPayment: 0,
    }, host)
    assert.equal(free.status, 'success')
    for (const [index, recipient] of recipients.entries()) {
      const rows = (await dispatch('POST', '/listMessages', recipient, { messageBox: freeBox })).body.messages
      assert.equal(rows.length, 1)
      assert.equal(rows[0].messageId, ids[index])
      assert.deepEqual(JSON.parse(rows[0].body), { message: JSON.stringify(body) })
    }
    console.log((input == null ? 'TS client' : 'Rust client wire') +
      ' → pinned TS: 0/42 sats, outputs 0 and 1, scoped receipts, acceptance and ack, replay refusal, free batch')
  } finally {
    await db.destroy()
  }
}

main().catch(error => { console.error(error); process.exitCode = 1 })
