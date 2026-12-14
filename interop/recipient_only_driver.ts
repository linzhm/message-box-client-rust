// Ordinary recipient-only body payment through the pinned TS routes in process.
import assert from 'node:assert/strict'
import { readFile, writeFile } from 'node:fs/promises'
import {
  LockingScript, P2PKH, PrivateKey, ProtoWallet, PublicKey, Transaction, UnlockingScript,
  type CreateActionOutput,
} from '@bsv/sdk'
import { MessageBoxClient } from '@reference/messagebox-client'
import { KnexPaymentReplayStore } from '@reference/payment-replay'
import { postAuth } from '@reference/routes'
import { bindMessageBoxRuntime } from '@reference/runtime'
import { createInteropDatabase } from './test_database'

const upstream = '0eb7779e792bfe724a8ec5c7076c59704eccc414'
const origin = 'http://127.0.0.1:5002'
const messageBox = 'recipient-only-v1'
const messageId = 'recipient-only-message'
const body = 'synthetic recipient-only delivery'
const recipientFee = 19
// Deliberately public fixture scalars. The operator is metadata for the injected transport.
const operatorKey = new PrivateKey(11)
const senderKey = new PrivateKey(22)
const recipientKey = new PrivateKey(33)
const sender = senderKey.toPublicKey().toString()
const recipient = recipientKey.toPublicKey().toString()
const operator = operatorKey.toPublicKey().toString()

function syntheticAction(outputs: readonly CreateActionOutput[]) {
  const origin = new Transaction(1, [], [{ satoshis: 1000, lockingScript: LockingScript.fromHex('51') }])
  const tx = new Transaction(1, [{
    sourceTransaction: origin,
    sourceOutputIndex: 0,
    unlockingScript: UnlockingScript.fromHex(''),
    sequence: 0xffffffff,
  }], outputs.map(output => ({
    satoshis: output.satoshis,
    lockingScript: LockingScript.fromHex(output.lockingScript!),
  })))
  return { txid: tx.id('hex'), tx: tx.toAtomicBEEF() }
}

async function dispatch(method: string, path: string, identityKey: string, fields: unknown) {
  const route = postAuth.find(route => route.type === method.toLowerCase() && route.path === path)
  assert.ok(route, path)
  let status = 200
  let payload: unknown
  const res = {
    status(code: number) { status = code; return this },
    json(value: unknown) { payload = value; return this },
  }
  await route.func({
    auth: { identityKey },
    ...(method === 'GET' ? { query: fields } : { body: fields }),
  } as never, res as never)
  return { status, body: payload }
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
      knex: db,
      paymentReplayStore: new KnexPaymentReplayStore(db),
      async paymentTransactionVerifier(bytes) {
        const tx = Transaction.fromAtomicBEEF(bytes)
        assert.equal(tx.inputs[0].sourceTransaction?.inputs.length, 0)
        assert.deepEqual(tx.outputs.map(output => output.satoshis), [recipientFee])
        return true
      },
    })
    assert.equal((await dispatch('POST', '/permissions/set', recipient, { messageBox, recipientFee })).status, 200)

    const senderWallet = new ProtoWallet(senderKey)
    senderWallet.createAction = async ({ outputs, options, description }) => {
      assert.equal(description, 'MessageBox delivery payment')
      assert.equal(options?.randomizeOutputs, false)
      assert.equal(options?.acceptDelayedBroadcast, false)
      assert.deepEqual(outputs?.map(output => output.satoshis), [recipientFee])
      return syntheticAction(outputs!)
    }
    const recipientWallet = new ProtoWallet(recipientKey)
    const anyone = (await new ProtoWallet('anyone').getPublicKey({ identityKey: true })).publicKey
    recipientWallet.internalizeAction = async ({ tx, outputs, description }) => {
      assert.equal(description, 'MessageBox delivery payment')
      assert.equal(outputs.length, 1)
      const [output] = outputs
      assert.equal(output.outputIndex, 0)
      assert.equal(output.protocol, 'wallet payment')
      assert.ok(output.paymentRemittance)
      const { derivationPrefix, derivationSuffix, senderIdentityKey } = output.paymentRemittance
      assert.equal(senderIdentityKey, anyone)
      const { publicKey } = await recipientWallet.getPublicKey({
        protocolID: [2, '3241645161d8'],
        keyID: derivationPrefix + ' ' + derivationSuffix,
        counterparty: senderIdentityKey,
        forSelf: true,
      })
      const transaction = Transaction.fromAtomicBEEF(tx)
      assert.equal(transaction.outputs[0].satoshis, recipientFee)
      assert.equal(transaction.outputs[0].lockingScript.toHex(),
        new P2PKH().lock(PublicKey.fromString(publicKey).toAddress()).toHex())
      return { accepted: true, isMerge: false }
    }

    let request: any
    let quote: unknown
    let sent: unknown
    let listed: unknown
    let acknowledged: unknown
    function attach(wallet: ProtoWallet, identity: string) {
      const client = new MessageBoxClient({
        host: origin, walletClient: wallet, serverIdentityKeysByHost: { [origin]: operator },
      })
      client.authFetch.fetch = async (url, options) => {
        const endpoint = new URL(String(url))
        assert.equal(endpoint.origin, origin)
        const method = options?.method ?? 'GET'
        const fields = method === 'GET'
          ? Object.fromEntries(endpoint.searchParams)
          : JSON.parse(String(options?.body))
        const exchange = await dispatch(method, endpoint.pathname, identity, fields)
        if (endpoint.pathname === '/permissions/quote') quote = exchange
        if (endpoint.pathname === '/sendMessage') { request = fields; sent = exchange }
        if (endpoint.pathname === '/listMessages' && listed == null) listed = exchange
        if (endpoint.pathname === '/acknowledgeMessage') acknowledged = exchange
        return Response.json(exchange.body, { status: exchange.status, headers: { 'x-bsv-auth-identity-key': operator } })
      }
      return client
    }

    const input = process.env.MESSAGEBOX_RECIPIENT_ONLY_INPUT
    if (input == null) {
      const client = attach(senderWallet, sender)
      assert.deepEqual(await client.getMessageBoxQuote({ recipient, messageBox }, origin), {
        deliveryFee: 0, recipientFee, deliveryAgentIdentityKey: operator,
      })
      const result = await client.sendMessage({
        recipient, messageBox, messageId, body, checkPermissions: true,
        skipEncryption: true, maximumPayment: recipientFee,
      }, origin)
      assert.equal(result.messageId, messageId)
    } else {
      const capture = JSON.parse(await readFile(input, 'utf8'))
      assert.equal(capture.upstream, upstream)
      request = capture.request
      assert.deepEqual(request.message, { messageBox, messageId, recipient, body })
      const exchange = await dispatch('POST', '/sendMessage', sender, request)
      assert.equal(exchange.status, 200, JSON.stringify(exchange.body))
    }

    assert.deepEqual(
      request.payment.outputs.map((output: any) => [output.outputIndex, output.protocol, output.paymentRemittance.senderIdentityKey]),
      [[0, 'wallet payment', anyone]],
    )
    const receiver = attach(recipientWallet, recipient)
    const received = await receiver.listMessages({ messageBox, host: origin, messageId })
    assert.equal(received.length, 1)
    assert.equal(received[0].messageId, messageId)
    assert.equal(received[0].sender, sender)
    assert.equal(received[0].body, body)
    assert.equal(received[0].paymentOutcome, 'internalized')
    assert.equal(await receiver.acknowledgeMessage({ messageIds: [messageId], host: origin }), 'success')
    assert.deepEqual(await receiver.listMessages({ messageBox, host: origin, messageId }), [])

    const replay = await dispatch('POST', '/sendMessage', sender, {
      ...request, message: { ...request.message, messageId: 'recipient-only-replay' },
    })
    assert.equal(replay.status, 409)
    assert.equal((replay.body as { code: string }).code, 'ERR_PAYMENT_REPLAYED')
    assert.deepEqual(await receiver.listMessages({ messageBox, host: origin }), [])
    const replayClaim = await db('payment_replays').first()
    assert.equal(replayClaim.expires_at, null)
    assert.equal(await db.schema.hasTable('message_payment_intents'), false)

    const output = process.env.MESSAGEBOX_RECIPIENT_ONLY_OUTPUT
    if (output != null) {
      await writeFile(output, JSON.stringify({ upstream, sender, operator, request, quote, sent, listed, acknowledged }, null, 2) + '\n', { flag: 'wx' })
    }
    console.log((input == null ? 'TS client' : 'Rust client wire') + ' → pinned TS routes: 0/19 sats, recipient output 0, acceptance then ack, permanent replay refusal')
  } finally {
    await db.destroy()
  }
}

main().catch(error => { console.error(error); process.exitCode = 1 })
