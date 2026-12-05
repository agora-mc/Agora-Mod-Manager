/**
 * The last launch through `agora games wrap`, on the instance page: one line, and the run's own log
 * entry behind "Show details".
 *
 * The wrapper's account otherwise goes only to its log, and Steam throws a game's standard error
 * away, so a launch that had no mods used to be unexplainable. Nothing is drawn off Linux, or
 * before the wrapper has run this instance.
 */

import { useEffect, useState } from 'react';
import { Button } from '@/components/ui/button';
import { gamesErrorMessage, getLastWrap, type LastWrapInfo } from './api';
import { lastLaunchLine } from './lastLaunch';

export function LastWrapLaunch({ instanceId }: { instanceId: string }) {
  const [info, setInfo] = useState<LastWrapInfo | null>(null);
  const [open, setOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    setInfo(null);
    setOpen(false);
    setError(null);
    getLastWrap(instanceId)
      .then((value) => {
        if (live) setInfo(value);
      })
      .catch((failure: unknown) => {
        if (live) setError(gamesErrorMessage(failure));
      });
    return () => {
      live = false;
    };
  }, [instanceId]);

  if (error !== null) return null;
  if (info === null) return null;
  const line = lastLaunchLine(info);
  if (line === null) return null;

  return (
    <section
      aria-label="The last launch through the wrapper"
      className="space-y-2 rounded-xl border border-border bg-card p-5"
      data-testid="last-wrap"
    >
      <p className="text-sm">{line}</p>
      <Button
        type="button"
        variant="outline"
        size="sm"
        aria-expanded={open}
        onClick={() => setOpen((was) => !was)}
      >
        {open ? 'Hide details' : 'Show details'}
      </Button>
      {open && info.entry !== null && (
        <pre
          className="overflow-x-auto rounded bg-muted p-2 text-xs whitespace-pre-wrap"
          data-testid="last-wrap-entry"
        >
          {info.entry}
        </pre>
      )}
    </section>
  );
}
