// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach } from 'vitest'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import type { AppStats } from '@/sync/client'

vi.mock('@/sync/client', () => ({
  getStats: vi.fn(),
  SyncError: class SyncError extends Error {},
}))
import { getStats } from '@/sync/client'
import { DonationsDialog, monthLabel, barPct, donationsGoal, openDonation, DONATION_URL } from './DonationsDialog'

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

const STATS: AppStats = {
  month: '2026-07',
  monthly_users: 42,
  users_capacity: 80000,
  monthly_donations: 12.5,
  donations_goal: 50,
  donations_month: '2026-07',
  currency: 'EUR',
}

function renderDialog(): HTMLDivElement {
  const container = document.createElement('div')
  document.body.appendChild(container)
  const root = createRoot(container)
  act(() => {
    root.render(<DonationsDialog open onOpenChange={() => {}} />)
  })
  return container
}

async function flush(): Promise<void> {
  await act(async () => {
    await Promise.resolve()
  })
}

beforeEach(() => {
  document.body.innerHTML = ''
  vi.mocked(getStats).mockReset()
})

describe('monthLabel', () => {
  it('translates YYYY-MM to French month + year', () => {
    expect(monthLabel('2026-07')).toBe('juillet 2026')
    expect(monthLabel('2026-01')).toBe('janvier 2026')
    expect(monthLabel('2026-12')).toBe('décembre 2026')
    expect(monthLabel('bogus')).toBe('bogus')
  })
})

describe('barPct', () => {
  it('clamps to 0-100 and handles zero goals', () => {
    expect(barPct(42, 100)).toBe(42)
    expect(barPct(120, 100)).toBe(100)
    expect(barPct(0, 100)).toBe(0)
    expect(barPct(10, 0)).toBe(0)
    expect(barPct(-5, 100)).toBe(0)
  })
})

describe('DonationsDialog', () => {
  it('shows both bars with values and goals once stats load', async () => {
    vi.mocked(getStats).mockResolvedValue(STATS)
    renderDialog()
    await flush()
    // Radix Dialog content is portaled to document.body, not the container.
    // Normalize group separators (ICU-dependent: narrow nbsp, nbsp or space).
    const text = (document.body.textContent ?? '').replace(/[\u202F\u00A0]/g, ' ')
    expect(text).toContain('42')
    expect(text).toContain('capacite 80 000')
    expect(text).toContain('12,50') // formatCents(1250)
    expect(text).toContain('50,00') // legacy goal when the server has no ladder
    expect(text).toContain('Dons de juillet 2026')
    // PayPal CTA is configured: the button and the handle are visible.
    expect(text).toContain('Faire un don')
    expect(text).toContain('paypal.me/wiwibaguette')
    expect(text).not.toContain('bientot')
  })

  it('shows the next ladder step as the donation target', async () => {
    vi.mocked(getStats).mockResolvedValue({
      ...STATS,
      users_capacity: 120000,
      capacity_tiers: [{ at: 0, users: 80000 }, { at: 12, users: 120000 }, { at: 30, users: 200000 }],
      next_tier_at: 30,
      next_tier_users: 200000,
    })
    renderDialog()
    await flush()
    const text = (document.body.textContent ?? '').replace(/[\u202F\u00A0]/g, ' ')
    expect(text).toContain('capacite 120 000')
    expect(text).toContain('prochain palier : 30,00 € (200 000 utilisateurs)')
    // 12.50 / 30.00 -> 42 %
    expect(text).not.toContain('objectif 50,00')
  })

  it('says the top tier is reached when there is no next step', async () => {
    vi.mocked(getStats).mockResolvedValue({
      ...STATS,
      monthly_donations: 42,
      users_capacity: 200000,
      capacity_tiers: [{ at: 0, users: 80000 }, { at: 30, users: 200000 }],
      next_tier_at: null,
      next_tier_users: null,
    })
    renderDialog()
    await flush()
    const text = (document.body.textContent ?? '').replace(/[\u202F\u00A0]/g, ' ')
    expect(text).toContain('capacite 200 000')
    expect(text).toContain('palier maximum atteint')
  })
})

describe('donationsGoal', () => {
  // ICU separators (narrow nbsp / nbsp) are locale-dependent; normalize them.
  const norm = (s: string) => s.replace(/[\u202F\u00A0]/g, ' ')
  it('falls back to the legacy goal when the server has no ladder', () => {
    const g = donationsGoal(STATS)
    expect(g.goal).toBe(50)
    expect(norm(g.label)).toBe('objectif 50,00 €')
  })
  it('targets the next tier when a ladder is published', () => {
    const s: AppStats = {
      ...STATS,
      capacity_tiers: [{ at: 0, users: 80000 }, { at: 12, users: 120000 }],
      next_tier_at: 12,
      next_tier_users: 120000,
    }
    expect(donationsGoal(s).goal).toBe(12)
    expect(norm(donationsGoal(s).label)).toBe('prochain palier : 12,00 € (120 000 utilisateurs)')
  })
  it('reports the top tier when it is already reached', () => {
    const s: AppStats = { ...STATS, capacity_tiers: [{ at: 30, users: 200000 }], next_tier_at: null }
    const g = donationsGoal(s)
    expect(g.goal).toBe(30)
    expect(norm(g.label)).toBe('palier maximum atteint')
  })
})

describe('donation link and degraded stats', () => {
  it('opens the PayPal page in a new tab on the web build', async () => {
    const open = vi.fn()
    vi.stubGlobal('open', open)
    await openDonation()
    expect(open).toHaveBeenCalledWith(DONATION_URL, '_blank', 'noopener')
    expect(DONATION_URL).toBe('https://paypal.me/wiwibaguette')
    vi.unstubAllGlobals()
  })

  it('degrades to a hint when the endpoint is missing (null)', async () => {
    vi.mocked(getStats).mockResolvedValue(null)
    renderDialog()
    await flush()
    expect(document.body.textContent).toContain('Stats indisponibles')
  })
})
