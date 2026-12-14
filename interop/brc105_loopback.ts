// Actual authenticated protocol over a disposable 127.0.0.1 fixture.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import express from 'express'
import { createAuthMiddleware } from '@reference/auth'
import { createPaymentMiddleware } from '@reference/payment'
import { calculateConfiguredRequestPrice } from '@reference/pricing'
import { KnexPaymentReplayStore } from '@reference/payment-replay'
import { postAuth, preAuth } from '@reference/routes'
import { bindMessageBoxRuntime } from '@reference/runtime'
import { createInteropDatabase } from './test_database'
import { createInterface } from 'node:readline'
import {
  AuthFetch, Beef, P2PKH, PrivateKey, ProtoWallet, PublicKey,
  type CreateActionArgs,
} from '@bsv/sdk'
import { syntheticAction } from './synthetic_payment'

const publicIdentity = (scalar: number) => new PrivateKey(scalar).toPublicKey().toString()
const operator = publicIdentity(3)
const recipient = publicIdentity(4)
const list = { messageBox: 'request-payment', limit: 1 }
const paymentPrice = 55
const allRoutes = process.env.MESSAGEBOX_ALL_ROUTES === '1'
const routePrices = [61, 55, 50, 50, 50, 50, 50, 50, 50]
const lostReceipt = process.env.MESSAGEBOX_LOST_RECEIPT === '1'
type SentPayment = { payment?: string, contentType: string, body: RequestInit['body'] }

async function assertReplay(auth: AuthFetch, url: string, options: Record<string, unknown>, wire: SentPayment) {
  const replay = await auth.fetch(url, {
    ...options, allowPayments: false,
    headers: {
      'content-type': wire.contentType,
      ...(wire.payment === undefined ? {} : { 'x-bsv-payment': wire.payment }),
    },
    body: wire.body as string | Uint8Array,
  })
  assert.equal(replay.status, 409)
  assert.equal((await replay.json()).code, 'ERR_PAYMENT_REPLAYED')
  assert.equal(replay.headers.has('x-bsv-payment-satoshis-paid'), false)
}

async function fixture(mode: 'header' | 'multipart', paidClient?: string, runtimePricing = false) {
  const directory = await mkdtemp(join(tmpdir(), 'messagebox-brc105-'))
  try {
    const replay = await runFixture(directory, mode, paidClient, runtimePricing)
    if (allRoutes) {
      assert(replay)
      await runFixture(directory, mode, undefined, true, replay)
    }
  } finally {
    await rm(directory, { recursive: true, force: true })
  }
}

async function runFixture(directory: string, mode: 'header' | 'multipart', paidClient: string | undefined, runtimePricing: boolean, replay?: SentPayment) {
  const executable = process.env.MESSAGEBOX_BRC105_HTTP_FIXTURE
  assert(executable)
  const child = spawn(executable, [], {
    stdio: ['ignore', 'pipe', 'inherit'],
    env: {
      ...(lostReceipt ? { AUTH_TEST_DELAY_PAID_RECEIPT: '1' } : {}),
      ...(allRoutes ? { AUTH_TEST_ROUTE_PRICES: '1' } : {}),
      AUTH_TEST_DB: join(directory, 'fixture.sqlite'),
      AUTH_TEST_REQUEST_PAYMENT: runtimePricing ? `runtime-${mode}` : mode,
    },
  })
  const completed = once(child, 'exit')
  const lines = createInterface({ input: child.stdout })
  try {
    const received = await Promise.race([
      once(lines, 'line').then(([port]) => Number(port)),
      completed.then(([code]) => { throw new Error(`fixture exited early (${code})`) }),
    ])
    assert(Number.isInteger(received) && received > 0)
    const origin = `http://127.0.0.1:${received}`
    if (replay) {
      const auth = new AuthFetch(new ProtoWallet(new PrivateKey(2)) as any)
      await assertReplay(auth, origin + '/acknowledgeMessage', {
        method: 'POST', expectedIdentityKey: operator, requireMutualAuth: true,
      }, replay)
      console.log('Restarted Rust process, same SQLite, original ack payment rejected with 409')
      return
    }
    if (paidClient) await exercisePaidClient(paidClient, origin, mode, !runtimePricing)
    else return await exercise(origin, mode, 'Rust', mode === 'multipart')
  } finally {
    lines.close()
    child.kill()
    await completed
  }
}

async function exercise(origin: string, mode: 'header' | 'multipart', runtime: 'Rust' | 'TS', mixed: boolean) {
  let prepared: ReturnType<typeof syntheticAction> | undefined
  let preparationCount = 0
  let syntheticSubmitCount = 0
  const wallet = new ProtoWallet(new PrivateKey(2))
  wallet.abortAction = async () => { throw new Error('unexpected fixture rollback') }
  wallet.createAction = async (args: CreateActionArgs) => {
    if (args.options?.sendWith !== undefined) {
      assert.deepEqual(args.options.sendWith, [prepared?.txid])
      assert.equal(args.options.acceptDelayedBroadcast, false)
      syntheticSubmitCount++
      return { sendWithResults: [{ txid: prepared!.txid, status: 'unproven' }] }
    }
    preparationCount++
    assert.equal(args.options?.noSend, true)
    assert.equal(args.options?.randomizeOutputs, false)
    assert(args.outputs)
    assert.equal(args.outputs.length, 1)
    assert.equal(args.outputs[0].satoshis, allRoutes ? routePrices[preparationCount - 1] : paymentPrice)
    prepared = syntheticAction(args.outputs)
    return prepared
  }

  const attempts: string[] = []
  let sentPayment: SentPayment | undefined
  const local: typeof fetch = async (url, init) => {
    assert.equal(new URL(String(url)).origin, origin)
    const headers = new Headers(init?.headers)
    const payment = headers.get('x-bsv-payment') ?? undefined
    const contentType = headers.get('content-type') ?? ''
    if (payment || contentType.startsWith('multipart/form-data;')) {
      if (payment) attempts.push(payment)
      sentPayment = { payment, contentType, body: init?.body }
    }
    return fetch(url, { ...init, redirect: 'error' })
  }
  const auth = new AuthFetch(wallet as any, undefined, undefined, undefined, { responseTimeoutMs: 3000 }, local)
  const options = {
    method: 'POST', expectedIdentityKey: operator, requireMutualAuth: true,
    headers: { 'content-type': 'application/json' },
    paymentRetryAttempts: lostReceipt ? 3 : 1,
    paymentTransport: mode === 'multipart' ? { maxPaymentHeaderBytes: 64 } : {},
  }
  if (allRoutes) {
    const owner = publicIdentity(2)
    const cases: [string, object?][] = [
      ['/sendMessage', { message: { recipient: owner, messageBox: 'prices', messageId: 'price-one', body: 'x' } }],
      ['/listMessages', { messageBox: 'prices', limit: 1 }],
      ['/acknowledgeMessage', { messageIds: ['price-one'] }],
      ['/registerDevice', { fcmToken: 'synthetic-pricing-device', deviceId: 'pricing', platform: 'web' }],
      ['/devices'],
      ['/permissions/set', { messageBox: 'prices', recipientFee: 19 }],
      ['/permissions/get?messageBox=prices'],
      ['/permissions/list'],
      [`/permissions/quote?recipient=${owner}&messageBox=prices`],
    ]
    assert.deepEqual(cases.map(([path]) => path.split('?')[0]).sort(), postAuth.map(route => route.path).sort())
    let replay: SentPayment | undefined
    for (const [i, [path, fields]] of cases.entries()) {
      const config = fields ? { ...options, body: JSON.stringify(fields) }
        : { method: 'GET', expectedIdentityKey: operator, requireMutualAuth: true }
      const reply = await auth.fetch(origin + path, config)
      assert.equal(reply.status, 200, path)
      assert.equal(reply.headers.get('x-bsv-payment-satoshis-paid'), String(routePrices[i]))
      const result = await reply.json()
      if (i === 1) assert.equal(result.messages[0].messageId, 'price-one')
      if (i === 2) replay = sentPayment
      if (i === 4) assert(result.devices.some((d: any) => d.deviceId === 'pricing'))
      if (i === 6) assert.equal(result.permission.recipientFee, 19)
      if (i === 7) assert(result.permissions.some((p: any) => p.messageBox === 'prices' && p.recipientFee === 19))
      if (i === 8) assert.equal(result.quote.recipientFee, 19)
      console.log('TS → Rust', path.split('?')[0], routePrices[i])
    }
    assert.equal(preparationCount, 9)
    assert.equal(syntheticSubmitCount, 9)
    assert(replay?.payment)
    return replay
  }
  const listUrl = origin + '/listMessages'
  const inquiry = await auth.fetch(listUrl, { ...options, body: JSON.stringify(list), allowPayments: false })
  assert.equal(inquiry.status, 402)
  assert.equal(inquiry.headers.get('x-bsv-payment-satoshis-required'), '55')
  assert.equal(inquiry.headers.get('x-bsv-payment-transports'), mode === 'multipart' ? 'header,multipart' : 'header')
  assert.equal(preparationCount, 0)

  const paid = await auth.fetch(listUrl, mode === 'multipart' ? {
    ...options, headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({ messageBox: list.messageBox }).toString(),
  } : { ...options, body: JSON.stringify(list) })
  if (lostReceipt) {
    assert.equal(paid.status, 409)
    assert.equal((await paid.json()).code, 'ERR_PAYMENT_REPLAYED')
    assert.equal(paid.headers.has('x-bsv-payment-satoshis-paid'), false)
    assert.equal(attempts.length, 2)
    assert.equal(attempts[0], attempts[1])
    assert.equal(preparationCount, 1)
    assert.equal(syntheticSubmitCount, 1)
    console.log('TS → Rust timeout after admission, one submission, identical replay returned 409')
    return
  }
  assert.equal(paid.status, 200)
  assert.equal(paid.headers.get('x-bsv-payment-satoshis-paid'), '55')
  assert.deepEqual((await paid.json()).messages, [])
  assert(sentPayment)
  const wire = sentPayment
  assert.equal(wire.contentType.startsWith('multipart/form-data;'), mode === 'multipart')
  assert.equal(wire.payment === undefined, mode === 'multipart')
  assert.equal(preparationCount, 1)
  assert.equal(syntheticSubmitCount, 1)
  await assertReplay(auth, listUrl, options, wire)
  assert.equal(preparationCount, 1)

  if (mixed) {
    await exerciseRecipientFee(auth, origin, options, local, () => sentPayment)
    assert.equal(preparationCount, 2)
    assert.equal(syntheticSubmitCount, 2)
  }
  console.log(`TS AuthFetch → ${runtime} signed HTTP ${mode}: 402, 55-sat receipt, 409 exact payment replay`)
}

async function exerciseRecipientFee(
  auth: AuthFetch, origin: string, options: Record<string, unknown>,
  local: typeof fetch, lastPayment: () => SentPayment | undefined,
) {
  const quote = await auth.fetch(`${origin}/permissions/quote?recipient=${recipient}&messageBox=paidbox`, {
    expectedIdentityKey: operator, allowPayments: false,
  })
  assert.equal(quote.status, 200)
  assert.deepEqual((await quote.json()).quote, { deliveryFee: 7, recipientFee: 19 })

  const derivationPrefix = Buffer.from('public synthetic recipient prefix').toString('base64')
  const derivationSuffix = Buffer.from('public synthetic recipient suffix').toString('base64')
  const anyone = new ProtoWallet('anyone')
  const child = await anyone.getPublicKey({
    protocolID: [2, '3241645161d8'],
    keyID: `${derivationPrefix} ${derivationSuffix}`,
    counterparty: recipient,
  })
  const lockingScript = new P2PKH().lock(PublicKey.fromString(child.publicKey).toAddress()).toHex()
  const { tx } = syntheticAction([{ satoshis: 19, lockingScript, outputDescription: 'Recipient message fee' }], '52')
  const message = {
    messageId: 'brc105-recipient-fee', messageBox: 'paidbox', recipient,
    body: 'public synthetic delivery body',
  }
  const payment = {
    tx, description: 'MessageBox delivery payment',
    outputs: [{
      outputIndex: 0, protocol: 'wallet payment',
      paymentRemittance: {
        derivationPrefix, derivationSuffix,
        senderIdentityKey: publicIdentity(1),
      },
    }],
  }
  const sent = await auth.fetch(origin + '/sendMessage', { ...options, body: JSON.stringify({ message, payment }) })
  assert.equal(sent.status, 200)
  assert.equal(sent.headers.get('x-bsv-payment-satoshis-paid'), '55')
  assert.equal((await sent.json()).results[0].messageId, message.messageId)
  const wire = lastPayment()
  assert(wire)
  await assertReplay(auth, origin + '/sendMessage', options, wire)
  const receiverWallet = new ProtoWallet(new PrivateKey(4))
  const receiver = new AuthFetch(receiverWallet as any, undefined, undefined, undefined, { responseTimeoutMs: 3000 }, local)
  const readOptions = {
    method: 'POST', allowPayments: false, expectedIdentityKey: operator,
    headers: { 'content-type': 'application/json' },
  }
  const listed = await receiver.fetch(origin + '/listMessages', { ...readOptions, body: JSON.stringify({ messageBox: message.messageBox }) })
  assert.equal(listed.status, 200)
  const read = (await listed.json()).messages[0]
  assert.equal(read.messageId, message.messageId)
  const envelope = JSON.parse(read.body)
  assert.equal(envelope.message, message.body)
  assert.deepEqual(envelope.payment.tx, tx)
  assert.deepEqual(envelope.payment.outputs, payment.outputs)
  const derived = await receiverWallet.getPublicKey({
    protocolID: [2, '3241645161d8'], keyID: `${derivationPrefix} ${derivationSuffix}`,
    forSelf: true, counterparty: 'anyone',
  })
  assert.equal(new P2PKH().lock(PublicKey.fromString(derived.publicKey).toAddress()).toHex(), lockingScript)
  receiverWallet.internalizeAction = async args => {
    assert.deepEqual(args.tx, tx)
    assert.deepEqual(args.outputs, payment.outputs)
    return { accepted: true, isMerge: false }
  }
  const accepted = await receiverWallet.internalizeAction(envelope.payment)
  assert.equal(accepted.accepted, true)
  const ack = await receiver.fetch(origin + '/acknowledgeMessage', {
    ...readOptions, body: JSON.stringify({ messageIds: [message.messageId] }),
  })
  assert.equal(ack.status, 200)
  const after = await receiver.fetch(origin + '/listMessages', { ...readOptions, body: JSON.stringify({ messageBox: message.messageBox }) })
  assert.deepEqual((await after.json()).messages, [])
  console.log('Combined request and recipient fees: legacy quote 7 sats, 55-sat request receipt, recipient-only 19-sat remittance and ack')
}

async function tsFixture(rustClient: string, mode: 'header' | 'multipart', automatic = false) {
  const directory = await mkdtemp(join(tmpdir(), 'messagebox-brc105-ts-'))
  const db = await createInteropDatabase()
  const wallet = new ProtoWallet(new PrivateKey(3))
  const replayStore = new KnexPaymentReplayStore(db)
  try {
    await db.schema.createTable('payment_replays', table => {
      table.string('transaction_id').primary()
      table.timestamp('created_at').notNullable()
      table.timestamp('expires_at').nullable()
    })
    await db('server_fees').insert({ message_box: 'paidbox', delivery_fee: 7 })
    await db('message_permissions').insert({ recipient, sender: null, sender_scope: '', message_box: 'paidbox', recipient_fee: 19 })
    bindMessageBoxRuntime({
      knex: db, wallet, paymentReplayStore: replayStore,
      async paymentTransactionVerifier(bytes) {
        return Beef.fromBinaryStrict(bytes).atomicTxid !== undefined
      },
    })
    let received = 0
    wallet.internalizeAction = async args => {
      assert.equal(args.description, 'Payment for request')
      assert.equal(args.outputs.length, 1)
      const output = args.outputs[0]
      assert.equal(output.outputIndex, 0)
      assert.equal(output.protocol, 'wallet payment')
      const remittance = output.paymentRemittance!
      assert.equal(remittance.senderIdentityKey, publicIdentity(2))
      const child = await wallet.getPublicKey({
        protocolID: [2, '3241645161d8'], forSelf: true,
        keyID: `${remittance.derivationPrefix} ${remittance.derivationSuffix}`,
        counterparty: remittance.senderIdentityKey,
      })
      const beef = Beef.fromBinaryStrict(args.tx)
      const actual = beef.findTxid(beef.atomicTxid!)!.tx!.outputs[0]
      assert.equal(actual.satoshis, allRoutes ? routePrices[received++] : 55)
      assert.equal(actual.lockingScript.toHex(), new P2PKH().lock(PublicKey.fromString(child.publicKey).toAddress()).toHex())
      return { accepted: true, isMerge: false }
    }

    const app = express()
    const paidStatuses: number[] = []
    const payments: string[] = []
    // Withhold the completed signed response below the authentication middleware.
    if (lostReceipt) app.use((req, res, next) => {
      const payment = req.get('x-bsv-payment')
      if (payment) {
        payments.push(payment)
        const end = res.end.bind(res)
        res.end = ((...args: Parameters<typeof end>) => {
          paidStatuses.push(res.statusCode)
          if (paidStatuses.length === 1) {
            assert.equal(res.getHeader('x-bsv-payment-satoshis-paid'), '55')
            return res
          }
          return end(...args)
        }) as typeof res.end
      }
      next()
    })
    if (mode === 'header') app.use(express.json())
    app.use(createAuthMiddleware({ wallet: wallet as any, captureRawBody: mode === 'multipart' }))
    // Optional SDK hints and a repeated signed challenge are test stimuli.
    // The default MessageBox app requests no application certificates.
    let prefix: string | undefined
    let firstPayment: string | undefined
    let attempts = 0
    if (automatic && !lostReceipt && !allRoutes) app.use((req, res, next) => {
      res.set('x-bsv-payment-known-txids', ['AB'.repeat(32), 'ignored', 'ab'.repeat(32)].join(','))
      if (mode === 'header' && req.path === '/listMessages') {
        const payment = req.get('x-bsv-payment')
        if (!payment) {
          res.once('finish', () => {
            if (res.statusCode === 402) prefix = String(res.getHeader('x-bsv-payment-derivation-prefix'))
          })
        } else {
          if (attempts === 4) {
            attempts++
            assert(prefix)
            res.status(402).set({
              'x-bsv-payment-derivation-prefix': prefix,
              'x-bsv-payment-satoshis-required': '56',
              'x-bsv-payment-version': '1.0',
              'x-bsv-payment-transports': 'header',
            }).json({ code: 'ERR_PAYMENT_REQUIRED' })
            return
          }
          firstPayment ??= payment
          assert.equal(payment, firstPayment)
          if (++attempts < 3) {
            assert(prefix)
            res.status(402).set({
              'x-bsv-payment-derivation-prefix': prefix,
              'x-bsv-payment-satoshis-required': '55',
              'x-bsv-payment-version': '1.0',
              'x-bsv-payment-transports': 'header',
            }).json({ code: 'ERR_PAYMENT_REQUIRED' })
            return
          }
        }
      }
      next()
    })
    app.use(createPaymentMiddleware({
      wallet: wallet as any, replayStore, enableMultipart: mode === 'multipart',
      calculateRequestPrice: request => allRoutes || request.path === '/sendMessage'
        || request.path === '/listMessages' && request.body?.messageBox === list.messageBox
        ? calculateConfiguredRequestPrice(request) : 0,
    }))
    for (const route of postAuth) {
      if (route.type === 'post') app.post(route.path, route.func as never)
      else if (route.type === 'get') app.get(route.path, route.func as never)
    }
    const listener = app.listen(0, '127.0.0.1')
    try {
      await once(listener, 'listening')
      const address = listener.address()
      assert(address && typeof address !== 'string')
      const origin = `http://127.0.0.1:${address.port}`
      if (allRoutes) {
        const child = spawn(rustClient, ['--ignored', '--exact', 'enabled_default_prices_cover_all_post_auth_routes', '--nocapture'], {
          stdio: 'inherit', env: { MESSAGEBOX_PAID_HTTP_ORIGIN: origin, MESSAGEBOX_ALL_ROUTES: '1' },
        })
        const [code] = await once(child, 'exit')
        assert.equal(code, 0)
        assert.equal(received, 9)
        assert.equal((await db('payment_replays').select('transaction_id')).length, 9)
        return
      }
      if (automatic) {
        if (lostReceipt) {
          await exercisePaidClient(rustClient, origin, mode, false)
          assert.deepEqual(paidStatuses, [200, 409])
          assert.equal(payments.length, 2)
          assert.equal(payments[0], payments[1])
          assert.equal((await db('payment_replays').select('transaction_id')).length, 1)
          console.log('Rust → TS timeout after signed 200, identical replay returned 409, one claim')
          return
        }
        await exercisePaidClient(rustClient, origin, mode, true, true)
        if (mode === 'header') assert.equal(attempts, 5) // three attempts, explicit replay and a separate changed challenge
        return
      }
      if (mode === 'header') await exercise(origin, 'header', 'TS', true)
      const auth = new AuthFetch(new ProtoWallet(new PrivateKey(2)) as any)
      const url = origin + '/listMessages'
      const response = await auth.fetch(url, {
        method: 'POST', expectedIdentityKey: operator, allowPayments: false,
        headers: { 'content-type': 'application/json' }, body: JSON.stringify(list),
      })
      assert.equal(response.status, 402)
      const input = join(directory, 'challenge.json')
      await writeFile(input, JSON.stringify({
        url, operator, body: list, status: response.status, multipart: mode === 'multipart',
        headers: Object.fromEntries(response.headers),
      }))
      const child = spawn(rustClient, ['--ignored', '--exact', 'prepared_header_round_trips_through_pinned_ts_authentication'], {
        stdio: 'inherit',
        env: { MESSAGEBOX_BRC105_HTTP_CHALLENGE: input },
      })
      const [code] = await once(child, 'exit')
      assert.equal(code, 0)
      console.log(`Rust SDK → pinned TS signed HTTP ${mode}: 55-sat receipt and 409 exact payment replay`)
    } finally {
      listener.closeAllConnections()
      await new Promise<void>((resolve, reject) => listener.close(error => error ? reject(error) : resolve()))
    }
  } finally {
    await db.destroy()
    await rm(directory, { recursive: true, force: true })
  }
}

async function exercisePaidClient(executable: string, origin: string, mode: 'header' | 'multipart', mixed: boolean, hint = false) {
  const child = spawn(executable, ['--ignored', '--exact', 'ordinary_client_negotiates_once_and_checks_the_signed_receipt'], {
    stdio: 'inherit',
    env: {
      ...(lostReceipt ? { MESSAGEBOX_LOST_RECEIPT: '1' } : {}),
      MESSAGEBOX_PAID_HTTP_ORIGIN: origin,
      ...(hint ? { MESSAGEBOX_HINT: '1' } : {}),
      MESSAGEBOX_PAID_HTTP_MODE: mode,
      ...(mixed ? { MESSAGEBOX_PAID_HTTP_MIXED: '1' } : {}),
    },
  })
  const [code] = await once(child, 'exit')
  assert.equal(code, 0)
  if (!lostReceipt) console.log(`Ordinary Rust Client: ${mode}, disabled/over-cap refusal, one authorized payment and receipt, 409 exact replay${mixed ? ', recipient-only body fee and ack' : ''}`)
}

async function main() {
  const paidClient = process.env.MESSAGEBOX_BRC105_PAID_CLIENT
  if (allRoutes) {
    assert(paidClient)
    assert.equal(process.env.MESSAGE_BOX_ROUTE_PRICES_JSON, undefined)
    assert.equal(process.env.MESSAGE_BOX_MONETIZATION_ENABLED, undefined)
    assert.deepEqual(preAuth.map(route => route.path).sort(), ['/health', '/healthz', '/ready'])
    for (const route of postAuth) {
      assert.equal(calculateConfiguredRequestPrice({ path: route.path } as express.Request), 0)
    }
    console.log('Default disabled: all nine TS request prices are zero')
    process.env.MESSAGE_BOX_MONETIZATION_ENABLED = 'true'
    await fixture('header', undefined, true)
    await tsFixture(paidClient, 'header', true)
    return
  }
  if (lostReceipt) {
    assert(paidClient)
    await tsFixture(paidClient, 'header', true)
    await fixture('header')
    return
  }
  if (paidClient) {
    await fixture('multipart')
    await fixture('header', paidClient, true)
    await fixture('multipart', paidClient)
    await tsFixture(paidClient, 'header', true)
    await tsFixture(paidClient, 'multipart', true)
    return
  }
  await fixture('header')
  await fixture('multipart')
  const rustClient = process.env.MESSAGEBOX_BRC105_RUST_CLIENT
  if (rustClient) {
    await tsFixture(rustClient, 'header')
    await tsFixture(rustClient, 'multipart')
  }
}
main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
