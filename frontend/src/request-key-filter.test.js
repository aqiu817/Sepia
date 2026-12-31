import test from 'node:test'
import assert from 'node:assert/strict'
import { keyFilterOptions } from './request-key-filter.ts'

test('same-named keys stay distinguishable by masked hint or id', () => {
  const options = keyFilterOptions([
    { id: 7, name: 'ops', token_hint: 'sk-…abcd' },
    { id: 9, name: 'ops', token_hint: null },
  ])
  assert.deepEqual(options, [
    { value: '7', label: 'ops (sk-…abcd)' },
    { value: '9', label: 'ops (#9)' },
  ])
  assert.notEqual(options[0].label, options[1].label)
})

test('keys without hints fall back to their ids', () => {
  assert.deepEqual(
    keyFilterOptions([
      { id: 1, name: 'build', token_hint: null },
      { id: 2, name: 'build' },
    ]),
    [
      { value: '1', label: 'build (#1)' },
      { value: '2', label: 'build (#2)' },
    ],
  )
})

test('an empty key list yields no options', () => {
  assert.deepEqual(keyFilterOptions([]), [])
})