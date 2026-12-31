import { useEffect, useState } from 'react'
import { Gauge } from 'lucide-react'
import { api } from '../api'
import { BUILTIN_UPDATE_MIRRORS, parseUpdateMirrors } from '../settings'
import { useTranslation, useWorkspace } from '../workspace'
import { InfoTip } from './UI'

/** One route's measurement as `POST /api/v1/update/mirrors/probe` reports it. */
export type MirrorProbeResult = {
  url: string
  mirror: string | null
  bytes_per_second: number | null
  error: string | null
}

function text(value: unknown): string | null {
  return typeof value === 'string' ? value : null
}

export function parseMirrorProbes(value: unknown): MirrorProbeResult[] {
  if (!value || typeof value !== 'object' || !('results' in value) || !Array.isArray(value.results)) return []
  return value.results.flatMap((item: unknown): MirrorProbeResult[] => {
    if (!item || typeof item !== 'object') return []
    const probe = item as Record<string, unknown>
    return [{
      url: text(probe.url) ?? '',
      mirror: text(probe.mirror),
      bytes_per_second: typeof probe.bytes_per_second === 'number' ? probe.bytes_per_second : null,
      error: text(probe.error),
    }]
  })
}

/** Throughput in bytes per second as a compact KB/s or MB/s figure; `null` without a measurement. */
export function formatMirrorSpeed(bytesPerSecond: number | null): string | null {
  if (bytesPerSecond === null || !Number.isFinite(bytesPerSecond) || bytesPerSecond <= 0) return null
  if (bytesPerSecond >= 1024 * 1024) return `${(bytesPerSecond / (1024 * 1024)).toFixed(1)} MB/s`
  return `${Math.max(1, Math.round(bytesPerSecond / 1024))} KB/s`
}

/**
 * System → update download routes: the GitHub accelerator prefixes the
 * gateway speed-tests before it downloads a release (one per line, the
 * official download is always tried as well), a speed test of every route
 * and the save. Administrators only; the choice is a gateway setting.
 */
export function UpdateMirrorsEditor() {
  const { settings, run, notify } = useWorkspace()
  const t = useTranslation()
  const [draft, setDraft] = useState(settings.updateMirrors)
  const [probes, setProbes] = useState<MirrorProbeResult[] | null>(null)
  const [probing, setProbing] = useState(false)
  const [probeError, setProbeError] = useState('')
  const [saving, setSaving] = useState(false)

  // A settings refresh (this save, or another console's) re-seeds the
  // textarea; the draft is otherwise only the operator's.
  useEffect(() => setDraft(settings.updateMirrors), [settings.updateMirrors])

  const measure = async () => {
    setProbing(true)
    setProbeError('')
    try {
      setProbes(parseMirrorProbes(await api('/api/v1/update/mirrors/probe', { method: 'POST' })))
    } catch (error) {
      setProbes(null)
      setProbeError(error instanceof Error ? error.message : String(error))
    } finally {
      setProbing(false)
    }
  }

  const save = async () => {
    setSaving(true)
    try {
      await run(
        () => api('/api/v1/settings', { method: 'POST', body: JSON.stringify({ update_mirrors: parseUpdateMirrors(draft) }) }),
        ['settings'],
      )
      notify(t('updateMirrorsSaved'))
    } catch (error) {
      notify(error instanceof Error ? error.message : String(error))
    } finally {
      setSaving(false)
    }
  }

  return (
    <div className="system-mirrors">
      <h4>
        {t('updateMirrorsTitle')}
        <InfoTip text={t('updateMirrorsHint')} />
      </h4>
      <textarea
        className="field system-mirrors-input"
        rows={3}
        spellCheck={false}
        value={draft}
        onChange={(event) => setDraft(event.target.value)}
        placeholder={BUILTIN_UPDATE_MIRRORS.join('\n')}
      />
      <div className="system-mirrors-actions">
        <button type="button" className="button secondary" disabled={probing || saving} onClick={() => void measure()}>
          <Gauge size={14} aria-hidden="true" />
          {probing ? t('updateMirrorsProbing') : t('updateMirrorsProbe')}
        </button>
        <button type="button" className="button primary" disabled={probing || saving} onClick={() => void save()}>
          {t('save')}
        </button>
      </div>
      {probeError && <p className="setting-note">{probeError}</p>}
      {probes && (
        <ul className="system-mirrors-results">
          {probes.map((probe) => (
            <li key={probe.url} className={probe.error ? 'is-failed' : undefined}>
              <span className="system-mirrors-route">
                {probe.mirror ?? t('updateMirrorsOfficial')}
                <small>{probe.url}</small>
              </span>
              <span className="tabular">{probe.error ?? formatMirrorSpeed(probe.bytes_per_second) ?? '—'}</span>
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}
