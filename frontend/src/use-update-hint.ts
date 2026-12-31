import { useEffect, useState } from 'react'
import { api } from './api'
import {
  IGNORED_UPDATE_KEY,
  parseUpdateHint,
  readIgnoredUpdate,
  writeIgnoredUpdate,
  type UpdateHint,
} from './self-update'

/** How often the topbar re-reads the gateway's cached release lookup. */
export const UPDATE_HINT_INTERVAL_MS = 5 * 60 * 1000
/** A read that found the lookup being refreshed is repeated sooner. */
const REFRESHING_RETRY_MS = 5000
/** Fired on `window` by whoever made the gateway look up releases (the System page's check). */
export const UPDATE_HINT_EVENT = 'sepia-update-hint'

/**
 * The newest release the gateway knows about, for the topbar's update icon,
 * plus the version this browser ignores. The read answers from a cache on
 * every role; a failed read (offline, an older gateway without the endpoint)
 * keeps the last answer.
 */
export function useUpdateHint() {
  const [hint, setHint] = useState<UpdateHint | null>(null)
  const [ignoredVersion, setIgnoredVersion] = useState<string | null>(null)
  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller
    let timer: number | undefined
    const read = async () => {
      try {
        const result = parseUpdateHint(await api<unknown>('/api/v1/update/hint', { signal }))
        if (signal.aborted) return
        setHint(result.hint)
        if (result.refreshing) timer = window.setTimeout(() => void read(), REFRESHING_RETRY_MS)
      } catch {
        // Unreachable, or a gateway without the hint endpoint.
      }
    }
    const readNow = () => {
      if (signal.aborted) return
      window.clearTimeout(timer)
      setIgnoredVersion(readIgnoredUpdate())
      void read()
    }
    const onVisibility = () => {
      if (document.visibilityState === 'visible') readNow()
    }
    // Another tab of this console changed the ignored version.
    const onStorage = (event: StorageEvent) => {
      if (event.key === null || event.key === IGNORED_UPDATE_KEY) setIgnoredVersion(readIgnoredUpdate())
    }
    setIgnoredVersion(readIgnoredUpdate())
    void read()
    window.addEventListener(UPDATE_HINT_EVENT, readNow)
    window.addEventListener('storage', onStorage)
    document.addEventListener('visibilitychange', onVisibility)
    const interval = window.setInterval(() => {
      if (document.visibilityState === 'visible') readNow()
    }, UPDATE_HINT_INTERVAL_MS)
    return () => {
      controller.abort()
      window.clearTimeout(timer)
      window.clearInterval(interval)
      window.removeEventListener(UPDATE_HINT_EVENT, readNow)
      window.removeEventListener('storage', onStorage)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [])

  // Every instance of this hook on the page (topbar and System page) re-reads
  // the choice from storage when the event fires, so one write serves all.
  const ignore = (version: string) => {
    writeIgnoredUpdate(version)
    window.dispatchEvent(new Event(UPDATE_HINT_EVENT))
  }
  const restore = () => {
    writeIgnoredUpdate(null)
    window.dispatchEvent(new Event(UPDATE_HINT_EVENT))
  }
  return { hint, ignoredVersion, ignore, restore }
}
