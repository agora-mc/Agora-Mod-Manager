import { useCallback, useEffect, useState } from 'react';
import { useConfirm } from '@/components/ui/confirm';
import {
  instanceRecoveryResolve,
  instanceRecoveryStatus,
  type InstanceRecoveryPending,
  type InstanceRecoveryResolution,
} from '@/lib/tauri';

/**
 * The way out of an interrupted change Agora could not finish or undo on its own
 * (MASTER_SPEC §32.11). While one is left in the instance folder, every change to
 * the instance is refused (`ERR_INSTANCE_NEEDS_ATTENTION`); this banner is where the
 * player decides, with the same two actions as `agora instance recover`:
 *
 * - **Try again** settles it if the evidence decides now, and otherwise shows why not.
 * - **Keep files aside** moves what is left into the instance's `.agora/moved-aside/`
 *   folder, after a confirmation that names the risk. Nothing is deleted.
 *
 * Amber, not red: nothing is broken yet, the instance is only paused.
 */
export function InstanceRecoveryBanner({
  instanceId,
  onResolved,
}: {
  instanceId: string;
  /** Called after the instance stopped needing attention, so the page can reload it. */
  onResolved?: () => void;
}) {
  const { confirm } = useConfirm();
  const [pending, setPending] = useState<InstanceRecoveryPending[]>([]);
  const [result, setResult] = useState<InstanceRecoveryResolution | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [working, setWorking] = useState(false);

  const refresh = useCallback(async () => {
    try {
      setPending((await instanceRecoveryStatus(instanceId)) ?? []);
    } catch {
      // Not knowing is not a reason to show a banner; the refusal itself still explains.
      setPending([]);
    }
  }, [instanceId]);

  useEffect(() => {
    setResult(null);
    setError(null);
    void refresh();
  }, [refresh]);

  const run = async (keepAside: boolean) => {
    setWorking(true);
    setError(null);
    try {
      const done = await instanceRecoveryResolve(instanceId, keepAside);
      setResult(done);
      const left = (await instanceRecoveryStatus(instanceId)) ?? [];
      setPending(left);
      if (left.length === 0 && !done.busy && !done.cantTell) onResolved?.();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setWorking(false);
    }
  };

  const keepAside = async () => {
    const ok = await confirm({
      title: 'Keep Agora’s files aside and continue?',
      body: (
        <div className="space-y-2 text-sm">
          <p>
            Agora will move the files it left from the interrupted change into this instance’s{' '}
            <code>.agora/moved-aside</code> folder. Nothing is deleted.
          </p>
          <p>
            The change was cut off partway, so the instance may now hold some of the new files and
            some of the old. If it doesn’t play right, restore the snapshot taken before the change
            from Backups &amp; Versions → Snapshots.
          </p>
        </div>
      ),
      confirmLabel: 'Keep aside and continue',
    });
    if (ok) await run(true);
  };

  if (pending.length === 0) {
    if (!result || result.keptAt.length === 0) return null;
    return (
      <div
        className="mt-3 rounded-lg border border-emerald-700/40 bg-emerald-500/10 px-3 py-2 text-xs dark:border-emerald-300/40"
        role="status"
      >
        <p className="font-semibold text-emerald-700 dark:text-emerald-300">Files kept aside</p>
        <p className="text-foreground/80">
          The instance can be changed again. Agora’s leftover files are in{' '}
          <span className="break-all font-mono">{result.keptAt.join(', ')}</span>.
        </p>
      </div>
    );
  }

  const actionClass =
    'rounded-sm border border-amber-700/40 bg-background/60 px-2 py-1 text-xs font-medium text-foreground hover:bg-background disabled:opacity-50 dark:border-amber-300/40';
  const reasons = result?.unresolved.map((left) => left.reason) ?? [];
  return (
    <div
      className="mt-3 flex flex-wrap items-start justify-between gap-x-3 gap-y-2 rounded-lg border border-amber-700/50 bg-amber-500/10 px-3 py-2 text-xs dark:border-amber-300/40"
      role="alert"
      aria-label="Instance needs attention"
      data-testid="instance-recovery-banner"
    >
      <div className="min-w-48 flex-1 space-y-1">
        <p className="font-semibold text-amber-800 dark:text-amber-300">Needs attention</p>
        <p className="text-foreground/80">
          Agora was stopped partway through changing this instance and couldn’t tell whether to
          finish or undo it, so changes to it are paused. You can still play, but the instance
          may hold part of that change.
        </p>
        {result?.busy ? <p className="text-foreground/80">{result.busy}</p> : null}
        {result?.cantTell ? (
          <p className="text-foreground/80">
            Agora can’t tell whether this instance’s game is running, so it left everything as it
            was: {result.cantTell}
          </p>
        ) : null}
        {reasons.length > 0 ? (
          <details className="text-foreground/70">
            <summary className="cursor-pointer">Why Agora couldn’t decide</summary>
            <ul className="mt-1 list-disc space-y-1 pl-4">
              {reasons.map((reason) => (
                <li key={reason} className="break-words">{reason}</li>
              ))}
            </ul>
          </details>
        ) : null}
        {error ? <p className="text-red-700 dark:text-red-300">{error}</p> : null}
      </div>
      <div className="flex flex-wrap gap-2">
        <button type="button" onClick={() => { void run(false); }} disabled={working} className={actionClass}>
          {working ? 'Working…' : 'Try again'}
        </button>
        <button type="button" onClick={() => { void keepAside(); }} disabled={working} className={actionClass}>
          Keep files aside…
        </button>
      </div>
    </div>
  );
}
