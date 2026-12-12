/**
 * Installing several selected catalog entries, the way a game's Browse selection bar does it:
 *
 * - Entries Agora downloads itself (`github_release`, `direct_hash`) install one after another,
 *   on their own. One that fails says so on its own card, and the rest still install.
 * - Entries the player downloads themselves (`manual_link`, such as Nexus Mods) open their
 *   "download it yourself" dialog one at a time; closing one (installed, skipped or cancelled)
 *   opens the next.
 *
 * Both runs start together, so the downloads go on while the player is busy with a dialog.
 */

import { useCallback, useRef, useState } from 'react';
import type { CatalogEntry } from './api';

/** Whether Agora fetches this entry's file itself, rather than the player bringing it. */
export function downloadsItself(entry: CatalogEntry): boolean {
  return entry.downloadStrategy === 'github_release' || entry.downloadStrategy === 'direct_hash';
}

export interface DirectProgress {
  /** The entry installing now. */
  current: CatalogEntry;
  /** 1-based position of `current` in the run. */
  position: number;
  total: number;
}

export interface BulkInstallQueue {
  /** Start a run. Returns false (and does nothing) for an empty selection or while one is running. */
  start: (entries: readonly CatalogEntry[]) => boolean;
  /** The entries Agora is installing now, or null when none are. */
  direct: DirectProgress | null;
  /** The entry whose dialog should be open now, or null. */
  manual: CatalogEntry | null;
  /** Where `manual` is in its run ("2 of 3"). */
  manualPosition: { index: number; total: number } | null;
  /** The open dialog closed: open the next one, if any. */
  closeManual: () => void;
  /** A run (either kind) is still going. */
  running: boolean;
}

/**
 * `install` installs one entry and settles when it is done; a rejection counts as that entry
 * failing, never as the end of the run.
 */
export function useBulkInstallQueue(install: (entry: CatalogEntry) => Promise<unknown>): BulkInstallQueue {
  const [direct, setDirect] = useState<DirectProgress | null>(null);
  const [manualRun, setManualRun] = useState<{ entries: CatalogEntry[]; index: number } | null>(null);
  // Set at once (state lags a render), so a double click cannot start two runs.
  const directRunning = useRef(false);
  const manualOpen = useRef(false);
  const latestInstall = useRef(install);
  latestInstall.current = install;

  const start = useCallback((entries: readonly CatalogEntry[]): boolean => {
    // One run at a time: the selection bar's Install waits for the last one to finish.
    if (entries.length === 0 || directRunning.current || manualOpen.current) return false;
    const directs = entries.filter(downloadsItself);
    const manuals = entries.filter((entry) => !downloadsItself(entry));
    if (manuals.length > 0) {
      manualOpen.current = true;
      setManualRun({ entries: manuals, index: 0 });
    }
    if (directs.length > 0) {
      directRunning.current = true;
      void (async () => {
        try {
          for (let index = 0; index < directs.length; index += 1) {
            setDirect({ current: directs[index], position: index + 1, total: directs.length });
            try {
              await latestInstall.current(directs[index]);
            } catch {
              // The entry's own card says what went wrong; the next one still installs.
            }
          }
        } finally {
          directRunning.current = false;
          setDirect(null);
        }
      })();
    }
    return true;
  }, []);

  const closeManual = useCallback(() => {
    setManualRun((current) => {
      if (!current) return null;
      const index = current.index + 1;
      if (index < current.entries.length) return { ...current, index };
      manualOpen.current = false;
      return null;
    });
  }, []);

  const manual = manualRun ? manualRun.entries[manualRun.index] : null;
  return {
    start,
    direct,
    manual,
    manualPosition: manualRun ? { index: manualRun.index + 1, total: manualRun.entries.length } : null,
    closeManual,
    running: direct !== null || manualRun !== null,
  };
}
