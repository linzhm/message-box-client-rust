// Public, unsigned fixture using a fabricated previous output.
import { LockingScript, Transaction, UnlockingScript, type CreateActionOutput } from '@bsv/sdk'

export function syntheticAction(outputs: readonly CreateActionOutput[], sourceScript = '51') {
  const origin = new Transaction(1, [], [{ satoshis: 1000, lockingScript: LockingScript.fromHex(sourceScript) }])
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
