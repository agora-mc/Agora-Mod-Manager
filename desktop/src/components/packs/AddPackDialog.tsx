/**
 * "Add a pack…" (MASTER_SPEC §34.7, design §2): the catalog's packs in one
 * search box, Kits first, with the file picker kept underneath for a pack that
 * is not in the catalog. Choosing either hands a request to the caller, which
 * opens the one review; nothing is added from here.
 */

import { useEffect, useMemo, useState } from 'react';
import { Search } from 'lucide-react';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog';
import { Button } from '@/components/ui/button';
import { KitBadge } from '@/components/browse/BrowseContextLabels';
import { browseItems, formatError, type PackPlanRequest, type RegistryItem } from '@/lib/tauri';
import { packAddRequest } from './packAddRequest';

export interface AddPackDialogProps {
  onClose: () => void;
  /** Open the review for the chosen pack. */
  onChoose: (title: string, request: PackPlanRequest) => void;
  /** Pick a pack file instead. */
  onPickFile: () => void;
}

/** The catalog's packs Agora can merge, Kits first and the rest in the catalog's own order. */
function kitsFirst(packs: RegistryItem[]): RegistryItem[] {
  return packs.filter((pack) => packAddRequest(pack) !== null).sort((left, right) => Number(right.pack_role === 'kit') - Number(left.pack_role === 'kit'));
}

export function AddPackDialog({ onClose, onChoose, onPickFile }: AddPackDialogProps) {
  const [packs, setPacks] = useState<RegistryItem[] | null>(null);
  const [query, setQuery] = useState('');
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    browseItems('pack')
      .then((listed) => { if (!cancelled) setPacks(kitsFirst(listed)); })
      .catch((cause) => {
        if (cancelled) return;
        setError(formatError(cause));
        setPacks([]);
      });
    return () => { cancelled = true; };
  }, []);

  const matching = useMemo(() => {
    const wanted = query.trim().toLocaleLowerCase();
    if (!wanted) return packs ?? [];
    return (packs ?? []).filter((pack) => (
      pack.name.toLocaleLowerCase().includes(wanted)
      || (pack.description ?? '').toLocaleLowerCase().includes(wanted)
    ));
  }, [packs, query]);

  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="max-w-2xl">
        <DialogTitle>Add a pack</DialogTitle>
        <DialogDescription>
          A pack merges into this instance. Your own mods and edited files are kept when it updates.
        </DialogDescription>

        <label className="relative mt-4 block">
          <Search className="pointer-events-none absolute left-3 top-2.5 h-4 w-4 text-muted-foreground" aria-hidden />
          <input
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Search the catalog…"
            aria-label="Search packs in the catalog"
            className="w-full rounded-lg border border-input bg-background py-2 pl-9 pr-3 text-sm"
          />
        </label>

        {error && <p className="mt-3 text-sm text-destructive">{error}</p>}
        {packs === null && <p className="mt-3 text-sm text-muted-foreground">Loading the catalog…</p>}

        {packs !== null && packs.length === 0 && !error && (
          <p className="mt-3 text-sm text-muted-foreground">No packs in the catalog yet. You can still add a pack file.</p>
        )}

        {packs !== null && packs.length > 0 && (
          <ul className="mt-3 max-h-80 space-y-1 overflow-y-auto" data-testid="add-pack-catalog">
            {matching.length === 0 && <li className="px-2 py-3 text-sm text-muted-foreground">No pack matches that search.</li>}
            {matching.map((pack) => (
              <li key={pack.id}>
                <button
                  type="button"
                  onClick={() => {
                    const request = packAddRequest(pack);
                    if (request) onChoose(`Add ${pack.name}`, request);
                  }}
                  data-testid={`add-pack-${pack.id}`}
                  className="w-full rounded-lg border border-transparent px-3 py-2 text-left hover:border-border hover:bg-accent"
                >
                  <span className="flex flex-wrap items-center gap-2">
                    <span className="font-medium">{pack.name}</span>
                    {pack.pack_role === 'kit' && <KitBadge />}
                  </span>
                  {pack.description && (
                    <span className="mt-0.5 block truncate text-xs text-muted-foreground">{pack.description}</span>
                  )}
                </button>
              </li>
            ))}
          </ul>
        )}

        <div className="mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-border pt-3">
          <Button size="sm" variant="outline" onClick={onPickFile}>From a file…</Button>
          <Button size="sm" variant="ghost" onClick={onClose}>Cancel</Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
