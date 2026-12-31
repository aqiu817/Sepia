export type FingerprintTone = 'positive' | 'warning' | 'danger' | 'neutral'
export type FingerprintDecisionKey =
  | 'plazaFingerprintScored'
  | 'plazaFingerprintPartial'
  | 'plazaFingerprintUnscorable'
  | 'plazaFingerprintNotModel'
  | 'plazaFingerprintFailed'

export type FingerprintDecision = {
  key: FingerprintDecisionKey
  tone: FingerprintTone
}

export function fingerprintDecisionInfo(decision: string): FingerprintDecision {
  switch (decision) {
    case 'scored':
      return { key: 'plazaFingerprintScored', tone: 'positive' }
    case 'partial':
      return { key: 'plazaFingerprintPartial', tone: 'warning' }
    case 'not_model':
      return { key: 'plazaFingerprintNotModel', tone: 'warning' }
    case 'failed':
      return { key: 'plazaFingerprintFailed', tone: 'danger' }
    case 'unscorable':
    default:
      return { key: 'plazaFingerprintUnscorable', tone: 'neutral' }
  }
}

export function formatFingerprintProbability(value: number | null | undefined): string | null {
  if (typeof value !== 'number' || !Number.isFinite(value)) return null
  return `${Math.round(Math.max(0, Math.min(1, value)) * 100)}%`
}

export type FingerprintCandidate = {
  model: string
  display_name: string
  family: string
  family_name: string
  score: number
  probability: number | null
}

export type FingerprintAnalysis = {
  decision: string
  prediction: string
  prediction_name: string
  family_prediction: string
  family_prediction_name: string
  results: FingerprintCandidate[]
  ranking_score: number | null
  probability: number | null
  probability_status: string
  used_outputs: number
  evidence: { label: string; reason: string }
}

export type FingerprintSample = {
  state: 'complete' | 'truncated' | 'failed'
  count: number
  expected_count: number
  first_byte_ms: number | null
  response_model: string | null
  response_id: string | null
  error: string | null
}

export type FingerprintResponse = {
  model: string
  built_at: string
  samples: FingerprintSample[]
  analysis: FingerprintAnalysis | null
  error: string | null
}

/** One stored test of a provider model, newest first in the history list. */
export type FingerprintRun = {
  id: number
  provider_id: number
  model: string
  decision: string
  prediction: string
  prediction_name: string
  probability: number | null
  error: string | null
  response: FingerprintResponse
  created_at: string
}

const fingerprintAutoKey = 'sepia.fingerprint-auto.v1'

/** Whether opening the fingerprint dialog starts a test at once. A
 * browser-local interface preference, off by default; only the literal
 * `true` enables it, and a blocked storage reads as off. */
export function readFingerprintAutoTest(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage === 'undefined'
    ? undefined
    : localStorage,
): boolean {
  if (!storage) return false
  try {
    return storage.getItem(fingerprintAutoKey) === 'true'
  } catch {
    return false
  }
}

export function writeFingerprintAutoTest(
  enabled: boolean,
  storage: Pick<Storage, 'setItem'> | undefined = typeof localStorage === 'undefined'
    ? undefined
    : localStorage,
): void {
  if (!storage) return
  try {
    storage.setItem(fingerprintAutoKey, enabled ? 'true' : 'false')
  } catch {
    // A full or blocked storage must not break the dialog; the choice simply
    // stays session-local.
  }
}

