import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { Loader2, Play, Ruler } from 'lucide-react'
import {
  api,
  ApiError,
  contextProbeCostMicros,
  contextProbeOutcomeInfo,
  contextProbeVerdict,
  mapContextProbeJob,
  type ApiContextProbeJob,
  type ContextProbeJob,
} from '../api'
import { formatContext, formatPrice } from '../model-plaza'
import { pollSyncJob } from '../sync-poll'
import { useLocale, useTranslation } from '../workspace'
import { Modal, StatusText } from './UI'

export type ContextProbeTarget = {
  providerId: number
  provider: string
  model: string
  /** Synced metadata context length; null when the model has no metadata. */
  advertisedTokens: number | null
  inputPriceMicros: number | null
}

/** Measures a channel's real input window with oversized filler probes. The
 * start button is the cost confirmation: nothing is sent before it is
 * pressed. One job runs gateway-wide, so a second start joins the running
 * one and the dialog follows it through 1.5 s polls. */
export function ContextProbeDialog({
  target,
  onClose,
  onNotify,
}: {
  target: ContextProbeTarget | null
  onClose: () => void
  onNotify: (message: string) => void
}) {
  const t = useTranslation()
  const locale = useLocale()
  const [job, setJob] = useState<ContextProbeJob | null>(null)
  const [starting, setStarting] = useState(false)
  const [error, setError] = useState('')
  const reporter = useRef({ t, onNotify })
  useLayoutEffect(() => { reporter.current = { t, onNotify } }, [t, onNotify])
  // The open target's abort controller, shared by the start and cancel calls.
  const controllerRef = useRef<AbortController | null>(null)

  useEffect(() => {
    if (!target) return
    const controller = new AbortController()
    controllerRef.current = controller
    const path = `/api/v1/providers/${target.providerId}/context-probe`
    setJob(null)
    setError('')
    setStarting(false)
    // Opening only reads the latest job: a running one is gateway-wide and a
    // start would join it; a finished one is shown only for this exact target.
    api<ApiContextProbeJob | null>(path, { signal: controller.signal })
      .then((raw) => {
        if (controller.signal.aborted || !raw) return
        const latest = mapContextProbeJob(raw)
        if (
          latest.phase === 'probing'
          || (latest.providerId === target.providerId && latest.model === target.model)
        ) {
          setJob(latest)
        }
      })
      .catch((cause) => {
        if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : String(cause))
      })
    return () => {
      controller.abort()
      controllerRef.current = null
    }
  }, [target])

  const probing = job?.phase === 'probing'
  useEffect(() => {
    if (!target || !probing) return
    const path = `/api/v1/providers/${target.providerId}/context-probe`
    return pollSyncJob(
      async () => {
        const raw = await api<ApiContextProbeJob | null>(path)
        return raw ? mapContextProbeJob(raw) : null
      },
      (next) => {
        setJob(next)
        if (next.phase === 'probing') return true
        const { t, onNotify } = reporter.current
        if (next.phase === 'failed') onNotify(next.error || t('plazaContextProbeFailed'))
        if (next.phase === 'cancelled') onNotify(t('plazaContextProbeCancelled'))
        return false
      },
      () => {
        const { t, onNotify } = reporter.current
        onNotify(t('plazaContextProbeLost'))
      },
    )
  }, [target, probing])

  const start = () => {
    const controller = controllerRef.current
    if (!target || !controller || starting) return
    setStarting(true)
    setError('')
    api<ApiContextProbeJob>(`/api/v1/providers/${target.providerId}/context-probe`, {
      method: 'POST',
      body: JSON.stringify({ model: target.model }),
      signal: controller.signal,
    })
      .then((raw) => {
        if (!controller.signal.aborted) setJob(mapContextProbeJob(raw))
      })
      .catch((cause) => {
        if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : String(cause))
      })
      .finally(() => {
        if (!controller.signal.aborted) setStarting(false)
      })
  }

  const cancel = () => {
    const controller = controllerRef.current
    if (!target || !controller) return
    const path = `/api/v1/providers/${target.providerId}/context-probe`
    api<ApiContextProbeJob>(path, { method: 'DELETE', signal: controller.signal })
      .then((raw) => {
        if (!controller.signal.aborted) setJob(mapContextProbeJob(raw))
      })
      .catch((cause) => {
        if (controller.signal.aborted) return
        const { t, onNotify } = reporter.current
        if (cause instanceof ApiError && cause.status === 409) {
          // The job finished between the button and the request; re-read it.
          onNotify(t('plazaContextProbeCancelConflict'))
          api<ApiContextProbeJob | null>(path, { signal: controller.signal })
            .then((raw) => {
              if (!controller.signal.aborted && raw) setJob(mapContextProbeJob(raw))
            })
            .catch(() => {})
        } else {
          onNotify(cause instanceof Error ? cause.message : String(cause))
        }
      })
  }

  const advertised = target?.advertisedTokens ?? null
  const cost = target ? contextProbeCostMicros(target.advertisedTokens ?? 0, target.inputPriceMicros) : null
  const verdict = job ? contextProbeVerdict(job) : null
  const otherJob = Boolean(job && target && (job.providerId !== target.providerId || job.model !== target.model))

  return (
    <Modal
      open={Boolean(target)}
      onClose={onClose}
      title={target ? t('plazaContextProbeTitle', { model: target.model }) : t('plazaContextProbe')}
      description={t('plazaContextProbeDescription')}
      descriptionTip
      size="plaza-fingerprint-dialog"
    >
      {target && (
        <div className="plaza-fingerprint">
          <div className="plaza-fingerprint-target">
            <Ruler size={18} aria-hidden="true" />
            <div>
              <span>{t('plazaFingerprintProvider')}</span>
              <strong>{target.provider}</strong>
              <code className="mono" title={target.model}>{target.model}</code>
            </div>
          </div>
          <div className="plaza-fingerprint-summary">
            <div>
              <span>{t('plazaContextProbeAdvertised')}</span>
              <strong className="tabular">{advertised != null ? formatContext(advertised) : '—'}</strong>
            </div>
            {verdict && (
              <StatusText tone={verdict.tone}>
                {t(verdict.key, {
                  advertised: formatContext(verdict.advertised),
                  lower: formatContext(verdict.lower),
                  upper: verdict.upper != null ? formatContext(verdict.upper) : '—',
                })}
              </StatusText>
            )}
          </div>
          <p className="plaza-fingerprint-note">
            {t('plazaContextProbeCost')}
            {cost != null && <span>{t('plazaContextProbeCostEstimate', { cost: formatPrice(cost) })}</span>}
          </p>
          {otherJob && job && (
            <div className="plaza-fingerprint-state" role="status">
              {t('plazaContextProbeOtherJob', { model: job.model })}
            </div>
          )}
          <div className="plaza-fingerprint-past">
            {probing ? (
              <>
                <span role="status">
                  <Loader2 className="spin" size={15} aria-hidden="true" /> {t('plazaContextProbeProbing')}
                </span>
                <button type="button" className="button secondary" onClick={cancel}>
                  {t('plazaContextProbeCancel')}
                </button>
              </>
            ) : (
              <button
                type="button"
                className="button primary"
                onClick={start}
                disabled={starting || advertised == null}
              >
                {starting ? <Loader2 className="spin" size={15} aria-hidden="true" /> : <Play size={15} aria-hidden="true" />}
                {t('plazaContextProbeRun')}
              </button>
            )}
          </div>
          {advertised == null && (
            <div className="plaza-fingerprint-state" role="status">
              {t('plazaContextProbeNoMetadata')}
            </div>
          )}
          {error && <div className="plaza-fingerprint-error" role="alert">{error}</div>}
          {job?.phase === 'failed' && (
            <div className="plaza-fingerprint-error" role="alert">
              {job.error || t('plazaContextProbeFailed')}
            </div>
          )}
          {job?.phase === 'cancelled' && (
            <div className="plaza-fingerprint-state" role="status">
              {t('plazaContextProbeCancelled')}
            </div>
          )}
          {job && job.probes.length > 0 && (
            <section className="plaza-fingerprint-history" aria-label={t('plazaContextProbeLadder')}>
              <strong>
                {t('plazaContextProbeLadder')}
                <span className="tabular">{job.probes.length}</span>
              </strong>
              <table className="plaza-prices tabular">
                <thead>
                  <tr>
                    <th>{t('plazaContextProbeTokens')}</th>
                    <th>{t('plazaContextProbeOutcome')}</th>
                    <th>{t('plazaContextProbeLatency')}</th>
                  </tr>
                </thead>
                <tbody>
                  {job.probes.map((step, index) => {
                    const info = contextProbeOutcomeInfo(step.outcome)
                    return (
                      <tr key={index} title={step.error || undefined}>
                        <td>{step.tokens.toLocaleString(locale)}</td>
                        <td><StatusText tone={info.tone}>{t(info.key)}</StatusText></td>
                        <td>{step.latencyMs.toLocaleString(locale)} ms</td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </section>
          )}
          {!job && !error && (
            <div className="plaza-fingerprint-state" role="status">
              <Ruler size={16} aria-hidden="true" />
              {t('plazaContextProbeEmpty')}
            </div>
          )}
        </div>
      )}
    </Modal>
  )
}