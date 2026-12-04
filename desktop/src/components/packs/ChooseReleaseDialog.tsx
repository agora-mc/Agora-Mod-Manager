/**
 * "Choose a release…" for a pack from Agora's catalog (`pack update <member>
 * --release`): its locked releases, newest first, with the installed one
 * marked. Choosing one hands the release to the caller, which opens the one
 * review; nothing changes from here.
 */

import { useEffect, useState } from 'react';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog';
import { Button } from '@/components/ui/button';
import { formatError, listPackVersions, type PackVersionRow } from '@/lib/tauri';

export interface ChooseReleaseDialogProps {
  /** The catalog pack's id (the member's `source.project`). */
  packId: string;
  name: string;
  /** The release installed now, marked in the list. */
  installed: string | null;
  onClose: () => void;
  onChoose: (release: string) => void;
}

export function ChooseReleaseDialog({ packId, name, installed, onClose, onChoose }: ChooseReleaseDialogProps) {
  const [releases, setReleases] = useState<PackVersionRow[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    listPackVersions(packId)
      .then((listed) => { if (!cancelled) setReleases(listed); })
      .catch((cause) => {
        if (cancelled) return;
        setError(formatError(cause));
        setReleases([]);
      });
    return () => { cancelled = true; };
  }, [packId]);

  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="max-w-lg max-h-[80vh] flex flex-col">
        <DialogTitle>{`Choose a release of ${name}`}</DialogTitle>
        <DialogDescription>
          The review that follows shows what changes before anything is applied.
        </DialogDescription>
        <div className="min-h-0 flex-1 overflow-y-auto space-y-1">
          {releases === null && <p className="text-sm text-muted-foreground">Loading releases…</p>}
          {error && <p className="text-sm text-destructive">{error}</p>}
          {releases !== null && releases.length === 0 && !error && (
            <p className="text-sm text-muted-foreground">This pack has no releases to choose from.</p>
          )}
          {releases?.map((release) => (
            <button
              key={release.version}
              type="button"
              data-testid={`pack-release-${release.version}`}
              className="flex w-full items-center gap-3 rounded-lg border border-border px-3 py-2 text-left text-sm hover:bg-accent"
              onClick={() => onChoose(release.version)}
            >
              <span className="font-medium">{release.version}</span>
              <span className="text-xs text-muted-foreground">
                {`Minecraft ${release.minecraft_version} · ${release.loader}`}
              </span>
              {release.version === installed && (
                <span className="ml-auto rounded-full border border-border bg-muted px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide">
                  Installed
                </span>
              )}
            </button>
          ))}
        </div>
        <div className="flex justify-end">
          <Button variant="outline" size="sm" onClick={onClose}>Cancel</Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
