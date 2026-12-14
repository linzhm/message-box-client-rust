// Pinned single-send client and ordinary post-auth routes with unsigned fixtures.
import assert from 'node:assert/strict'
import { readFile, writeFile } from 'node:fs/promises'
import { P2PKH, PrivateKey, ProtoWallet, PublicKey, Transaction, type CreateActionOutput } from '@bsv/sdk'
import { MessageBoxClient } from '@reference/messagebox-client'
import { up as createPaymentIntents } from '@reference/payment-intents'
import { KnexPaymentReplayStore } from '@reference/payment-replay'
import { postAuth } from '@reference/routes'
import { bindMessageBoxRuntime } from '@reference/runtime'
import { createInteropDatabase } from './test_database'
import { syntheticAction } from './synthetic_payment'

const upstream = '0eb7779e792bfe724a8ec5c7076c59704eccc414'
const host = 'http://127.0.0.1:5002'
const mode = process.env.MESSAGEBOX_SINGLE_CASE ?? 'combined'
assert.ok(['operator-only', 'combined', 'split'].includes(mode))
const messageBox = 'legacy-single-' + mode
const messageId = 'legacy-single-message'
const body = 'public synthetic single-send body'
const recipientFee = mode === 'operator-only' ? 0 : 19
const operatorFee = 37
const operatorWallet = new ProtoWallet(new PrivateKey(11))
const senderWallet = new ProtoWallet(new PrivateKey(22))
const receiverWallet = new ProtoWallet(new PrivateKey(33))
const operator = (awaitKey(operatorWallet))
const sender = (awaitKey(senderWallet))
const recipient = (awaitKey(receiverWallet))
const change: CreateActionOutput = {
  satoshis: 5,
  lockingScript: '51',
  outputDescription: 'Synthetic unassigned change',
}

function awaitKey(wallet: ProtoWallet) {
  return wallet.getPublicKey({ identityKey: true }).then(key => key.publicKey)
}

type Exchange = { status: number; body: any }

async function dispatch(method: string, path: string, identityKey: string, fields: unknown): Promise<Exchange> {
  const route = postAuth.find(route => route.type === method.toLowerCase() && route.path === path)
  assert.ok(route, path)
  const reply: Exchange = { status: 200, body: undefined }
  const res = {
    status(code: number) { reply.status = code; return this },
    json(value: unknown) { reply.body = value; return this },
  }
  await route.func({
    auth: { identityKey },
    ...(method === 'GET' ? { query: fields } : { body: fields }),
  } as never, res as never)
  return reply
}

async function checkOutput(wallet: ProtoWallet, tx: number[], output: any, amount: number, identity: string) {
  assert.equal(output.protocol, 'wallet payment')
  const { derivationPrefix, derivationSuffix, senderIdentityKey } = output.paymentRemittance
  assert.equal(senderIdentityKey, identity)
  const { publicKey } = await wallet.getPublicKey({
    protocolID: [2, '3241645161d8'], keyID: derivationPrefix + ' ' + derivationSuffix,
    counterparty: senderIdentityKey, forSelf: true,
  })
  const actual = Transaction.fromAtomicBEEF(tx).outputs[output.outputIndex]
  assert.equal(actual.satoshis, amount)
  assert.equal(actual.lockingScript.toHex(), new P2PKH().lock(PublicKey.fromString(publicKey).toAddress()).toHex())
}

async function main() {
  const [operatorKey, senderKey, recipientKey] = await Promise.all([operator, sender, recipient])
  const anyone = await awaitKey(new ProtoWallet('anyone'))
  const db = await createInteropDatabase()
  try {
    await createPaymentIntents(db)
    await db.schema.createTable('payment_replays', table => {
      table.string('transaction_id').primary()
      table.timestamp('created_at').notNullable()
      table.timestamp('expires_at').nullable()
    })
    await db('server_fees').insert({ message_box: messageBox, delivery_fee: operatorFee })
    const permission = await dispatchWithRuntime()
    assert.equal(permission.status, 200)

    function dispatchWithRuntime() {
      bindMessageBoxRuntime({
        knex: db, wallet: operatorWallet, paymentReplayStore: new KnexPaymentReplayStore(db),
        async paymentTransactionVerifier(bytes) {
          const tx = Transaction.fromAtomicBEEF(bytes)
          assert.equal(tx.inputs[0].sourceTransaction?.inputs.length, 0)
          return true
        },
      })
      return dispatch('POST', '/permissions/set', recipientKey, { messageBox, recipientFee })
    }

    let walletAcceptances = 0
    operatorWallet.internalizeAction = async ({ tx, outputs, description }) => {
      assert.equal(description, 'MessageBox delivery payment')
      assert.equal(outputs.length, 1)
      await checkOutput(operatorWallet, tx, outputs[0], operatorFee, senderKey)
      walletAcceptances += 1
      return { accepted: true, isMerge: false }
    }
    let planned: readonly CreateActionOutput[] = []
    senderWallet.createAction = async ({ outputs, options, description }) => {
      assert.equal(description, 'MessageBox delivery payment')
      assert.equal(options?.randomizeOutputs, false)
      assert.equal(options?.acceptDelayedBroadcast, false)
      planned = outputs!
      assert.deepEqual(planned.map(output => output.satoshis), recipientFee > 0 ? [37, 19] : [37])
      return syntheticAction([...planned, change])
    }

    let request: any
    let quote: Exchange | undefined
    let sent: Exchange | undefined
    const listed: Exchange[] = []
    let acknowledged: Exchange | undefined
    let received = false

    function connect(wallet: ProtoWallet, caller: string) {
      const client = new MessageBoxClient({
        host, walletClient: wallet, serverIdentityKeysByHost: { [host]: operatorKey },
      })
      client.authFetch.fetch = async (url, options) => {
        const endpoint = new URL(String(url))
        assert.equal(endpoint.origin, host)
        const method = options?.method ?? 'GET'
        const fields = method === 'GET'
          ? Object.fromEntries(endpoint.searchParams)
          : JSON.parse(String(options?.body))
        if (mode === 'split' && endpoint.pathname === '/sendMessage' && fields.payment != null) {
          const [first, next] = fields.payment.outputs
          const synthetic = syntheticAction([planned[0], { ...planned[1], satoshis: 9 }, { ...planned[1], satoshis: 10 }, change])
          const customInstructions = JSON.stringify({ recipientIdentityKey: recipientKey })
          fields.payment.tx = synthetic.tx
          fields.payment.outputs = [first, { ...next, customInstructions }, { ...next, outputIndex: 2, customInstructions }]
        }
        const result = await dispatch(method, endpoint.pathname, caller, fields)
        if (endpoint.pathname === '/permissions/quote') quote = result
        if (endpoint.pathname === '/sendMessage') { request = fields; sent = result }
        if (endpoint.pathname === '/listMessages' && caller === recipientKey) listed.push(result)
        if (endpoint.pathname === '/acknowledgeMessage') {
          assert.equal(received, recipientFee > 0)
          acknowledged = result
        }
        return Response.json(result.body, { status: result.status, headers: { 'x-bsv-auth-identity-key': operatorKey } })
      }
      return client
    }

    const client = connect(senderWallet, senderKey)
    const input = process.env.MESSAGEBOX_PAID_SINGLE_INPUT
    if (input == null) {
      const result = await client.sendMessage({
        recipient: recipientKey, messageBox, messageId, body, checkPermissions: true,
        skipEncryption: true, maximumPayment: operatorFee + recipientFee,
      }, host)
      assert.equal(result.status, 'success')
      assert.equal(result.messageId, messageId)
    } else {
      const capture = JSON.parse(await readFile(input, 'utf8'))
      assert.equal(capture.upstream, upstream)
      request = capture.request
      assert.deepEqual(request.message, { recipient: recipientKey, messageBox, messageId, body })
      if (process.env.MESSAGEBOX_SINGLE_RECOVERY === '1') {
        await db.raw("CREATE TRIGGER fail_claim BEFORE INSERT ON payment_replays BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END")
        const failed = await dispatch('POST', '/sendMessage', senderKey, request)
        assert.equal(failed.status, 503)
        assert.equal(walletAcceptances, 1)
        assert.deepEqual((await dispatch('POST', '/listMessages', recipientKey, { messageBox })).body.messages, [])
        await db.raw('DROP TRIGGER fail_claim')
      }
      sent = await dispatch('POST', '/sendMessage', senderKey, request)
      assert.equal(sent.status, 200, JSON.stringify(sent.body))
    }
    assert.equal(walletAcceptances, 1)
    const amounts = mode === 'split' ? [9, 10] : recipientFee > 0 ? [19] : []
    assert.deepEqual(Transaction.fromAtomicBEEF(request.payment.tx).outputs.map(output => output.satoshis), [37, ...amounts, 5])
    const recipientOutputs = request.payment.outputs.slice(1)
    receiverWallet.internalizeAction = async ({ tx, outputs, description }) => {
      assert.equal(description, 'MessageBox delivery payment')
      assert.deepEqual(tx, request.payment.tx)
      assert.equal(outputs.length, amounts.length)
      for (const [index, output] of outputs.entries()) {
        await checkOutput(receiverWallet, tx, output, amounts[index], anyone)
      }
      received = true
      return { accepted: true, isMerge: false }
    }

    const receiver = connect(receiverWallet, recipientKey)
    const rows = await receiver.listMessages({ messageBox, host, messageId })
    assert.equal(rows.length, 1)
    assert.equal(rows[0].messageId, messageId)
    assert.equal(rows[0].body, body)
    if (recipientFee > 0) assert.equal(rows[0].paymentOutcome, 'internalized')
    const raw = JSON.parse(listed[0].body.messages[0].body)
    assert.deepEqual(raw, {
      message: body,
      ...(recipientFee > 0 ? { payment: { ...request.payment, outputs: recipientOutputs } } : {}),
    })
    assert.equal(await receiver.acknowledgeMessage({ messageIds: [messageId], host }), 'success')
    assert.deepEqual(await receiver.listMessages({ messageBox, host }), [])
    const replay = await dispatch('POST', '/sendMessage', senderKey, request)
    assert.equal(replay.status, 409)
    assert.equal(replay.body.code, 'ERR_PAYMENT_REPLAYED')
    assert.equal(walletAcceptances, 1)

    const output = process.env.MESSAGEBOX_PAID_SINGLE_OUTPUT
    if (output != null) {
      await writeFile(output, JSON.stringify({
        upstream, mode, sender: senderKey, operator: operatorKey, recipientFee,
        request, quote, sent, listed: listed[0], acknowledged,
      }, null, 2) + '\n', { flag: 'wx' })
    }

    senderWallet.createAction = async () => { throw new Error('free path called wallet') }
    const free = await client.sendMessage({
      recipient: recipientKey, messageBox: 'inbox', body, messageId: 'free-single',
      checkPermissions: true, skipEncryption: true, maximumPayment: 0,
    }, host)
    assert.equal(free.status, 'success')
    assert.equal(walletAcceptances, 1)
    console.log((input == null ? 'TS client' : 'Rust client wire') +
      ' → pinned TS: ' + mode + ', 37/' + recipientFee + ' sats, scoped receipt, ack, replay, free')
  } finally {
    await db.destroy()
  }
}

main().catch(error => { console.error(error); process.exitCode = 1 })
