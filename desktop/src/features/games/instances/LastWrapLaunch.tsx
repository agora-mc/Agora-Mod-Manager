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
import { getLastWrap, type LastWrapInfo, type WrapLaunchRetry } from './api';
import { lastLaunchLine } from './lastLaunch';

export function LastWrapLaunch({ instanceId, awaitingWrapper = false, busy = false, onRetry }: {
  instanceId: string;
  awaitingWrapper?: boolean;
  busy?: boolean;
  onRetry?: (retry: WrapLaunchRetry) => void;
}) {
  const [info, setInfo] = useState<LastWrapInfo | null>(null);
  const [open, setOpen] = useState(false);

  useEffect(() => {
    let live = true;
    setInfo(null);
    setOpen(false);
    let timer: ReturnType<typeof setTimeout> | undefined;
    const deadline = Date.now() + 120_000;
    const read = async () => {
      try {
        const value = await getLastWrap(instanceId);
        if (!live) return;
        setInfo(value);
        if (awaitingWrapper && value.supported && Date.now() < deadline) {
          timer = setTimeout(() => void read(), 1500);
        }
      } catch {
        if (live) setInfo(null);
      }
    };
    void read();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [instanceId, awaitingWrapper]);

  if (info === null) return null;
  const line = lastLaunchLine(info);
  if (line === null) return null;

  return (
    <section
      aria-label="The last launch through the wrapper"
      className="space-y-2 rounded-xl border border-border bg-card p-5"
      data-testid="last-wrap"
    >
      <p className="text-sm">{info.retry ? info.note : line}</p>
      {info.retry && onRetry && (
        <Button type="button" size="sm" disabled={busy} onClick={() => {
          if (info.retry) onRetry(info.retry);
        }}>
          {info.retry.reason === 'redirectedFolder' ? 'Skip those files' : 'Start anyway'}
        </Button>
      )}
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
