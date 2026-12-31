import { useEffect, useMemo, useRef, useState } from 'react'
import {
  Bot,
  ChevronRight,
  Filter,
  KeyRound,
  RefreshCw,
  Search,
  X,
} from 'lucide-react'
import { useWorkspace, useTranslation, useLocale, type RequestRecord } from '../workspace'
import { OriginSiteBadge, ProviderCell, RequestRunToggle, StatusBadge, ThinkingBadge } from '../components/UI'
import { Dropdown } from '../components/Dropdown'
import { api, mapRequest, type ApiLiveRequests, type ApiRequestPage } from '../api'
import { formatRequestDateTime } from '../analytics'
import { isActiveStatus, requestStatuses, statusMeta } from '../status'
import {
  elapsedSeconds,
  formatElapsedSeconds,
  hasActiveRequests,
  liveProgressMap,
  reconcileTargets,
  type LiveRequestProgress,
} from '../request-live'
import { resolveThemeMode, systemPrefersLight } from '../theme'
import { useLogPage } from '../components/LogPage'
import { RequestLogCards } from '../components/RequestLogCards'
import { groupUnsuccessfulRequests, requestEntries, type RequestGroup } from '../request-groups'
import { keyFilterOptions } from '../request-key-filter'
import { formatCount } from '../usage'
import { endpointMeta } from '../request-protocol'

export function RequestsTable({
  compact = false,
  groups,
  expandedGroups,
  onToggleGroup,
  onSelect,
  live,
  nowMs,
}: {
  compact?: boolean
  groups: RequestGroup[]
  /** Runs whose older requests are listed below their summary row. */
  expandedGroups: ReadonlySet<string>
  onToggleGroup: (key: string) => void
  onSelect: (row: RequestRecord) => void
  live?: Map<string, LiveRequestProgress>
  nowMs?: number
}) {
  const t = useTranslation()
  const locale = useLocale()
  const formatTokens = (value: string) => formatCount(Number(value.split(',').join('')), locale)

  return (
    <div className="table-scroll">
      <table className="requests-table">
        <thead>
          <tr>
            <th>{t('time')}</th>
            <th>{t('model')}</th>
            <th>{t('route')}</th>
            <th>{t('provider')}</th>
            {!compact && <th>{t('apiKey')}</th>}
            <th className="num-col">{t('tokens')}</th>
            <th className="num-col">{t('latency')}</th>
            <th>{t('status')}</th>
            <th aria-label={t('requestDetails')} />
          </tr>
        </thead>
        <tbody>
          {requestEntries(groups, expandedGroups).map(({ row, run, nested }) => {
            const active = isActiveStatus(row.status)
            const progress = active ? live?.get(row.id) : undefined
            const elapsed = active && nowMs !== undefined ? elapsedSeconds(row.createdAt, nowMs) : null
            const served = row.servedProtocol ? endpointMeta[row.servedProtocol] : undefined
            return (
              <tr
                key={row.id}
                onClick={() => onSelect(row)}
                className={`clickable-row ${nested ? 'request-run-item' : ''}`}
              >
                <td className="request-time muted mono tabular">{formatRequestDateTime(row.createdAt, locale)}</td>
                <td className="request-model">
                  <span className="model-name mono">
                    <Bot size={13} />
                    {row.model}
                  </span>
                  {row.reasoningEffort && <ThinkingBadge level={row.reasoningEffort} />}
                  {row.originSite && <OriginSiteBadge site={row.originSite} />}
                </td>
                <td data-label={t('route')}>
                  <code className="mono">{row.route}</code>
                </td>
                <td data-label={t('provider')}>
                  <ProviderCell name={row.provider} />
                  {served && row.provider !== '—' && (
                    <small className="muted" style={{ display: 'block', marginTop: 2, fontSize: 11.5 }} title={t('servedProtocolHint')}>
                      {t(served.label)}
                    </small>
                  )}
                </td>
                {!compact && (
                  <td className="request-key" data-label={t('apiKey')}>
                    <span className="key-label">{row.key}</span>
                  </td>
                )}
                <td className="muted num-col tabular" data-label={t(active ? 'logOutputChars' : 'tokens')}>
                  {active ? formatCount(progress?.outputChars ?? 0, locale) + t('logOutputCharsUnit') : formatTokens(row.tokens)}
                </td>
                <td className="muted num-col tabular" data-label={t(active ? 'logElapsed' : 'latency')}>
                  {active ? (elapsed === null ? '—' : formatElapsedSeconds(elapsed)) : row.latency}
                </td>
                <td className="request-status">
                  {run ? (
                    <RequestRunToggle
                      count={run.count}
                      open={expandedGroups.has(run.key)}
                      onToggle={() => onToggleGroup(run.key)}
                    />
                  ) : (
                    <StatusBadge status={row.status} />
                  )}
                </td>
                <td className="request-open">
                  <button
                    type="button"
                    className="icon-button row-action"
                    aria-label={t('requestDetailsNamed', { id: row.id })}
                    onClick={(event) => {
                      event.stopPropagation()
                      onSelect(row)
                    }}
                  >
                    <ChevronRight size={14} />
                  </button>
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
      {groups.length === 0 && <div className="empty-state">{t('noRequestMatch')}</div>}
    </div>
  )
}

export function RequestsView({ onSelect }: { onSelect: (row: RequestRecord) => void }) {
  const { requests: workspaceRequests, providers, clientKeys, notify, refresh, settings } = useWorkspace()
  const t = useTranslation()
  const [query, setQuery] = useState('')
  const [provider, setProvider] = useState('')
  const [status, setStatus] = useState('')
  // Exact client-key id (issue #26): names are not unique, so same-named
  // keys are told apart by their masked hint or #id in the options.
  const [keyId, setKeyId] = useState('')
  // A provider filter normally matches the provider that finally served a
  // request; with this on it also matches requests that merely tried it
  // (failed legs included), which is how a failing channel is found (#25).
  const [attempted, setAttempted] = useState(false)
  const { result, loading, failed, timeFields, pagination, filtered, clearTime, setPage } = useLogPage<ApiRequestPage>(
    '/api/v1/requests', 8, {
      search: query.trim(), provider, status, key_id: keyId,
      ...(provider && attempted ? { provider_attempted: '1' } : {}),
    }, workspaceRequests,
  )
  // A deleted key must not leave the page on a 404 filter (same reset as
  // the Overview key scope).
  useEffect(() => {
    if (keyId && !clientKeys.some((key) => String(key.id) === keyId)) {
      setKeyId('')
      setPage(1)
    }
  }, [keyId, clientKeys, setPage])
  const rows = useMemo(() => result?.items.map(mapRequest) ?? [], [result])
  const logCards = settings.logStyle === 'octopus'
  // Consecutive requests that did not succeed collapse into one entry that
  // shows their count. A status filter is a deliberate look at one status,
  // request by request, so it keeps every row separate.
  const groups = useMemo<RequestGroup[]>(
    () => (status ? rows.map((row): RequestGroup => ({ kind: 'row', row })) : groupUnsuccessfulRequests(rows)),
    [rows, status],
  )
  const [expandedGroups, setExpandedGroups] = useState<Set<string>>(() => new Set())
  const toggleGroup = (key: string) => {
    setExpandedGroups((previous) => {
      const next = new Set(previous)
      if (!next.delete(key)) next.add(key)
      return next
    })
  }

  // Live log stream (Issue #10): while any row is in flight, one 1 s clock
  // drives the elapsed counters AND the progress poll — the gateway keeps
  // only the latest snapshot per stream, so a faster poll would just re-read
  // fresher numbers at a cost the display cannot show. Nothing runs without
  // active rows or while the tab is hidden.
  const active = hasActiveRequests(rows)
  const [nowMs, setNowMs] = useState(() => Date.now())
  const [live, setLive] = useState<Map<string, LiveRequestProgress>>(new Map())
  const requestsRef = useRef(rows)
  requestsRef.current = rows

  useEffect(() => {
    if (!active) {
      setLive(new Map())
      return
    }
    let cancelled = false
    let reading = false
    // Consecutive ticks each active id has had no live progress, carried
    // between polls and reset whenever this effect restarts.
    let absentTicks: ReadonlyMap<string, number> = new Map()
    const tick = async () => {
      if (document.visibilityState !== 'visible' || reading) return
      setNowMs(Date.now())
      reading = true
      try {
        const response = await api<ApiLiveRequests>('/api/v1/requests/live')
        if (cancelled) return
        const next = liveProgressMap(response.requests)
        setLive(next)
        // The durable list, not the live poll, acknowledges terminal rows. The
        // gateway stores a live snapshot only for an open stream, so a row that
        // is waiting for its route or its first upstream byte is absent from
        // /requests/live BY DESIGN: reconcile it on a bounded schedule instead
        // of re-reading the list every tick, while a row whose progress
        // vanished still reconciles on the next tick.
        const reconcile = reconcileTargets(requestsRef.current, next, absentTicks)
        absentTicks = reconcile.absentTicks
        if (reconcile.targets.length > 0) {
          await refresh(undefined, ['requests'], { background: true })
        }
      } catch {
        // Preserve the last durable list on failure. A later visible poll
        // retries reconciliation while any durable row is still active.
      } finally {
        reading = false
      }
    }
    void tick()
    const timer = window.setInterval(tick, 1000)
    const onVisibility = () => {
      if (document.visibilityState === 'visible') void tick()
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      cancelled = true
      window.clearInterval(timer)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [active, refresh])

  return (
    <section className="requests-full glass-panel">
      <div className="request-filters">
        <div className="search-field">
          <Search size={15} />
          <input
            aria-label={t('searchRequests')}
            placeholder={t('searchRequests')}
            value={query}
            onChange={(e) => {
              setQuery(e.target.value)
              setPage(1)
            }}
          />
          {query && (
            <button
              type="button"
              className="icon-button"
              onClick={() => { setQuery(''); setPage(1) }}
              aria-label={t('clearSearch')}
            >
              <X size={13} />
            </button>
          )}
        </div>

        <Dropdown
          className="filter-select"
          variant="compact"
          icon={<Filter size={13} />}
          label={t('allProviders')}
          value={provider}
          options={[
            { value: '', label: t('allProviders') },
            ...providers.map((item) => ({ value: item.name, label: item.name })),
          ]}
          onChange={(value) => {
            setProvider(value)
            setPage(1)
          }}
        />

        {provider && (
          <label className="request-attempted-filter">
            <input type="checkbox" checked={attempted} onChange={() => { setAttempted(!attempted); setPage(1) }} />
            <span>{t('providerIncludeAttempts')}</span>
          </label>
        )}

        <Dropdown
          className="filter-select"
          variant="compact"
          label={t('allStatuses')}
          value={status}
          options={[
            { value: '', label: t('allStatuses') },
            ...requestStatuses.map((value) => ({
              value,
              label: t(statusMeta(value).labelKey),
            })),
          ]}
          onChange={(value) => {
            setStatus(value)
            setPage(1)
          }}
        />

        <Dropdown
          className="filter-select"
          variant="compact"
          icon={<KeyRound size={13} />}
          label={t('clientKeys')}
          value={keyId}
          options={[
            { value: '', label: t('dashAllKeys') },
            ...keyFilterOptions(clientKeys),
          ]}
          onChange={(value) => {
            setKeyId(value)
            setPage(1)
          }}
        />

        {timeFields}
        {filtered && <button type="button" className="button text-button" onClick={() => {
          setQuery('')
          setProvider('')
          setStatus('')
          setKeyId('')
          setAttempted(false)
          clearTime()
        }}>{t('clearFilters')}</button>}
        <button
          type="button"
          className="button secondary request-refresh"
          onClick={() => {
            void refresh(undefined, ['requests', 'analytics'], { background: true }).catch((cause) =>
              notify(cause instanceof Error ? cause.message : String(cause)))
          }}
          disabled={loading}
        >
          <RefreshCw size={14} />
          {t('refresh')}
        </button>
      </div>

      {failed && <div role="alert" className="empty-state">{t('requestLoadFailed')}</div>}
      {!result && loading && <div className="empty-state">{t('loading')}</div>}
      {result && (logCards ? (
        <RequestLogCards
          groups={groups}
          expandedGroups={expandedGroups}
          onToggleGroup={toggleGroup}
          onSelect={onSelect}
          isDark={resolveThemeMode(settings.themeMode, systemPrefersLight()) === 'dark'}
          live={live}
          nowMs={nowMs}
        />
      ) : (
        <RequestsTable
          groups={groups}
          expandedGroups={expandedGroups}
          onToggleGroup={toggleGroup}
          onSelect={onSelect}
          live={live}
          nowMs={nowMs}
        />
      ))}
      {pagination}
    </section>
  )
}
