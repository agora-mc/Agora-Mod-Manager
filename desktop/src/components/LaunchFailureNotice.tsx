import { applyFix, fixForErrorCode } from '@/lib/fixAction';

/**
 * A launch that failed, shown where the player pressed Play.
 *
 * The controller stores a failed launch on its own state instead of throwing at whoever pressed
 * Play, so a page that only renders thrown errors showed nothing at all: the instance editor's
 * Play did nothing visible when no launcher could be found, while the Instances card said so
 * (L1). Every Play entry point renders this.
 *
 * It also carries the way out when the desktop has one - a button to the Settings section that
 * holds the control - so the sentence itself never has to name a setting key or a command.
 */
export function LaunchFailureNotice({
  message,
  code,
  onDismiss,
  className,
}: {
  /** What happened, in core's words. */
  message: string;
  /** The error's code, which is what picks the fix. */
  code?: string | null;
  onDismiss?: () => void;
  className?: string;
}) {
  const fix = fixForErrorCode(code);
  const actionClass =
    'rounded-sm border border-destructive/40 bg-background/60 px-2 py-1 text-xs font-medium text-foreground hover:bg-background';
  return (
    <div
      className={`rounded-lg border border-destructive/50 bg-destructive/10 p-3 text-sm ${className ?? ''}`}
      role="alert"
      aria-label="The game did not start"
      data-testid="launch-failure-notice"
    >
      <p className="font-semibold text-destructive">The game did not start</p>
      <p className="mt-1 text-foreground/80">{message}</p>
      {fix || onDismiss ? (
        <div className="mt-2 flex flex-wrap gap-2">
          {fix ? (
            <button type="button" onClick={() => applyFix(fix)} className={actionClass}>
              {fix.label}
            </button>
          ) : null}
          {onDismiss ? (
            <button type="button" onClick={onDismiss} className={actionClass}>
              Dismiss
            </button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
