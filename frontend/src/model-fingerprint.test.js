import test from 'node:test'
import assert from 'node:assert/strict'
import {
  fingerprintDecisionInfo,
  formatFingerprintProbability,
  readFingerprintAutoTest,
  writeFingerprintAutoTest,
} from './model-fingerprint.ts'

test('maps SDK decisions to visible tones and labels', () => {
  assert.deepEqual(fingerprintDecisionInfo('scored'), { key: 'plazaFingerprintScored', tone: 'positive' })
  assert.deepEqual(fingerprintDecisionInfo('partial'), { key: 'plazaFingerprintPartial', tone: 'warning' })
  assert.deepEqual(fingerprintDecisionInfo('not_model'), { key: 'plazaFingerprintNotModel', tone: 'warning' })
  assert.deepEqual(fingerprintDecisionInfo('failed'), { key: 'plazaFingerprintFailed', tone: 'danger' })
  assert.deepEqual(fingerprintDecisionInfo('future_decision'), { key: 'plazaFingerprintUnscorable', tone: 'neutral' })
})

test('formats only real SDK confidence values', () => {
  assert.equal(formatFingerprintProbability(0.81234), '81%')
  assert.equal(formatFingerprintProbability(0), '0%')
  assert.equal(formatFingerprintProbability(null), null)
  assert.equal(formatFingerprintProbability(Number.NaN), null)
})

const memoryStorage = () => {
  const values = new Map()
  return {
    getItem: (key) => (values.has(key) ? values.get(key) : null),
    setItem: (key, value) => { values.set(key, String(value)) },
    values,
  }
}

test('auto-test preference defaults to off and round-trips under its versioned key', () => {
  assert.equal(readFingerprintAutoTest(undefined), false)
  const storage = memoryStorage()
  assert.equal(readFingerprintAutoTest(storage), false)
  writeFingerprintAutoTest(true, storage)
  assert.equal(storage.values.get('sepia.fingerprint-auto.v1'), 'true')
  assert.equal(readFingerprintAutoTest(storage), true)
  writeFingerprintAutoTest(false, storage)
  assert.equal(storage.values.get('sepia.fingerprint-auto.v1'), 'false')
  assert.equal(readFingerprintAutoTest(storage), false)
})

test('only the literal true enables auto-test; a blocked storage keeps it off', () => {
  const storage = memoryStorage()
  for (const raw of ['1', 'yes', 'TRUE', '']) {
    storage.setItem('sepia.fingerprint-auto.v1', raw)
    assert.equal(readFingerprintAutoTest(storage), false)
  }
  const blocked = {
    getItem: () => { throw new Error('storage blocked') },
    setItem: () => { throw new Error('storage blocked') },
  }
  assert.equal(readFingerprintAutoTest(blocked), false)
  writeFingerprintAutoTest(true, blocked)
  // The write is swallowed, so the choice stays session-local and the next
  // read still reports off instead of crashing the dialog.
  assert.equal(readFingerprintAutoTest(blocked), false)
})
