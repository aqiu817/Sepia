import { useEffect, useState } from 'react'
import { Server } from 'lucide-react'
import { api } from '../api'
import { createPoll } from '../polling'
import { formatRequestDateTime } from '../analytics'
import { formatVersion } from '../self-update'
import {
  contactTone,
  replicaSyncState,
  siteErrorKey,
  siteHttpStatus,
  type SitePairing,
  type SiteState,
} from '../site'
import { useLocale, useTranslation, useWorkspace } from '../workspace'
import { InfoTip, StatusText } from './UI'

const SITE_POLL_MS = 15000

/**
 * System → site status: each side of a primary/replica pair shows the state
 * of the other as it last saw it. A primary with at least one pairing lists
 * its replicas (administrators) or their totals (every role); a replica
 * shows whether its primary keeps answering and which configuration version
 * it applied. Nothing renders for an unpaired primary or a replica whose
 * link is missing.
 */
export function SiteStatusCard() {
  const { session } = useWorkspace()
  const t = useTranslation()
  const locale = useLocale()
  const [state, setState] = useState<SiteState | null>(null)
  const [site] = useState(() => createPoll<SiteState>(
    (options) => api('/api/v1/site', options),
    setState,
    () => {},
  ))

  useEffect(() => {
    void site.poll()
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') void site.poll()
    }, SITE_POLL_MS)
    return () => {
      site.invalidate()
      window.clearInterval(timer)
    }
  }, [site])

  if (!state) return null
  const syncErrorText = (code: string) => {
    const key = siteErrorKey(code)
    return key ? t(key, { status: siteHttpStatus(code) }) : code
  }

  if (state.role === 'replica') {
    const link = state.link
    if (!link) return null
    return (
      <section className="settings-card glass-panel">
        <div className="settings-card-title">
          <div>
            <h3>
              <Server size={15} />
              {t('systemPrimaryStatus')}
            </h3>
          </div>
        </div>
        <dl className="system-facts">
          <div>
            <dt>{t('siteContactState')}</dt>
            <dd>
              <StatusText tone={contactTone(link.contact_state)}>
                {link.contact_state === 'online'
                  ? t('siteContactOnline')
                  : link.contact_state === 'offline' ? t('siteContactOffline') : t('siteContactNever')}
              </StatusText>
            </dd>
          </div>
          <div>
            <dt>{t('sitePrimaryName')}</dt>
            <dd>{link.primary_name || '—'}</dd>
          </div>
          <div>
            <dt>{t('sitePrimaryAddressLabel')}</dt>
            <dd><code>{link.primary_url}</code></dd>
          </div>
          <div>
            <dt>{t('sitePrimaryVersion')}</dt>
            <dd className="mono tabular">{formatVersion(link.primary_version ?? '')}</dd>
          </div>
          <div>
            <dt>{t('siteSyncedVersion')}</dt>
            <dd className="tabular">{link.last_sync_version}</dd>
          </div>
          <div>
            <dt>{t('siteLastSync')}</dt>
            <dd className="tabular">
              {link.last_sync_at ? formatRequestDateTime(link.last_sync_at, locale) : t('siteNeverSynced')}
            </dd>
          </div>
          <div>
            <dt>{t('siteLastContact')}</dt>
            <dd className="tabular">
              {link.last_contact_at ? formatRequestDateTime(link.last_contact_at, locale) : t('siteContactNever')}
            </dd>
          </div>
          <div>
            <dt>{t('siteSyncProblem')}</dt>
            <dd>{link.last_sync_error ? syncErrorText(link.last_sync_error) : '—'}</dd>
          </div>
        </dl>
      </section>
    )
  }

  const summary = state.replicas
  if (!summary || summary.total === 0) return null
  const pairings = session?.role === 'admin' ? state.pairings ?? [] : []
  return (
    <section className="settings-card glass-panel">
      <div className="settings-card-title">
        <div>
          <h3>
            <Server size={15} />
            {t('systemReplicasStatus')}
            <InfoTip text={t('sitePairingsHint')} />
          </h3>
          <p>
            {t('systemReplicasSummary', {
              total: summary.total,
              online: summary.online,
              behind: summary.behind,
              outdated: summary.outdated,
            })}
          </p>
        </div>
      </div>
      {pairings.length > 0 && (
        <ul className="system-site-list">
          {pairings.map((pairing) => (
            <SiteReplicaRow key={pairing.id} pairing={pairing} configVersion={state.config_version} />
          ))}
        </ul>
      )}
      {pairings.length === 0 && <p className="setting-note">{t('siteAdminOnly')}</p>}
    </section>
  )
}

/** One replica as its primary last saw it. */
function SiteReplicaRow({ pairing, configVersion }: { pairing: SitePairing; configVersion: number }) {
  const t = useTranslation()
  const locale = useLocale()
  const sync = replicaSyncState(pairing)
  return (
    <li className="system-site-row">
      <div className="system-site-row-head">
        <strong>{pairing.name}</strong>
        <StatusText tone={pairing.online ? 'positive' : 'danger'}>
          {pairing.online ? t('siteContactOnline') : t('siteContactOffline')}
        </StatusText>
      </div>
      <dl className="system-facts">
        <div>
          <dt>{t('siteReplicaVersion')}</dt>
          <dd className="mono tabular">
            {pairing.replica_version ? formatVersion(pairing.replica_version) : '—'}
            {pairing.outdated && <span className="system-site-note">{t('siteVersionOutdated')}</span>}
          </dd>
        </div>
        <div>
          <dt>{t('siteReplicaConfig')}</dt>
          <dd className="tabular">
            {sync === 'current'
              ? t('siteSyncCurrent', { version: pairing.sync_version ?? 0 })
              : sync === 'behind'
                ? t('siteSyncBehind', { count: configVersion - (pairing.sync_version ?? 0) })
                : t('siteSyncNever')}
          </dd>
        </div>
        <div>
          <dt>{t('sitePairingLastSeen')}</dt>
          <dd className="tabular">
            {pairing.last_seen_at ? formatRequestDateTime(pairing.last_seen_at, locale) : t('siteNeverSeen')}
            {pairing.last_ip && <span className="system-site-note">{pairing.last_ip}</span>}
          </dd>
        </div>
      </dl>
    </li>
  )
}
