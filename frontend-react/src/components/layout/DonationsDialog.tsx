import { useEffect, useState } from 'react'
import { Heart, HandCoins, Users } from 'lucide-react'
import { Capacitor } from '@capacitor/core'
import { Dialog, DialogContent, DialogTitle, DialogDescription } from '@/components/ui/dialog'
import { Button } from '@/components/ui/button'
import { getStats, SyncError, type AppStats } from '@/sync/client'
import { promptForApiKey, AUTH_SUCCESS_EVENT } from '@/lib/auth'
import { formatCents } from '@/lib/format'

/**
 * Donation link. Empty string = the CTA is hidden and the panel only shows
 * the numbers.
 */
export const DONATION_URL = 'https://paypal.me/wiwibaguette'

/**
 * Open the donation page outside the app.
 * Native (Android): Chrome Custom Tab via @capacitor/browser — a real browser
 * tab, so the PayPal login works and the app keeps its own session.
 * Web: plain new tab. window.open alone would be swallowed by the WebView.
 */
export async function openDonation(url = DONATION_URL): Promise<void> {
  if (!url) return
  if (Capacitor.isNativePlatform()) {
    const { Browser } = await import('@capacitor/browser')
    await Browser.open({ url, presentationStyle: 'popover' })
    return
  }
  window.open(url, '_blank', 'noopener')
}

/**
 * PayPal's overlapping-"P" mark, drawn with strokes so it inherits the button
 * colour (currentColor) instead of carrying hardcoded hex values. Front P is
 * full strength, back P at 55% — the brand's two-tone reading.
 */
function PayPalMark({ className = 'size-5' }: { className?: string }) {
  return (
    <svg viewBox="0 0 24 24" className={className} aria-hidden="true">
      <g transform="skewX(-9)">
        {/* back P, 55%: the brand's two-tone overlap */}
        <path
          fill="currentColor"
          fillOpacity="0.55"
          fillRule="evenodd"
          d="M10.5 3H15.5A5.2 5.2 0 0 1 15.5 13.4H13.7V20.5H10.5ZM13.7 5.6H15.5A2.8 2.8 0 0 1 15.5 11.2H13.7Z"
        />
        {/* front P, full strength */}
        <path
          fill="currentColor"
          fillRule="evenodd"
          d="M5.5 3H10.5A5.2 5.2 0 0 1 10.5 13.4H8.7V20.5H5.5ZM8.7 5.6H10.5A2.8 2.8 0 0 1 10.5 11.2H8.7Z"
        />
      </g>
    </svg>
  )
}

interface Props {
  open: boolean
  onOpenChange: (open: boolean) => void
}

const MONTH_NAMES = [
  'janvier', 'février', 'mars', 'avril', 'mai', 'juin',
  'juillet', 'août', 'septembre', 'octobre', 'novembre', 'décembre',
]

/** '2026-07' -> 'juillet 2026'. Falls back to the raw string. */
export function monthLabel(iso: string): string {
  const [y, m] = iso.split('-').map(Number)
  if (!y || !m || m < 1 || m > 12) return iso
  return `${MONTH_NAMES[m - 1]} ${y}`
}

/** Bar width in %: clamped 0-100, 0 when there is no goal. */
export function barPct(value: number, goal: number): number {
  if (!Number.isFinite(value) || !Number.isFinite(goal) || goal <= 0) return 0
  return Math.min(100, Math.max(0, Math.round((value / goal) * 100)))
}

/**
 * What the donations bar is filled towards: the next ladder step when the
 * server publishes one, otherwise the legacy `donations_goal`.
 * Returns the goal amount and the label under the bar.
 */
export function donationsGoal(stats: AppStats): { goal: number; label: string } {
  const hasLadder = Array.isArray(stats.capacity_tiers) && stats.capacity_tiers.length > 0
  if (hasLadder) {
    if (stats.next_tier_at == null) {
      const top = (stats.capacity_tiers as { at: number; users: number }[]).slice(-1)[0]
      return { goal: top.at, label: 'palier maximum atteint' }
    }
    const users = stats.next_tier_users ?? 0
    return {
      goal: stats.next_tier_at,
      label: `prochain palier : ${formatCents(Math.round(stats.next_tier_at * 100))} (${users.toLocaleString('fr-FR')} utilisateurs)`,
    }
  }
  return { goal: stats.donations_goal, label: `objectif ${formatCents(Math.round(stats.donations_goal * 100))}` }
}

function StatBar({
  icon, label, valueText, goalText, pct,
}: { icon: React.ReactNode; label: string; valueText: string; goalText: string; pct: number }) {
  return (
    <div className="flex flex-col gap-1.5 rounded-xl border bg-muted/40 p-3">
      <div className="flex items-center gap-1.5 text-xs text-muted-foreground">
        {icon}
        <span>{label}</span>
      </div>
      <div className="text-2xl font-semibold tabular-nums leading-tight">{valueText}</div>
      <div className="h-2 overflow-hidden rounded-full bg-muted">
        <div className="h-full rounded-full bg-primary transition-all duration-500" style={{ width: `${pct}%` }} />
      </div>
      <div className="text-[11px] text-muted-foreground">{goalText}</div>
    </div>
  )
}

/**
 * "Dons & stats" : two bars side by side — monthly active users and the
 * month's donation total — to make the maintenance cost of the free app
 * visible. The numbers come from GET /system/stats, fetched once per open.
 */
export function DonationsDialog({ open, onOpenChange }: Props) {
  const [stats, setStats] = useState<AppStats | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState(false)
  const [retryAfterAuth, setRetryAfterAuth] = useState(false)

  useEffect(() => {
    const retry = () => {
      if (retryAfterAuth) {
        setRetryAfterAuth(false)
        onOpenChange(true)
      }
    }
    window.addEventListener(AUTH_SUCCESS_EVENT, retry)
    return () => window.removeEventListener(AUTH_SUCCESS_EVENT, retry)
  }, [retryAfterAuth, onOpenChange])

  useEffect(() => {
    if (!open) return
    setStats(null)
    setError(false)
    setLoading(true)
    getStats()
      .then((s) => {
        if (s) setStats(s)
        else setError(true)
      })
      .catch((e) => {
        // Needs the shared password? Open the key dialog instead of a dead error.
        if (e instanceof SyncError && e.status === 401) {
          setRetryAfterAuth(true)
          onOpenChange(false)
          promptForApiKey()
          return
        }
        setError(true)
      })
      .finally(() => setLoading(false))
  }, [open, onOpenChange])

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogTitle className="flex items-center gap-2">
          <Heart className="size-5" /> Dons &amp; stats
        </DialogTitle>
        <DialogDescription>
          Ardoise est gratuite et open source. Le serveur, le domaine et les
          notifications couteront toujours de l'argent — les dons servent a les
          maintenir.
        </DialogDescription>

        {loading && (
          <div className="grid grid-cols-2 gap-3">
            <div className="h-28 animate-pulse rounded-xl bg-muted" />
            <div className="h-28 animate-pulse rounded-xl bg-muted" />
          </div>
        )}

        {error && !loading && (
          <p className="text-sm text-muted-foreground">
            Stats indisponibles : le serveur n'expose pas encore ce service, ou
            vous etes hors ligne. Reessayez plus tard.
          </p>
        )}

        {stats && !loading && (
          <>
            <div className="grid grid-cols-2 gap-3">
              <StatBar
                icon={<Users className="size-3.5" />}
                label="Utilisateurs du mois"
                valueText={stats.monthly_users.toLocaleString('fr-FR')}
                goalText={
                  stats.users_capacity > 0
                    ? `capacite ${stats.users_capacity.toLocaleString('fr-FR')}`
                    : 'capacite 0'
                }
                pct={barPct(stats.monthly_users, stats.users_capacity)}
              />
              <StatBar
                icon={<HandCoins className="size-3.5" />}
                label={`Dons de ${monthLabel(stats.donations_month || stats.month)}`}
                valueText={formatCents(Math.round(stats.monthly_donations * 100))}
                goalText={donationsGoal(stats).label}
                pct={barPct(stats.monthly_donations, donationsGoal(stats).goal)}
              />
            </div>
            {DONATION_URL ? (
              <div className="flex flex-col gap-1.5">
                <Button
                  className="w-full gap-2 bg-paypal text-paypal-foreground hover:bg-paypal-deep"
                  onClick={() => void openDonation()}
                >
                  <PayPalMark />
                  <span>Faire un don</span>
                  <span className="ml-auto text-xs font-normal italic opacity-90">PayPal</span>
                </Button>
                <p className="text-center text-[11px] text-muted-foreground">
                  paypal.me/wiwibaguette — 12 €/mois finance le palier suivant de la capacite.
                </p>
              </div>
            ) : (
              <p className="text-center text-xs text-muted-foreground">
                Le lien de don arrive bientot.
              </p>
            )}
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}
