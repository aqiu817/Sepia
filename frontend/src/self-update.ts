// In-app gateway update flow: pure helpers shared by the About settings tab
// and its restart polling. Kept free of React/DOM so node:test can exercise it.

export type UpdateCheckResult = {
  current_version: string
  latest_version: string
  update_available: boolean
  release_notes: string
  published_at: string | null
  release_url: string
  platform_supported: boolean
}

// The gateway's snapshot of the update job it runs off the apply request
// (GET /api/v1/update/status).
export type UpdatePhase = 'idle' | 'downloading' | 'verifying' | 'restarting' | 'failed'
export type UpdateStatus = {
  phase: UpdatePhase
  version: string | null
  downloaded_bytes: number
  total_bytes: number | null
  error: string | null
}

const UPDATE_PHASES: readonly UpdatePhase[] = ['idle', 'downloading', 'verifying', 'restarting', 'failed']
const IDLE_UPDATE: UpdateStatus = { phase: 'idle', version: null, downloaded_bytes: 0, total_bytes: null, error: null }

export function formatVersion(version: string) {
  return version ? `v${version}` : '—'
}

// Reads the job snapshot defensively: an unknown phase is not followed, and a
// missing size stays unknown instead of becoming a made-up figure.
export function parseUpdateStatus(value: unknown): UpdateStatus {
  if (!value || typeof value !== 'object') return IDLE_UPDATE
  const field = (name: string) => (value as Record<string, unknown>)[name]
  const phase = field('phase')
  if (typeof phase !== 'string' || !UPDATE_PHASES.includes(phase as UpdatePhase)) return IDLE_UPDATE
  const version = field('version')
  const downloaded = field('downloaded_bytes')
  const total = field('total_bytes')
  const error = field('error')
  return {
    phase: phase as UpdatePhase,
    version: typeof version === 'string' ? version : null,
    downloaded_bytes: typeof downloaded === 'number' && Number.isFinite(downloaded) ? downloaded : 0,
    total_bytes: typeof total === 'number' && Number.isFinite(total) ? total : null,
    error: typeof error === 'string' ? error : null,
  }
}

export function updateActive(status: UpdateStatus) {
  return status.phase === 'downloading' || status.phase === 'verifying' || status.phase === 'restarting'
}

// Whole percent of a known archive size; null while the size is unknown.
export function updatePercent(status: UpdateStatus) {
  if (!status.total_bytes) return null
  return Math.min(100, Math.floor((status.downloaded_bytes / status.total_bytes) * 100))
}

// Phase the console resumes in when it finds an update already running.
export function resumedUpdatePhase(status: UpdateStatus): 'idle' | 'applying' | 'restarting' {
  if (status.phase === 'restarting') return 'restarting'
  return updateActive(status) ? 'applying' : 'idle'
}

export function updateButtonLabel(
  phase: 'idle' | 'checking' | 'applying' | 'restarting',
  check: UpdateCheckResult | null,
  labels: { check: string; checking: string; apply: string; applying: string; restarting: string },
) {
  if (phase === 'checking') return labels.checking
  if (phase === 'applying') return labels.applying
  if (phase === 'restarting') return labels.restarting
  if (check?.update_available) return labels.apply
  return labels.check
}

export function updateActionEnabled(
  phase: 'idle' | 'checking' | 'applying' | 'restarting',
  check: UpdateCheckResult | null,
) {
  if (phase !== 'idle') return false
  if (!check) return true
  return check.update_available ? check.platform_supported : true
}

export function restartFinished(previousVersion: string, observedVersion: string) {
  return Boolean(previousVersion) && Boolean(observedVersion) && observedVersion !== previousVersion
}

export type FollowOutcome =
  { kind: 'restarted' } | { kind: 'failed'; error: string } | { kind: 'timeout' } | { kind: 'cancelled' }

// Follows the update the gateway runs in the background until the new version
// answers, the job fails, or the restart exceeds `restartTimeoutMs`. A failed
// read means the gateway is unreachable (it restarts during the update), not
// that the update failed: only a `failed` snapshot reports one. A download may
// take as long as it keeps progressing; the timeout bounds the restart and an
// unreachable gateway only.
export async function followUpdate(
  previousVersion: string,
  read: () => Promise<{ status: UpdateStatus | null; version: string }>,
  options: {
    signal?: AbortSignal
    initialStatus?: UpdateStatus | null
    intervalMs?: number
    restartTimeoutMs?: number
    sleep?: (ms: number) => Promise<void>
    now?: () => number
    onStatus?: (status: UpdateStatus) => void
  } = {},
): Promise<FollowOutcome> {
  const intervalMs = options.intervalMs ?? 1500
  const restartTimeoutMs = options.restartTimeoutMs ?? 120000
  const sleep = options.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)))
  const now = options.now ?? Date.now
  let sawRestart = options.initialStatus?.phase === 'restarting'
  let deadline = sawRestart ? now() + restartTimeoutMs : null
  for (;;) {
    await sleep(intervalMs)
    if (options.signal?.aborted) return { kind: 'cancelled' }
    const { status, version } = await read()
    if (options.signal?.aborted) return { kind: 'cancelled' }
    if (status) options.onStatus?.(status)
    if (status?.phase === 'failed') return { kind: 'failed', error: status.error ?? '' }
    if (restartFinished(previousVersion, version)) return { kind: 'restarted' }
    const restarting = status?.phase === 'restarting'
    if (restarting || (!status && !version)) {
      sawRestart ||= restarting
      deadline ??= now() + restartTimeoutMs
    } else if (!sawRestart || status?.phase === 'downloading' || status?.phase === 'verifying') {
      sawRestart = false
      deadline = null
    }
    if (deadline !== null && now() >= deadline) return { kind: 'timeout' }
  }
}

// The topbar's update hint (`GET /api/v1/update/hint`): the gateway's cached
// release lookup, readable by every console role. The gateway refreshes a
// stale lookup in the background, so a read may come back with `refreshing`.
export type UpdateHint = {
  latest_version: string | null
  update_available: boolean
  platform_supported: boolean
  checked_at: string | null
  error: string | null
}

export type UpdateHintRead = { hint: UpdateHint | null; refreshing: boolean }

const UNKNOWN_HINT: UpdateHint = {
  latest_version: null,
  update_available: false,
  platform_supported: false,
  checked_at: null,
  error: null,
}

export function parseUpdateHint(value: unknown): UpdateHintRead {
  if (!value || typeof value !== 'object') return { hint: null, refreshing: false }
  const raw = value as Record<string, unknown>
  const source = raw.hint
  const hint: UpdateHint = source && typeof source === 'object'
    ? {
        latest_version: typeof (source as UpdateHint).latest_version === 'string' ? (source as UpdateHint).latest_version : null,
        update_available: (source as UpdateHint).update_available === true,
        platform_supported: (source as UpdateHint).platform_supported === true,
        checked_at: typeof (source as UpdateHint).checked_at === 'string' ? (source as UpdateHint).checked_at : null,
        error: typeof (source as UpdateHint).error === 'string' ? (source as UpdateHint).error : null,
      }
    : UNKNOWN_HINT
  return { hint, refreshing: raw.refreshing === true }
}

/** Browser-local version the operator chose not to be reminded about (a newer release still shows). */
export const IGNORED_UPDATE_KEY = 'sepia.update-ignored.v1'

export function readIgnoredUpdate(): string | null {
  try {
    const value = localStorage.getItem(IGNORED_UPDATE_KEY)
    return value && /^[0-9A-Za-z.+-]{1,64}$/.test(value) ? value : null
  } catch {
    return null
  }
}

/** `null` clears the ignored version. */
export function writeIgnoredUpdate(version: string | null) {
  try {
    if (version) localStorage.setItem(IGNORED_UPDATE_KEY, version)
    else localStorage.removeItem(IGNORED_UPDATE_KEY)
  } catch {
    // Storage unavailable: the hint stays as it is.
  }
}

/** Whether the topbar shows its update icon for this read: a named newer release the operator has not ignored. */
export function updateHintAvailable(hint: UpdateHint | null, ignoredVersion: string | null = null): boolean {
  const latest = hint?.latest_version
  return Boolean(hint?.update_available) && Boolean(latest) && latest !== ignoredVersion
}
