// Requests-page client-key filter (issue #26). Key names are not unique, so
// every option carries a non-sensitive discriminator: the masked token hint
// when the key has one, otherwise its numeric id. Values are the key ids the
// gateway filters by (`key_id`), never names.
import type { ApiClientKey } from './api.ts'

export type KeyFilterOption = { value: string; label: string }

export function keyFilterOptions(
  keys: readonly Pick<ApiClientKey, 'id' | 'name' | 'token_hint'>[],
): KeyFilterOption[] {
  return keys.map((key) => ({
    value: String(key.id),
    label: key.token_hint ? `${key.name} (${key.token_hint})` : `${key.name} (#${key.id})`,
  }))
}