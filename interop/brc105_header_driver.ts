import assert from 'node:assert/strict'
import { readFileSync, writeFileSync } from 'node:fs'
import { AuthFetch, Beef, P2PKH, PrivateKey, ProtoWallet, PublicKey, SimplifiedFetchTransport, Utils } from '@bsv/sdk'
import { createPaymentMiddleware } from '@reference/payment'
import { calculateConfiguredRequestPrice } from '@reference/pricing'
import { KnexPaymentReplayStore } from '@reference/payment-replay'
import { postAuth } from '@reference/routes'
import { bindMessageBoxRuntime } from '@reference/runtime'
import { createInteropDatabase } from './test_database'
import { syntheticAction } from './synthetic_payment.js'

async function main() {
  const upstream = '0eb7779e792bfe724a8ec5c7076c59704eccc414'
  const origin = 'http://127.0.0.1:5002'
  const path = '/listMessages'
  const body = { messageBox: 'brc105-fixture', limit: 1 }
  const price = 55
  const walletFor = (scalar: number) => new ProtoWallet(PrivateKey.fromHex(scalar.toString(16).padStart(64, '0')))
  const receiverWallet = walletFor(11)
  const payerWallet = walletFor(22)
  const operator = (await receiverWallet.getPublicKey({ identityKey: true })).publicKey
  const sender = (await payerWallet.getPublicKey({ identityKey: true })).publicKey
  const read = (file: string) => JSON.parse(readFileSync(file, 'utf8'))

  interface Reply {
    status: number
    headers: Record<string, string>
    body: unknown
  }

  const db = await createInteropDatabase()
  try {
    await db.schema.createTable('payment_replays', table => {
      table.string('transaction_id').primary()
      table.timestamp('created_at').notNullable()
      table.timestamp('expires_at').nullable()
    })
    const replayStore = new KnexPaymentReplayStore(db)
    bindMessageBoxRuntime({ knex: db, wallet: receiverWallet, paymentReplayStore: replayStore })
    await run(replayStore)
  } finally {
    await db.destroy()
  }

  async function run(replayStore: KnexPaymentReplayStore) {
    const route = postAuth.find(item => item.type === 'post' && item.path === path)
    assert.ok(route)

    function createGate() {
      let walletCalls = 0
      let dispatched = 0
      const middleware = createPaymentMiddleware({
        calculateRequestPrice: calculateConfiguredRequestPrice,
        replayStore,
        wallet: Object.assign(walletFor(11), {
          async internalizeAction(args: any) {
            walletCalls++
            assert.equal(args.description, 'Payment for request')
            assert.equal(args.outputs.length, 1)
            const [output] = args.outputs
            assert.equal(output.outputIndex, 0)
            assert.equal(output.protocol, 'wallet payment')
            const { derivationPrefix, derivationSuffix, senderIdentityKey } = output.paymentRemittance
            assert.equal(senderIdentityKey, sender)
            const child = await receiverWallet.getPublicKey({
              protocolID: [2, '3241645161d8'],
              keyID: `${derivationPrefix} ${derivationSuffix}`,
              counterparty: sender,
              forSelf: true,
            })
            const script = new P2PKH().lock(PublicKey.fromString(child.publicKey).toAddress())
            const beef = Beef.fromBinaryStrict(args.tx)
            const tx = beef.findTxid(beef.atomicTxid!)!.tx!
            assert.equal(tx.outputs[0].satoshis, price)
            assert.equal(tx.outputs[0].lockingScript.toHex(), script.toHex())
            return { accepted: true, isMerge: false }
          },
        }) as any,
      })

      async function dispatch(headers: Record<string, string>) {
        const request = { method: 'POST', path, body, headers, auth: { identityKey: sender } }
        const result: Reply = { status: 200, headers: {}, body: { status: 'success', messages: [] } }
        let receipt: unknown
        let downstream: Promise<unknown> | undefined
        const response = {
          status(code: number) { result.status = code; return this },
          set(values: Record<string, string>) { Object.assign(result.headers, values); return this },
          json(value: unknown) { result.body = value; return this },
        }
        await middleware(request as any, response as any, () => {
          dispatched++
          receipt = (request as any).payment
          downstream = Promise.resolve(route.func(request as never, response as never))
        })
        await downstream
        return { ...result, receipt }
      }
      return { dispatch, counts: () => ({ walletCalls, dispatched }) }
    }

    async function exerciseTsClient(rustChallenge?: Reply) {
      const gate = createGate()
      let prepared: ReturnType<typeof syntheticAction> | undefined
      let preparations = 0
      let submissions = 0
      let challenge: Reply | undefined
      let rawHeader: string | undefined
      const noNetwork: typeof fetch = async () => { throw new Error('unexpected network call') }
      const wallet = Object.assign(payerWallet, {
        async abortAction() { throw new Error('unexpected abort') },
        async createAction(args: any) {
          if (args.options.sendWith !== undefined) {
            assert.deepEqual(args.options.sendWith, [prepared?.txid])
            assert.equal(args.options.acceptDelayedBroadcast, false)
            submissions++
            return { sendWithResults: [{ txid: prepared!.txid, status: 'unproven' }] }
          }
          preparations++
          assert.equal(args.description, 'BRC-105 HTTP request payment')
          assert.equal(args.options.noSend, true)
          assert.equal(args.options.randomizeOutputs, false)
          assert.equal(args.options.acceptDelayedBroadcast, false)
          assert.equal(args.outputs.length, 1)
          assert.equal(args.outputs[0].satoshis, price)
          assert.equal(JSON.parse(args.outputs[0].customInstructions).payee, operator)
          prepared = syntheticAction(args.outputs)
          return prepared
        },
      })
      const client = new AuthFetch(wallet as any, undefined, undefined, undefined, {}, noNetwork)
      const decoder = new SimplifiedFetchTransport(origin, noNetwork)
      let listener: ((identity: string, bytes: number[]) => void) | undefined
      client.peers[origin] = {
        identityKey: operator,
        supportsMutualAuth: true,
        pendingCertificateRequests: [],
        peer: {
          listenForGeneralMessages(fn: typeof listener) { listener = fn; return 1 },
          stopListeningForGeneralMessages() { listener = undefined },
          async toPeer(bytes: number[], expected: string) {
            assert.equal(expected, operator)
            const request = decoder.deserializeRequestPayload(bytes)
            assert.equal(request.method, 'POST')
            assert.equal(request.urlPostfix, path)
            assert.deepEqual(JSON.parse(Buffer.from(request.body).toString()), body)
            const supplied = request.headers['x-bsv-payment']
            const reply = supplied === undefined
              ? (challenge = rustChallenge ?? await gate.dispatch(request.headers))
              : await gate.dispatch(request.headers)
            if (supplied !== undefined) rawHeader = supplied
            const headers = Object.entries(reply.headers)
            const writer = new Utils.Writer().write(bytes.slice(0, 32))
              .writeVarIntNum(reply.status).writeVarIntNum(headers.length)
            for (const [name, value] of headers) {
              writer.writeVarIntNum(Buffer.byteLength(name)).write(Buffer.from(name))
              writer.writeVarIntNum(Buffer.byteLength(value)).write(Buffer.from(value))
            }
            const responseBody = Buffer.from(JSON.stringify(reply.body))
            writer.writeVarIntNum(responseBody.length).write(responseBody)
            listener!(operator, writer.toArray())
          },
        },
      } as any
      const response = await client.fetch(origin + path, {
        method: 'POST', body: JSON.stringify(body),
        headers: { 'content-type': 'application/json' },
        expectedIdentityKey: operator,
      })
      assert.equal(challenge?.status, 402)
      assert.equal(challenge?.headers['x-bsv-payment-satoshis-required'], '55')
      assert.equal(challenge?.headers['x-bsv-payment-transports'], 'header')
      assert.equal(response.status, 200)
      assert.equal(response.headers.get('x-bsv-payment-satoshis-paid'), String(price))
      const listed = await response.json()
      assert.equal(listed.status, 'success')
      assert.deepEqual(listed.messages, [])
      assert.equal(preparations, 1)
      assert.equal(submissions, 1)
      assert(rawHeader)
      assert.deepEqual(gate.counts(), { walletCalls: 1, dispatched: 1 })
      const replay = await gate.dispatch({ 'x-bsv-payment': rawHeader })
      assert.equal(replay.status, 409)
      assert.equal((replay.body as any).code, 'ERR_PAYMENT_REPLAYED')
      assert.deepEqual(gate.counts(), { walletCalls: 2, dispatched: 1 })
      return { upstream, operator, sender, price, path, body, challenge, rawHeader, txid: prepared!.txid }
    }

    const rustChallenge = process.env.MESSAGEBOX_BRC105_RUST_CHALLENGE
    const result = await exerciseTsClient(rustChallenge ? read(rustChallenge).challenge : undefined)
    const fixtureOutput = process.env.MESSAGEBOX_BRC105_TS_OUTPUT
    if (fixtureOutput) writeFileSync(fixtureOutput, JSON.stringify(result, null, 2) + '\n')
    const rustPayment = process.env.MESSAGEBOX_BRC105_RUST_PAYMENT
    if (rustPayment) {
      const { rawHeader, txid } = read(rustPayment)
      const gate = createGate()
      const paid = await gate.dispatch({ 'x-bsv-payment': rawHeader })
      assert.equal(paid.status, 200)
      assert.equal(paid.headers['x-bsv-payment-satoshis-paid'], String(price))
      assert.equal((paid.receipt as any).txid, txid)
      const receiptFile = process.env.MESSAGEBOX_BRC105_TS_RECEIPT
      if (receiptFile) writeFileSync(receiptFile, JSON.stringify({
        operator, paid: paid.headers['x-bsv-payment-satoshis-paid'],
      }) + '\n')
      const replay = await gate.dispatch({ 'x-bsv-payment': rawHeader })
      assert.equal(replay.status, 409)
      assert.deepEqual(gate.counts(), { walletCalls: 2, dispatched: 1 })
      console.log('Rust header → pinned TS middleware: 55 sats, receipt, no downstream replay')
    }
    console.log(`Pinned TS AuthFetch → TS middleware: ${rustChallenge ? 'Rust-issued' : 'TS-issued'} challenge, bounded synthetic wallet, receipt, replay`)
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
