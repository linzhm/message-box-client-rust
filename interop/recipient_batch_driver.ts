// Pinned MessageBox paid batch through the normal client and post-auth handlers.
import assert from 'node:assert/strict'
import { readFile, writeFile } from 'node:fs/promises'
import { P2PKH, PrivateKey, ProtoWallet, PublicKey, Transaction } from '@bsv/sdk'
import { MessageBoxClient } from '@reference/messagebox-client'
import { KnexPaymentReplayStore } from '@reference/payment-replay'
import { up as createPaymentIntents } from '@reference/payment-intents'
import { postAuth } from '@reference/routes'
import { bindMessageBoxRuntime } from '@reference/runtime'
import { createInteropDatabase } from './test_database'
import { syntheticAction } from './synthetic_payment'

const upstream = '0eb7779e792bfe724a8ec5c7076c59704eccc414'
const host = 'http://127.0.0.1:5002'
const caseName = process.env.MESSAGEBOX_OPERATOR_FEE_CASE ?? 'recipient-only'
assert.ok(['recipient-only', 'operator-only', 'combined'].includes(caseName))
const operatorFee = caseName === 'recipient-only' ? 0 : 37
const messageBox = caseName === 'recipient-only' ? 'recipient-paid-batch-v1' : caseName + '-paid-batch-v1'
const ciphertext = 'AAECAwQFBgcICQ=='
const body = { encryptedMessage: ciphertext }
const senderKey = new PrivateKey(22)
const sender = senderKey.toPublicKey().toString()
const operatorKey = new PrivateKey(11)
const operator = operatorKey.toPublicKey().toString()
const receiverKeys = [new PrivateKey(33), new PrivateKey(44)]
const fees = caseName === 'operator-only' ? [0, 0] : [19, 23]
const totalRecipientFees = fees.reduce((total, fee) => total + fee, 0)
const ids = ['11'.repeat(32), '22'.repeat(32)]
const recipients = receiverKeys.map(key => key.toPublicKey().toString())
const blocked = operatorFee > 0 ? [new PrivateKey(55).toPublicKey().toString()] : []
const quotedRecipients = [...recipients, ...blocked]
const expectedSatoshis = [2 * operatorFee, ...fees].filter(fee => fee > 0)
const totalPayment = expectedSatoshis.reduce((total, amount) => total + amount, 0)
const offset = operatorFee > 0 ? 1 : 0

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
    let operatorAcceptances = 0
    const operatorWallet = new ProtoWallet(operatorKey)
    if (operatorFee > 0) {
      await createPaymentIntents(db)
      await db('server_fees').insert({ message_box: messageBox, delivery_fee: operatorFee })
      operatorWallet.internalizeAction = async ({ tx, outputs, description }) => {
        assert.equal(description, 'MessageBox delivery payment (batch)')
        assert.equal(outputs.length, 1)
        const [output] = outputs
        assert.equal(output.outputIndex, 0)
        assert.equal(output.protocol, 'wallet payment')
        assert.ok(output.paymentRemittance)
        const { derivationPrefix, derivationSuffix, senderIdentityKey } = output.paymentRemittance
        assert.equal(senderIdentityKey, sender)
        const { publicKey } = await operatorWallet.getPublicKey({
          protocolID: [2, '3241645161d8'], keyID: derivationPrefix + ' ' + derivationSuffix,
          counterparty: senderIdentityKey, forSelf: true,
        })
        const frame = Transaction.fromAtomicBEEF(tx).outputs[0]
        assert.equal(frame.satoshis, 2 * operatorFee)
        assert.equal(frame.lockingScript.toHex(), new P2PKH().lock(PublicKey.fromString(publicKey).toAddress()).toHex())
        operatorAcceptances += 1
        return { accepted: true, isMerge: false }
      }
    }
    bindMessageBoxRuntime({
      knex: db, paymentReplayStore: new KnexPaymentReplayStore(db),
      ...(operatorFee > 0 ? { wallet: operatorWallet } : {}),
      async paymentTransactionVerifier(bytes) {
        const tx = Transaction.fromAtomicBEEF(bytes)
        assert.equal(tx.inputs[0].sourceTransaction?.inputs.length, 0)
        assert.deepEqual(tx.outputs.map(output => output.satoshis), expectedSatoshis)
        return true
      },
    })
    for (const [index, recipient] of recipients.entries()) {
      assert.equal((await dispatch('POST', '/permissions/set', recipient, {
        messageBox, recipientFee: fees[index],
      })).status, 200)
    }

    for (const recipient of blocked) {
      assert.equal((await dispatch('POST', '/permissions/set', recipient, { messageBox, recipientFee: -1 })).status, 200)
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
      assert.deepEqual(outputs?.map(output => output.satoshis), expectedSatoshis)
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
        recipients: quotedRecipients, messageBox, body, skipEncryption: true, maximumPayment: totalPayment,
      }, host)
      assert.equal(result.status, 'success')
      assert.deepEqual(result.sent, recipients.map((recipient, index) => ({ recipient, messageId: ids[index] })))
      assert.deepEqual(result.blocked, blocked)
      assert.deepEqual(result.totals, {
        deliveryFees: operatorFee * quotedRecipients.length, recipientFees: totalRecipientFees,
        totalForPayableRecipients: operatorFee * quotedRecipients.length + totalRecipientFees,
      })
    } else {
      const capture = JSON.parse(await readFile(input, 'utf8'))
      assert.equal(capture.upstream, upstream)
      request = capture.request
      assert.deepEqual(request.message, {
        recipients, messageBox, messageId: ids, body: JSON.stringify(body),
      })
      if (process.env.MESSAGEBOX_LEGACY_RECOVERY === '1') {
        assert.ok(operatorFee > 0)
        await db.raw("CREATE TRIGGER fail_claim BEFORE INSERT ON payment_replays BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END")
        const first = await dispatch('POST', '/sendMessage', sender, request)
        assert.equal(first.status, 503)
        assert.equal(first.body.code, 'ERR_PAYMENT_UNAVAILABLE')
        assert.equal(operatorAcceptances, 1)
        for (const recipient of recipients) {
          assert.deepEqual((await dispatch('POST', '/listMessages', recipient, { messageBox })).body.messages, [])
        }
        await db.raw('DROP TRIGGER fail_claim')
      }
      sent = await dispatch('POST', '/sendMessage', sender, request)
      assert.equal(sent.status, 200, JSON.stringify(sent.body))
      assert.deepEqual(sent.body.results, recipients.map((recipient, index) => ({ recipient, messageId: ids[index] })))
    }

    const anyone = (await new ProtoWallet('anyone').getPublicKey({ identityKey: true })).publicKey
    assert.deepEqual(
      request.payment.outputs.map((output: any) => [output.outputIndex, output.paymentRemittance.senderIdentityKey]),
      [
        ...(operatorFee > 0 ? [[0, sender]] : []),
        ...fees.filter(fee => fee > 0).map((_, index) => [index + offset, anyone]),
      ],
    )
    const listed: Exchange[] = []
    const acknowledged: Exchange[] = []
    for (const [index, recipient] of recipients.entries()) {
      const receiverWallet = new ProtoWallet(receiverKeys[index])
      const expectsPayment = fees[index] > 0
      const expectedPayment = { ...request.payment, outputs: [request.payment.outputs[index + offset]] }
      let accepted = false
      let listedOnce = false
      receiverWallet.internalizeAction = async ({ tx, outputs, description }) => {
        assert.ok(expectsPayment)
        assert.equal(description, 'MessageBox delivery payment (batch)')
        assert.deepEqual(tx, expectedPayment.tx)
        assert.deepEqual(outputs, expectedPayment.outputs)
        const { derivationPrefix, derivationSuffix, senderIdentityKey } = expectedPayment.outputs[0].paymentRemittance
        const { publicKey } = await receiverWallet.getPublicKey({
          protocolID: [2, '3241645161d8'], keyID: derivationPrefix + ' ' + derivationSuffix,
          counterparty: senderIdentityKey, forSelf: true,
        })
        const output = Transaction.fromAtomicBEEF(tx).outputs[index + offset]
        assert.equal(output.satoshis, fees[index])
        assert.equal(output.lockingScript.toHex(), new P2PKH().lock(PublicKey.fromString(publicKey).toAddress()).toHex())
        accepted = true
        return { accepted: true, isMerge: false }
      }
      // The public shared ciphertext is a dummy fixture. Receipt verifies the
      // raw envelope and never treats these bytes as a real encrypted message.
      receiverWallet.decrypt = async () => ({ plaintext: [] })
      const receiver = connect(receiverWallet, recipient, (path, _, result) => {
        if (path === '/listMessages' && !listedOnce) {
          listed.push(result)
          listedOnce = true
        }
        if (path === '/acknowledgeMessage') {
          assert.equal(accepted, expectsPayment)
          acknowledged.push(result)
        }
      })
      const rows = await receiver.listMessages({ messageBox, host })
      assert.equal(rows.length, 1)
      assert.equal(rows[0].messageId, ids[index])
      if (expectsPayment) assert.equal(rows[0].paymentOutcome, 'internalized')
      const [stored] = listed[index].body.messages
      assert.deepEqual(JSON.parse(stored.body), {
        message: JSON.stringify(body), ...(expectsPayment ? { payment: expectedPayment } : {}),
      })
      assert.equal(await receiver.acknowledgeMessage({ messageIds: [ids[index]], host }), 'success')
      assert.deepEqual(await receiver.listMessages({ messageBox, host }), [])
    }

    const exactReplay = await dispatch('POST', '/sendMessage', sender, request)
    assert.equal(exactReplay.status, 409)
    assert.equal(exactReplay.body.code, 'ERR_PAYMENT_REPLAYED')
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
    assert.equal(operatorAcceptances, operatorFee > 0 ? 1 : 0)
    if (operatorFee > 0) {
      const intent = await db('message_payment_intents').first()
      assert.equal(intent.status, 'completed')
      const refused = await dispatch('POST', '/sendMessage', sender, {
        ...request, message: { ...request.message, recipients: quotedRecipients,
          messageId: [...ids, 'raw-blocked-row'] },
      })
      assert.equal(refused.status, 403)
      assert.deepEqual(refused.body.blockedRecipients, blocked)
      assert.equal(operatorAcceptances, 1)
    } else {
      assert.equal(await db.schema.hasTable('message_payment_intents'), false)
    }

    let partial
    if (input == null && operatorFee > 0) {
      const simulated = new MessageBoxClient({
        host, walletClient: wallet, serverIdentityKeysByHost: { [host]: operator },
      })
      simulated.authFetch.fetch = async url => {
        const path = new URL(String(url)).pathname
        const payload = path === '/permissions/quote'
          ? quote!.body
          : { ...sent!.body, results: sent!.body.results.slice(0, 1) }
        return Response.json(payload, { headers: { 'x-bsv-auth-identity-key': operator } })
      }
      partial = await simulated.sendMessageToRecipients({
        recipients: quotedRecipients, messageBox, body, skipEncryption: true, maximumPayment: totalPayment,
      }, host)
      assert.equal(partial.status, 'partial')
      assert.deepEqual(partial.sent, sent!.body.results.slice(0, 1))
      assert.deepEqual(partial.blocked, blocked)
    }

    const output = process.env.MESSAGEBOX_PAID_BATCH_OUTPUT
    if (output != null) {
      assert.ok(quote)
      assert.ok(sent)
      await writeFile(output, JSON.stringify({
        upstream, sender, operator, recipients, fees, ids, ciphertext, operatorFee, blocked, quotedRecipients,
        request, quote, sent, listed, acknowledged, partial,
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
      (operatorFee > 0
        ? ' → pinned TS: 74/' + totalRecipientFees + ' sats, blocked row filtered, operator output 0, isolated receipts, ack, replay, free batch'
        : ' → pinned TS: 0/42 sats, outputs 0 and 1, scoped receipts, acceptance and ack, replay refusal, free batch'))
  } finally {
    await db.destroy()
  }
}

main().catch(error => { console.error(error); process.exitCode = 1 })
