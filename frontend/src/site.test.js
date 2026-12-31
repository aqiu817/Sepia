import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  comparisonRows,
  contactTone,
  isSiteLocalSetting,
  normalizePairingName,
  normalizePairingToken,
  normalizePrimaryUrl,
  replicaSyncState,
  siteErrorKey,
  siteHttpStatus,
  siteLocalSettingKeys,
  siteRoleOf,
  siteSyncPhaseKey,
  isSiteSyncJob,
} from './site.ts'
import { siteLocalServerSettingKeys } from './settings.ts'

test('siteRoleOf keeps the two gateway roles and falls back to primary', () => {
  assert.equal(siteRoleOf('replica'), 'replica')
  assert.equal(siteRoleOf('primary'), 'primary')
  assert.equal(siteRoleOf('secondary'), 'primary')
  assert.equal(siteRoleOf(undefined), 'primary')
})

test('normalizePrimaryUrl accepts a bare http(s) origin only', () => {
  assert.equal(normalizePrimaryUrl(' https://sepia.example.com/ '), 'https://sepia.example.com')
  assert.equal(normalizePrimaryUrl('http://127.0.0.1:5000'), 'http://127.0.0.1:5000')
  assert.equal(normalizePrimaryUrl('https://user:pass@sepia.example.com'), null)
  assert.equal(normalizePrimaryUrl('ftp://sepia.example.com'), null)
  assert.equal(normalizePrimaryUrl('https://sepia.example.com?token=1'), null)
  assert.equal(normalizePrimaryUrl('https://sepia.example.com#x'), null)
  assert.equal(normalizePrimaryUrl('sepia.example.com'), null)
  assert.equal(normalizePrimaryUrl(''), null)
})

test('pairing tokens and names reject blanks, whitespace and oversized input', () => {
  assert.equal(normalizePairingToken('  sepia_replica_abc  '), 'sepia_replica_abc')
  assert.equal(normalizePairingToken(''), null)
  assert.equal(normalizePairingToken('two tokens'), null)
  assert.equal(normalizePairingToken('x'.repeat(513)), null)
  assert.equal(normalizePairingName('  office '), 'office')
  assert.equal(normalizePairingName('   '), null)
  assert.equal(normalizePairingName('站'.repeat(64)), '站'.repeat(64))
  assert.equal(normalizePairingName('站'.repeat(65)), null)
})

test('site-local settings mirror the gateway rule and drive the settings lock', () => {
  for (const key of ['workspace_name', 'gateway_host', 'gateway_port', 'sing_box_path', 'update_mirrors']) {
    assert.equal(isSiteLocalSetting(key), true, key)
  }
  for (const key of ['max_attempts', 'log_bodies', 'privacy_enabled', 'model_normalize_router_prefixes']) {
    assert.equal(isSiteLocalSetting(key), false, key)
  }
  assert.deepEqual([...siteLocalServerSettingKeys()].sort(), ['deployment', 'host', 'port', 'protocol', 'singBoxPath', 'updateMirrors', 'workspace'])
  assert.equal(siteLocalSettingKeys.length, 7)
})

test('sync error codes map to translated keys, HTTP statuses included', () => {
  assert.equal(siteErrorKey('token_rejected'), 'replicaErrorTokenRejected')
  assert.equal(siteErrorKey('apply_failed'), 'replicaErrorApplyFailed')
  assert.equal(siteErrorKey('http_status:502'), 'replicaErrorHttpStatus')
  assert.equal(siteHttpStatus('http_status:502'), '502')
  assert.equal(siteHttpStatus('http_status:'), '')
  assert.equal(siteHttpStatus('unreachable'), '')
  assert.equal(siteErrorKey('something_new'), null)
  assert.equal(siteErrorKey(null), null)
  assert.equal(siteErrorKey(undefined), null)
})

test('a sync answer is a job when it carries a phase, and each running stage has its name', () => {
  const site = { role: 'replica', config_version: 3, link: null, local: { providers: 0, routes: 0, keys: 0 } }
  assert.equal(isSiteSyncJob({ ...site, ok: true }), false)
  assert.equal(isSiteSyncJob({ started_at: '2026-12-30T00:00:00Z', phase: 'snapshot', result: null, error: null }), true)
  assert.deepEqual(
    ['backfill', 'manifest', 'snapshot', 'apply', 'refresh'].map((phase) => siteSyncPhaseKey(phase)),
    ['siteSyncPhaseBackfill', 'siteSyncPhaseManifest', 'siteSyncPhaseSnapshot', 'siteSyncPhaseApply', 'siteSyncPhaseRefresh'],
  )
  // An ended job shows a result or an error, not a stage.
  assert.equal(siteSyncPhaseKey('done'), null)
  assert.equal(siteSyncPhaseKey('failed'), null)
})

test('comparison rows list channels, routes and keys in order', () => {
  const rows = comparisonRows({
    local_providers: 4,
    primary_providers: 1,
    local_routes: 2,
    primary_routes: 3,
    local_keys: 0,
    primary_keys: 5,
  })
  assert.deepEqual(rows.map((row) => [row.key, row.local, row.primary]), [
    ['siteCountProviders', 4, 1],
    ['siteCountRoutes', 2, 3],
    ['siteCountKeys', 0, 5],
  ])
})

test('replicaSyncState and contactTone read the primary-side status flags', () => {
  assert.equal(replicaSyncState({ behind: true, sync_version: null }), 'never')
  assert.equal(replicaSyncState({ behind: true, sync_version: 3 }), 'behind')
  assert.equal(replicaSyncState({ behind: false, sync_version: 3 }), 'current')
  assert.equal(contactTone('online'), 'positive')
  assert.equal(contactTone('offline'), 'danger')
  assert.equal(contactTone('never'), 'neutral')
  assert.equal(contactTone(undefined), 'neutral')
})
