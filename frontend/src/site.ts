import type { TranslationKey } from './i18n'

export type SiteRole = 'primary' | 'replica'

export type ReplicaLink = {
  primary_url: string
  primary_name: string | null
  pairing_id: number
  last_sync_at: string | null
  last_sync_version: number
  last_sync_error: string | null
  sync_count: number
  backfill_count: number
  backfill_through: string | null
  /** When the primary last answered this replica, the build it announced and the gateway's verdict on that contact. */
  last_contact_at: string | null
  primary_version: string | null
  contact_state?: SiteContactState
}

/** Whether a site saw the other side answer recently enough (the gateway judges the window). */
export type SiteContactState = 'never' | 'online' | 'offline'

export type SitePairing = {
  id: number
  name: string
  created_at: string
  last_seen_at: string | null
  last_ip: string | null
  /** What the replica last reported: its build and the configuration version it applied. */
  replica_version: string | null
  sync_version: number | null
  online: boolean
  behind: boolean
  outdated: boolean
}

/** How a primary's replicas add up; every role sees the counts, administrators also the list. */
export type SiteReplicasSummary = { total: number; online: number; behind: number; outdated: number }

/** Whether a replica has applied the primary's current configuration. */
export function replicaSyncState(pairing: Pick<SitePairing, 'behind' | 'sync_version'>): 'never' | 'behind' | 'current' {
  if (pairing.sync_version === null) return 'never'
  return pairing.behind ? 'behind' : 'current'
}

/** The status tone of a site's last contact with the other side. */
export function contactTone(state: SiteContactState | undefined): 'positive' | 'danger' | 'neutral' {
  if (state === 'online') return 'positive'
  if (state === 'offline') return 'danger'
  return 'neutral'
}

export type SiteComparison = {
  local_providers: number
  primary_providers: number
  local_routes: number
  primary_routes: number
  local_keys: number
  primary_keys: number
}

export type SiteState = {
  role: SiteRole
  config_version: number
  link: ReplicaLink | null
  local: { providers: number; routes: number; keys: number }
  pairings?: SitePairing[]
  replicas?: SiteReplicasSummary
  ok?: boolean
}

export type PairResult = {
  status: 'confirm' | 'paired'
  comparison: SiteComparison
  link: ReplicaLink | null
  sync_error: string | null
}

/** The stage a manual sync job (`/api/v1/site/sync`) is in, or how it ended. */
export type SiteSyncPhase = 'backfill' | 'manifest' | 'snapshot' | 'apply' | 'refresh' | 'done' | 'failed'

/**
 * A manual site sync job: the stage the sync is in and, once it ended, the
 * site value with `ok` plus the failure's code for a failed sync.
 */
export type SiteSyncJob = {
  started_at: string
  phase: SiteSyncPhase
  result: SiteState | null
  error: string | null
}

/** Whether a `POST /api/v1/site/sync` answer is a job (the sync runs on) rather than the site value an older gateway answered directly. */
export function isSiteSyncJob(value: SiteState | SiteSyncJob): value is SiteSyncJob {
  return 'phase' in value
}

/** The translation key naming a running sync's stage; null once the job ended. */
export function siteSyncPhaseKey(phase: SiteSyncPhase): TranslationKey | null {
  switch (phase) {
    case 'backfill':
      return 'siteSyncPhaseBackfill'
    case 'manifest':
      return 'siteSyncPhaseManifest'
    case 'snapshot':
      return 'siteSyncPhaseSnapshot'
    case 'apply':
      return 'siteSyncPhaseApply'
    case 'refresh':
      return 'siteSyncPhaseRefresh'
    default:
      return null
  }
}

export function siteRoleOf(value: unknown): SiteRole {
  return value === 'replica' ? 'replica' : 'primary'
}

/** Codes `replication.rs` stores and answers for a failed sync or pairing. */
const syncErrorKeys: Record<string, TranslationKey> = {
  token_rejected: 'replicaErrorTokenRejected',
  not_a_primary: 'replicaErrorNotAPrimary',
  unreachable: 'replicaErrorUnreachable',
  timed_out: 'replicaErrorTimedOut',
  invalid_response: 'replicaErrorInvalidResponse',
  apply_failed: 'replicaErrorApplyFailed',
  invalid_primary_url: 'replicaErrorInvalidUrl',
  invalid_pairing_token: 'replicaErrorInvalidToken',
}

/** The HTTP status an `http_status:NNN` code carries, '' for any other code. */
export function siteHttpStatus(code: string): string {
  return /^http_status:(\d{3})$/.exec(code)?.[1] ?? ''
}

/** The translation key of a gateway error code, or null when unknown. */
export function siteErrorKey(code: string | null | undefined): TranslationKey | null {
  if (!code) return null
  if (code in syncErrorKeys) return syncErrorKeys[code] ?? null
  const status = /^http_status:(\d{3})$/.exec(code)
  return status ? 'replicaErrorHttpStatus' : null
}

/** The primary address the gateway accepts: an http(s) origin, nothing else. */
export function normalizePrimaryUrl(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed || trimmed.length > 2048) return null
  let url: URL
  try {
    url = new URL(trimmed)
  } catch {
    return null
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return null
  if (!url.host || url.username || url.password || url.search || url.hash) return null
  return url.origin
}

export function normalizePairingToken(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed || trimmed.length > 512 || /\s/.test(trimmed)) return null
  return trimmed
}

/** The pairing name the gateway accepts (1–64 characters). */
export function normalizePairingName(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed || [...trimmed].length > 64) return null
  return trimmed
}

/**
 * Workspace settings that describe THIS site and stay editable on a replica.
 * Mirrors `LOCAL_SETTINGS` in `backend/src/replication.rs`; every other key
 * is mirrored from the primary.
 */
export const siteLocalSettingKeys: readonly string[] = [
  'workspace_name',
  'gateway_deployment',
  'gateway_protocol',
  'gateway_host',
  'gateway_port',
  'sing_box_path',
  'update_mirrors',
]

/** Whether a gateway settings key can be saved on a replica. */
export function isSiteLocalSetting(key: string): boolean {
  return siteLocalSettingKeys.includes(key)
}

/**
 * The rows of the comparison table shown before a primary becomes a replica.
 */
export function comparisonRows(comparison: SiteComparison): { key: TranslationKey; local: number; primary: number }[] {
  return [
    { key: 'siteCountProviders', local: comparison.local_providers, primary: comparison.primary_providers },
    { key: 'siteCountRoutes', local: comparison.local_routes, primary: comparison.primary_routes },
    { key: 'siteCountKeys', local: comparison.local_keys, primary: comparison.primary_keys },
  ]
}
