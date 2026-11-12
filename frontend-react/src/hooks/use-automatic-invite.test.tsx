// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach } from 'vitest'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { useAutomaticInvite } from './use-automatic-invite'
import { AUTH_REQUIRED_EVENT } from '@/lib/auth'

// React's act() needs this flag outside a test-renderer setup.
;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

function Harness({ join }: { join: (code: string) => void }) {
  useAutomaticInvite(join)
  return null
}

function render(ui: React.ReactNode): void {
  const container = document.createElement('div')
  document.body.appendChild(container)
  act(() => {
    createRoot(container).render(ui)
  })
}

beforeEach(() => {
  window.history.replaceState(null, '', '/')
  const store = new Map<string, string>()
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    value: {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => { store.set(k, v) },
      removeItem: (k: string) => { store.delete(k) },
      clear: () => store.clear(),
    },
  })
})

describe('useAutomaticInvite', () => {
  it('joins from the QR fragment on mount and erases the credentials', () => {
    window.history.replaceState(null, '', '/#join=ABCD2345')
    const join = vi.fn()

    render(<Harness join={join} />)

    expect(join).toHaveBeenCalledWith('ABCD2345')
    // The join code must not linger in the address bar.
    expect(window.location.hash).toBe('')
  })

  it('joins a QR invite that arrives via hashchange while the app is open', () => {
    const join = vi.fn()
    render(<Harness join={join} />)
    expect(join).not.toHaveBeenCalled()

    window.location.hash = 'join=EFGH6789'
    act(() => {
      window.dispatchEvent(new HashChangeEvent('hashchange'))
    })

    expect(join).toHaveBeenCalledWith('EFGH6789')
    expect(window.location.hash).toBe('')
  })

  it('does not listen AUTH_REQUIRED_EVENT (promptForApiKey recursion)', () => {
    const join = vi.fn()
    render(<Harness join={join} />)
    // promptForApiKey() re-dispatches the same event synchronously: with a
    // listener in place this recurses until RangeError. App.tsx owns this flow.
    expect(() =>
      act(() => {
        window.dispatchEvent(new CustomEvent(AUTH_REQUIRED_EVENT))
      }),
    ).not.toThrow()
  })

  it('consumes at most one invite per session', () => {
    window.history.replaceState(null, '', '/#join=ABCD2345')
    const join = vi.fn()
    render(<Harness join={join} />)
    expect(join).toHaveBeenCalledTimes(1)

    window.location.hash = 'join=ZZZZ9999'
    act(() => {
      window.dispatchEvent(new HashChangeEvent('hashchange'))
    })
    expect(join).toHaveBeenCalledTimes(1)
  })
})
