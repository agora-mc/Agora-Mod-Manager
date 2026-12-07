/**
 * Deploy the game folder now, or take it down, without launching: what `agora games instance
 * deploy` and `undeploy` do. Useful before running an outside tool against the deployed folder,
 * or to free the disk space a copied deployment uses. A launch deploys and a closed session
 * keeps the game's writes either way, so this is never needed to play.
 */

import { useState } from 'react';
import { Loader2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { useConfirm } from '@/components/ui/confirm';
import { deployGameInstance, gamesErrorCode, gamesErrorMessage, undeployGameInstance } from './api';

/** What the screen says when a folder inside the instance points somewhere else. */
export const REDIRECTED_SENTENCE =
  'Agora found a folder inside its own instance folder that points somewhere else. It will leave it and everything in it alone.';

/** How many paths a deploy outcome or a harvest report says it left alone. */
function skippedCount(report: unknown): number {
  const paths = new Set<string>();
  const collect = (value: unknown, key: string) => {
    if (typeof value !== 'object' || value === null) return;
    const list = (value as Record<string, unknown>)[key];
    if (!Array.isArray(list)) return;
    for (const item of list) paths.add(`${key}:${String(item)}`);
  };
  const outer = report as Record<string, unknown> | null;
  if (typeof outer === 'object' && outer !== null && typeof outer.harvest === 'object') {
    collect(outer.harvest, 'skipped_redirected');
    collect(outer.harvest, 'skipped_farm_entries');
  }
  collect(report, 'skipped_redirected');
  collect(report, 'skipped_farm_entries');
  return paths.size;
}

/** One sentence naming what a deploy or undeploy left alone, or nothing when it left none. */
function skippedLine(report: unknown): string {
  const skipped = skippedCount(report);
  return skipped === 0
    ? ''
    : ` Left ${skipped} file${skipped === 1 ? '' : 's'} alone, under a folder that points somewhere else.`;
}

export function DeploymentActions({ instanceId, running }: { instanceId: string; running: boolean }) {
  const { confirm } = useConfirm();
  const [busy, setBusy] = useState<'deploy' | 'undeploy' | null>(null);
  const [note, setNote] = useState<{ text: string; error: boolean; retry?: 'deploy' | 'undeploy' } | null>(null);

  const deploy = async (skipRedirected = false) => {
    setBusy('deploy');
    setNote(null);
    try {
      const done = await deployGameInstance(instanceId, undefined, skipRedirected);
      setNote({
        text: `${done.outcome.status === 'up_to_date'
          ? `The ${done.mode} deployment was already up to date.`
          : `Deployed as ${done.mode}.`}${skippedLine(done.outcome)}`,
        error: false,
      });
    } catch (failure) {
      setNote({
        text: gamesErrorMessage(failure),
        error: true,
        retry: gamesErrorCode(failure) === 'redirected_folder' ? 'deploy' : undefined,
      });
    } finally {
      setBusy(null);
    }
  };

  const undeploy = async (skipRedirected = false) => {
    const ok = await confirm({
      title: 'Take the deployed game folder down?',
      body: 'What the game wrote there is kept in the instance first. The next launch deploys it again.',
      confirmLabel: 'Take it down',
    });
    if (!ok) return;
    setBusy('undeploy');
    setNote(null);
    try {
      const kept = await undeployGameInstance(instanceId, skipRedirected);
      const count = kept.copied_to_writable.length;
      setNote({
        text: `${count === 0
          ? 'Taken down. The game had written nothing new.'
          : `Taken down. Kept ${count} file${count === 1 ? '' : 's'} the game wrote.`}${skippedLine(kept)}`,
        error: false,
      });
    } catch (failure) {
      setNote({
        text: gamesErrorMessage(failure),
        error: true,
        retry: gamesErrorCode(failure) === 'redirected_folder' ? 'undeploy' : undefined,
      });
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="space-y-2 border-t border-border pt-3" data-testid="deployment-actions">
      <p className="text-xs text-muted-foreground">
        A launch deploys the game folder for you. Deploy it now to point another tool at it, or take it down to free the space.
      </p>
      <div className="flex flex-wrap gap-2">
        <Button size="sm" variant="outline" disabled={running || busy !== null} onClick={() => void deploy()}>
          {busy === 'deploy' && <Loader2 className="size-4 animate-spin" aria-hidden="true" />}
          Deploy now
        </Button>
        <Button size="sm" variant="outline" disabled={running || busy !== null} onClick={() => void undeploy()}>
          {busy === 'undeploy' && <Loader2 className="size-4 animate-spin" aria-hidden="true" />}
          Take it down
        </Button>
      </div>
      {note && (
        <div className="space-y-2">
          <p role={note.error ? 'alert' : 'status'} className={note.error ? 'text-xs text-destructive' : 'text-xs text-muted-foreground'}>
            {note.text}
          </p>
          {note.retry !== undefined && (
            <div className="space-y-1" data-testid="skip-redirected">
              <p className="text-xs text-muted-foreground">{REDIRECTED_SENTENCE}</p>
              <Button
                size="sm"
                variant="outline"
                disabled={busy !== null}
                onClick={() => void (note.retry === 'undeploy' ? undeploy(true) : deploy(true))}
              >
                Skip those files
              </Button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
