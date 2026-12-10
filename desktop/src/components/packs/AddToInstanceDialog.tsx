/**
 * "Add to an instance" on a pack's page (MASTER_SPEC §34.7, design §5): choose
 * an existing instance, review the change through the one review, and say where
 * the pack went. Instances already on the pack's version and loader come first;
 * a mismatch needs no screen of its own, because the review asks it.
 */

import { useEffect, useMemo, useState } from 'react';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog';
import { Button } from '@/components/ui/button';
import {
  formatError,
  listInstances,
  type InstanceRow,
  type PackPlanRequest,
  type RegistryItem,
} from '@/lib/tauri';
import { PackReviewDialog } from './PackReviewDialog';
import { packAddRequest } from './packAddRequest';

export interface AddToInstanceDialogProps {
  item: RegistryItem;
  /** What the pack was built for, when it says. */
  target: { mcVersion: string; loader: string } | null;
  onClose: () => void;
  /** Opens the instance this pack was just added to. */
  onOpenInstance?: (instanceId: string) => void;
}

type Phase = 'picking' | 'reviewing' | 'added';

export function AddToInstanceDialog({ item, target, onClose, onOpenInstance }: AddToInstanceDialogProps) {
  const [instances, setInstances] = useState<InstanceRow[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [phase, setPhase] = useState<Phase>('picking');
  const [chosen, setChosen] = useState<InstanceRow | null>(null);
  const request = useMemo<PackPlanRequest | null>(() => packAddRequest(item), [item]);

  useEffect(() => {
    let cancelled = false;
    listInstances()
      .then((rows) => { if (!cancelled) setInstances(rows); })
      .catch((cause) => {
        if (cancelled) return;
        setError(formatError(cause));
        setInstances([]);
      });
    return () => { cancelled = true; };
  }, []);

  // The instances already on the pack's version and loader first. Everything
  // else still gets listed, with what it is, so the pack can be added to it.
  const ordered = useMemo(() => {
    const fits = (instance: InstanceRow) => Boolean(target)
      && instance.minecraft_version === target!.mcVersion
      && instance.loader === target!.loader;
    return [...(instances ?? [])].sort((left, right) => Number(fits(right)) - Number(fits(left)));
  }, [instances, target]);

  if (phase === 'reviewing' && chosen && request) {
    return (
      <PackReviewDialog
        instanceId={chosen.instance_id}
        title={`Add ${item.name}`}
        request={request}
        onClose={() => setPhase('picking')}
        onApplied={() => {
          // The instance's editor may still be open behind Browse: tell it to read the instance again.
          window.dispatchEvent(new CustomEvent('agora-instance-content-changed', {
            detail: { instanceId: chosen.instance_id },
          }));
          setPhase('added');
        }}
      />
    );
  }

  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="max-w-xl">
        <DialogTitle>{phase === 'added' ? `Added to ${chosen?.name ?? 'the instance'}.` : `Add ${item.name} to an instance`}</DialogTitle>
        <DialogDescription>
          {phase === 'added'
            ? 'The pack was merged into the instance. It is listed on the instance’s Packs tab.'
            : 'The pack merges into the instance you choose. Nothing changes until you review and apply it.'}
        </DialogDescription>

        {phase === 'picking' && (
          <>
            {error && <p className="mt-3 text-sm text-destructive">{error}</p>}
            {!request && <p className="mt-3 text-sm text-destructive">Agora cannot add this pack to an instance yet.</p>}
            {instances === null && <p className="mt-3 text-sm text-muted-foreground">Loading instances…</p>}
            {instances !== null && instances.length === 0 && (
              <p className="mt-3 text-sm text-muted-foreground">No instances yet. Create one from this pack first.</p>
            )}
            {ordered.length > 0 && (
              <ul className="mt-3 max-h-80 space-y-1 overflow-y-auto" data-testid="add-pack-instances">
                {ordered.map((instance) => {
                  const fits = Boolean(target)
                    && instance.minecraft_version === target!.mcVersion
                    && instance.loader === target!.loader;
                  return (
                    <li key={instance.instance_id}>
                      <button
                        type="button"
                        disabled={!request || instance.is_locked}
                        onClick={() => { setChosen(instance); setPhase('reviewing'); }}
                        data-testid={`add-pack-instance-${instance.instance_id}`}
                        className="w-full rounded-lg border border-transparent px-3 py-2 text-left hover:border-border hover:bg-accent disabled:opacity-50"
                      >
                        <span className="block font-medium">{instance.name}</span>
                        {!fits && (
                          <span className="mt-0.5 block text-xs text-muted-foreground">
                            Minecraft {instance.minecraft_version} · {instance.loader} {instance.loader_version}
                          </span>
                        )}
                        {instance.is_locked && (
                          <span className="mt-0.5 block text-xs text-muted-foreground">
                            Locked. Unlock it on its page to add packs.
                          </span>
                        )}
                      </button>
                    </li>
                  );
                })}
              </ul>
            )}
          </>
        )}

        {phase === 'added' && (
          <div className="mt-4 flex flex-wrap gap-2">
            {onOpenInstance && chosen && (
              <Button size="sm" onClick={() => onOpenInstance(chosen.instance_id)}>Open the instance</Button>
            )}
            <Button size="sm" variant="outline" onClick={onClose}>Close</Button>
          </div>
        )}

        {phase === 'picking' && (
          <div className="mt-4 flex justify-end border-t border-border pt-3">
            <Button size="sm" variant="ghost" onClick={onClose}>Cancel</Button>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
