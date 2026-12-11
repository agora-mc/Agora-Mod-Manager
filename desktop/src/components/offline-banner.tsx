import { useCallback, useEffect, useState } from 'react';
import { WifiOff } from 'lucide-react';
import { useConnectivity } from '@/hooks/use-connectivity';
import { openSettingsSection } from '@/lib/settingsSection';

const DISMISSED_KEY = 'offline_banner_dismissed';

/**
 * Offline banner — a slim amber top-of-viewport bar shown when the app's own
 * recent requests could not reach their servers. Driven by the same backend
 * status as the Privacy badge, so the two cannot disagree. Dismissible for the
 * session (persisted in sessionStorage). Rendered inside `TopBanners`, which
 * places it and pushes the app shell down by its height.
 */
export function OfflineBanner() {
  const [dismissed, setDismissed] = useState(false);

  const { state } = useConnectivity();
  const unreachable = state === 'unreachable';

  // When connectivity returns, clear the dismissed flag so the banner
  // can reappear next time the user goes offline.
  useEffect(() => {
    if (state === 'reachable') {
      sessionStorage.removeItem(DISMISSED_KEY);
      setDismissed(false);
    }
  }, [state]);

  const handleDismiss = useCallback(() => {
    setDismissed(true);
    sessionStorage.setItem(DISMISSED_KEY, '1');
  }, []);

  if (!unreachable || dismissed) {
    return null;
  }

  return (
    <div
      className="flex items-center justify-between gap-3 border-b px-4 py-2 text-sm shadow-lg"
      style={{
        // The amber tokens are HSL triplets; read through rgb() they came out
        // neon green with teal text.
        backgroundColor: 'hsl(var(--amber-900))',
        borderColor: 'hsl(var(--amber-700))',
        color: 'hsl(var(--amber-100))',
      }}
      role="status"
      aria-live="polite"
    >
      <div className="flex items-center gap-2">
        <WifiOff className="h-4 w-4 shrink-0" />
        <span className="text-xs leading-snug">
          Can&apos;t reach the internet right now. Your cached catalog and local
          instances still work; downloads and online search don&apos;t.
        </span>
      </div>

      <div className="flex items-center gap-2">
        <button
          onClick={() => openSettingsSection({ tab: 'privacy', page: 'privacy' })}
          className="rounded-md bg-amber-600 px-2.5 py-1 text-xs font-medium text-white hover:bg-amber-500 transition-colors"
        >
          View Privacy settings
        </button>

        <button
          onClick={handleDismiss}
          className="ml-1 rounded-sm p-0.5 text-amber-300 hover:text-amber-100 hover:bg-amber-800/50 transition-colors"
          aria-label="Dismiss offline banner"
        >
          <svg
            xmlns="http://www.w3.org/2000/svg"
            width="14"
            height="14"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
            strokeLinejoin="round"
          >
            <line x1="18" y1="6" x2="6" y2="18" />
            <line x1="6" y1="6" x2="18" y2="18" />
          </svg>
        </button>
      </div>
    </div>
  );
}
