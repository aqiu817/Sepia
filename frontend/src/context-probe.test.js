import test from 'node:test'
import assert from 'node:assert/strict'
import {
  contextProbeCostMicros,
  contextProbeOutcomeInfo,
  contextProbeVerdict,
  mapContextProbeJob,
} from './api.ts'

const rawJob = (overrides = {}) => ({
  started_at: '2026-12-31T12:00:00+00:00',
  provider_id: 7,
  model: 'gpt-a',
  phase: 'probing',
  advertised_tokens: 128000,
  probes: [],
  result: null,
  error: null,
  ...overrides,
})

test('maps a running job with null fields normalized', () => {
  const job = mapContextProbeJob(rawJob({
    probes: [{ tokens: 127936, outcome: 'rejected_overflow', latency_ms: 42, error: 'context_length_exceeded' }],
  }))
  assert.equal(job.startedAt, '2026-12-31T12:00:00+00:00')
  assert.equal(job.providerId, 7)
  assert.equal(job.model, 'gpt-a')
  assert.equal(job.phase, 'probing')
  assert.equal(job.advertisedTokens, 128000)
  assert.deepEqual(job.probes, [{ tokens: 127936, outcome: 'rejected_overflow', latencyMs: 42, error: 'context_length_exceeded' }])
  assert.equal(job.result, null)
  assert.equal(job.error, '')
})

test('maps a finished job with its measured window', () => {
  const job = mapContextProbeJob(rawJob({
    phase: 'done',
    probes: [
      { tokens: 127936, outcome: 'rejected_overflow', latency_ms: 40, error: null },
      { tokens: 1024, outcome: 'accepted', latency_ms: 12, error: null },
    ],
    result: { fits_advertised: false, lower_bound: 36864, upper_bound: 40960 },
  }))
  assert.equal(job.phase, 'done')
  assert.deepEqual(job.probes[0], { tokens: 127936, outcome: 'rejected_overflow', latencyMs: 40, error: '' })
  assert.deepEqual(job.result, { fitsAdvertised: false, lowerBound: 36864, upperBound: 40960 })
  assert.equal(job.error, '')
})

test('maps a failed job with its error', () => {
  const job = mapContextProbeJob(rawJob({
    phase: 'failed',
    probes: [{ tokens: 8128, outcome: 'error', latency_ms: 5, error: 'upstream HTTP 400' }],
    error: 'upstream HTTP 400',
  }))
  assert.equal(job.phase, 'failed')
  assert.equal(job.result, null)
  assert.equal(job.error, 'upstream HTTP 400')
  assert.equal(job.probes[0].outcome, 'error')
})

test('ladder outcomes map to visible labels and tones', () => {
  assert.deepEqual(contextProbeOutcomeInfo('accepted'), { key: 'plazaContextProbeAccepted', tone: 'positive' })
  assert.deepEqual(contextProbeOutcomeInfo('rejected_overflow'), { key: 'plazaContextProbeOverflow', tone: 'warning' })
  assert.deepEqual(contextProbeOutcomeInfo('error'), { key: 'plazaContextProbeError', tone: 'danger' })
})

test('verdict is null until a result exists, then fits or narrows', () => {
  assert.equal(contextProbeVerdict(mapContextProbeJob(rawJob())), null)
  assert.equal(contextProbeVerdict(mapContextProbeJob(rawJob({ phase: 'failed', error: 'boom' }))), null)

  const fits = contextProbeVerdict(mapContextProbeJob(rawJob({
    phase: 'done',
    advertised_tokens: 8192,
    result: { fits_advertised: true, lower_bound: 8128, upper_bound: null },
  })))
  assert.deepEqual(fits, { key: 'plazaContextProbeFits', tone: 'positive', lower: 8128, upper: null, advertised: 8192 })

  const narrower = contextProbeVerdict(mapContextProbeJob(rawJob({
    phase: 'done',
    result: { fits_advertised: false, lower_bound: 36864, upper_bound: 40960 },
  })))
  assert.deepEqual(narrower, { key: 'plazaContextProbeNarrower', tone: 'warning', lower: 36864, upper: 40960, advertised: 128000 })
})

test('cost estimate bills the advertised window once at the per-million input rate', () => {
  // 128000 tokens at $3 per million = $0.384 = 384000 micros.
  assert.equal(contextProbeCostMicros(128000, 3000000), 384000)
  assert.equal(contextProbeCostMicros(8192, 150000), 1229)
  assert.equal(contextProbeCostMicros(128000, null), null)
  assert.equal(contextProbeCostMicros(128000, 0), null)
  assert.equal(contextProbeCostMicros(0, 3000000), null)
})