/**
 * The Packs sub-tab, first under Content (MASTER_SPEC §34.7, owner 2026-12-03):
 * the packs merged into this instance, base first, each with what it can do.
 * Every change opens the same review; nothing changes until it is applied.
 */

import { useCallback, useEffect, useState } from 'react';
import { MoreHorizontal, Package } from 'lucide-react';
import { Button } from '@/components/ui/button';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu';
import { useConfirm } from '@/components/ui/confirm';
import {
  formatError,
  packList,
  pickOpenFile,
  type PackApplied,
  type PackMember,
  type PackPlanRequest,
} from '@/lib/tauri';
import { PackReviewDialog } from './PackReviewDialog';
import { AddPackDialog } from './AddPackDialog';
import { ChooseReleaseDialog } from './ChooseReleaseDialog';
import { memberTitle, memberVersion, pinsText } from './packReview';

const PACK_FILE_TYPES = ['mrpack', 'json', 'zip'];

interface OpenReview {
  title: string;
  request: PackPlanRequest;
}

export interface PacksPanelProps {
  instanceId: string;
  locked: boolean;
  /** Called after a change applied, so the page reloads the mod list. */
  onChanged: () => void;
  /** Opens Browse to find Kits; absent where Browse cannot be reached. */
  onFindKits?: () => void;
  /** Opens the Mods tab filtered to this member's mods. */
  onShowMods?: (member: PackMember) => void;
  /**
   * Changes when the page asks for "Add a pack…" from outside this panel (the
   * instance's More menu), which opens the same dialog.
   */
  addRequest?: number;
}

/** The provider id of a pack added from Agora's catalog (`pack_service::CATALOG_PROVIDER`). */
const CATALOG_PROVIDER = 'agora-catalog';

/** A member Agora has no provider for: it updates from a file the player picks. */
export function isLocalMember(member: PackMember): boolean {
  return member.source.provider === 'local'
    || member.source.provider === 'local_file'
    || !member.source.project?.trim();
}

export function PacksPanel({ instanceId, locked, onChanged, onFindKits, onShowMods, addRequest }: PacksPanelProps) {
  const { confirm } = useConfirm();
  const [members, setMembers] = useState<PackMember[] | null>(null);
  const [legacy, setLegacy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [status, setStatus] = useState<string | null>(null);
  const [review, setReview] = useState<OpenReview | null>(null);
  const [addOpen, setAddOpen] = useState(false);
  const [releaseFor, setReleaseFor] = useState<PackMember | null>(null);

  useEffect(() => {
    if (addRequest) setAddOpen(true);
  }, [addRequest]);

  const load = useCallback(async () => {
    setError(null);
    try {
      const listed = await packList(instanceId);
      // Base first, then merged packs in the order they were added.
      setMembers([...listed.members].sort((a, b) => Number(b.role === 'base') - Number(a.role === 'base')));
      setLegacy(listed.legacy);
    } catch (cause) {
      setError(formatError(cause));
      setMembers([]);
    }
  }, [instanceId]);

  useEffect(() => { void load(); }, [load]);

  // Browse's "Add to an instance" and anything else outside this panel can change
  // the instance's packs. The page says so on this event; the list is read again.
  useEffect(() => {
    const onContentChanged = (event: Event) => {
      const detail = (event as CustomEvent<{ instanceId?: string }>).detail;
      if (detail?.instanceId && detail.instanceId !== instanceId) return;
      void load();
    };
    window.addEventListener('agora-instance-content-changed', onContentChanged);
    return () => window.removeEventListener('agora-instance-content-changed', onContentChanged);
  }, [instanceId, load]);

  const open = (title: string, request: PackPlanRequest) => {
    setStatus(null);
    setReview({ title, request });
  };

  const addFile = async () => {
    const picked = await pickOpenFile('Choose a pack to add', PACK_FILE_TYPES);
    if (!picked) return;
    setAddOpen(false);
    open('Add a pack', { operation: { kind: 'add', archive: picked } });
  };

  const updateFromFile = async (member: PackMember) => {
    const name = memberTitle(member);
    const picked = await pickOpenFile(`Choose the new version of ${name}`, PACK_FILE_TYPES);
    if (picked) open(`Update ${name}`, { operation: { kind: 'updateFromFile', memberId: member.member_id, archive: picked } });
  };

  const update = async (member: PackMember) => {
    if (isLocalMember(member)) {
      await updateFromFile(member);
      return;
    }
    open(`Update ${memberTitle(member)}`, { operation: { kind: 'updateMembers', members: [member.member_id] } });
  };

  const updateToRelease = (member: PackMember, release: string) => {
    setReleaseFor(null);
    open(`Update ${memberTitle(member)} to ${release}`, {
      operation: { kind: 'updateMembers', members: [member.member_id], release },
    });
  };

  const detach = async (member: PackMember) => {
    const name = memberTitle(member);
    if (!await confirm({
      title: `Detach ${name}?`,
      body: 'Everything it installed stays, as your own content. Agora stops updating it as a pack, and removing it later removes nothing else.',
      confirmLabel: 'Review detaching',
    })) return;
    open(`Detach ${name}`, { operation: { kind: 'detach', memberId: member.member_id } });
  };

  const applied = (result: PackApplied) => {
    setReview(null);
    const parts = ['Done.'];
    if (result.snapshotId) parts.push('A snapshot was taken first; you can restore it from Snapshots.');
    if (result.keptAside.length > 0) {
      parts.push(`${result.keptAside.length} of your file${result.keptAside.length === 1 ? ' was' : 's were'} kept aside, so removing the pack puts ${result.keptAside.length === 1 ? 'it' : 'them'} back.`);
    }
    if (result.cleanupPending) parts.push('Tidying up did not finish; Agora finishes it the next time it starts.');
    setStatus(parts.join(' '));
    void load();
    onChanged();
  };

  return (
    <section className="space-y-4" data-testid="packs-panel">
      <div className="flex flex-wrap items-center gap-2">
        <div className="mr-auto">
          <h3 className="text-sm font-semibold">Packs in this instance</h3>
          <p className="text-xs text-muted-foreground">
            Packs merge into one instance. Your own mods and edited files are kept when a pack updates.
          </p>
        </div>
        {members && members.length > 1 && (
          <Button size="sm" variant="outline" disabled={locked} onClick={() => open('Update all packs', { operation: { kind: 'updateAll' } })}>
            Update all
          </Button>
        )}
        {members && members.length > 0 && (
          <Button size="sm" disabled={locked} onClick={() => setAddOpen(true)}>Add a pack…</Button>
        )}
      </div>

      {locked && <p className="text-xs text-muted-foreground">This instance is locked. Unlock it to change its packs.</p>}
      {error && <p className="text-sm text-destructive">{error}</p>}
      {status && <p className="text-sm text-primary" role="status">{status}</p>}
      {legacy && (
        <p className="text-xs text-muted-foreground">
          This instance was made before Agora tracked packs separately. Its pack is shown from what it installed; the first change records it properly.
        </p>
      )}

      {members === null && <p className="text-sm text-muted-foreground">Loading packs…</p>}

      {members !== null && members.length === 0 && !error && (
        <div className="rounded-xl border border-dashed border-border p-6 text-center space-y-3" data-testid="packs-empty">
          <Package className="mx-auto size-8 text-muted-foreground" aria-hidden />
          <p className="text-sm">No packs in this instance yet. Add a modpack or a Kit, and Agora merges it with what is already here.</p>
          <div className="flex justify-center gap-2">
            <Button size="sm" disabled={locked} onClick={() => setAddOpen(true)}>Add a pack…</Button>
            {onFindKits && <Button size="sm" variant="outline" onClick={onFindKits}>Browse packs</Button>}
          </div>
        </div>
      )}

      {members && members.length > 0 && (
        <ul className="space-y-2">
          {members.map((member) => {
            const version = memberVersion(member);
            const madeFor = pinsText(member.pins);
            const adapted = member.adapted_to ? pinsText(member.adapted_to) : null;
            return (
              <li key={member.member_id} className="rounded-xl border border-border bg-card p-4" data-testid={`pack-member-${member.member_id}`}>
                <div className="flex flex-wrap items-start gap-3">
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-medium">{memberTitle(member)}</span>
                      <RoleChip member={member} />
                      {version && <span className="text-xs text-muted-foreground">{version}</span>}
                    </div>
                    <p className="text-xs text-muted-foreground">
                      {madeFor ? `Made for ${madeFor}` : 'The pack does not say which version it is for'}
                      {adapted && ` · adapted to ${adapted}`}
                      {` · ${member.baseline.length} file${member.baseline.length === 1 ? '' : 's'}`}
                    </p>
                  </div>
                  <div className="flex flex-wrap gap-2">
                    <div className="flex">
                      <Button
                        size="sm"
                        variant="outline"
                        className={isLocalMember(member) ? undefined : 'rounded-r-none'}
                        disabled={locked}
                        onClick={() => void update(member)}
                      >
                        {isLocalMember(member) ? 'Update from a file…' : 'Update'}
                      </Button>
                      {!isLocalMember(member) && (
                        <DropdownMenu>
                          <DropdownMenuTrigger asChild>
                            <Button
                              size="sm"
                              variant="outline"
                              className="rounded-l-none border-l-0 px-2"
                              disabled={locked}
                              aria-label={`More for ${memberTitle(member)}`}
                              title="Other ways to update"
                            >
                              <MoreHorizontal className="size-4" aria-hidden />
                            </Button>
                          </DropdownMenuTrigger>
                          <DropdownMenuContent align="end">
                            {member.source.provider === CATALOG_PROVIDER && (
                              <DropdownMenuItem onSelect={() => setReleaseFor(member)}>Choose a release…</DropdownMenuItem>
                            )}
                            <DropdownMenuItem onSelect={() => void updateFromFile(member)}>Update from a file…</DropdownMenuItem>
                          </DropdownMenuContent>
                        </DropdownMenu>
                      )}
                    </div>
                    {member.role !== 'base' && (
                      <Button size="sm" variant="outline" disabled={locked} onClick={() => open(`Remove ${memberTitle(member)}`, { operation: { kind: 'remove', memberId: member.member_id } })}>
                        Remove
                      </Button>
                    )}
                    <Button size="sm" variant="ghost" disabled={locked} onClick={() => void detach(member)}>Detach</Button>
                    {onShowMods && (
                      <Button size="sm" variant="ghost" onClick={() => onShowMods(member)}>Show its mods</Button>
                    )}
                  </div>
                </div>
              </li>
            );
          })}
        </ul>
      )}

      {addOpen && !locked && (
        <AddPackDialog
          onClose={() => setAddOpen(false)}
          onChoose={(title, request) => {
            setAddOpen(false);
            open(title, request);
          }}
          onPickFile={() => void addFile()}
        />
      )}

      {releaseFor && !locked && (
        <ChooseReleaseDialog
          packId={releaseFor.source.project ?? ''}
          name={memberTitle(releaseFor)}
          installed={releaseFor.revision.version_id}
          onClose={() => setReleaseFor(null)}
          onChoose={(release) => updateToRelease(releaseFor, release)}
        />
      )}

      {review && (
        <PackReviewDialog
          instanceId={instanceId}
          title={review.title}
          request={review.request}
          onClose={() => setReview(null)}
          onApplied={applied}
        />
      )}
    </section>
  );
}

function RoleChip({ member }: { member: PackMember }) {
  const label = member.role === 'base' ? 'Base' : member.kit ? 'Kit' : 'Pack';
  const tip = member.role === 'base'
    ? 'The pack this instance was made from. Detach it to keep its content as your own.'
    : member.kit
      ? 'A Kit: a small pack made to add to an instance.'
      : 'A pack merged into this instance.';
  return (
    <span title={tip} className="rounded-full border border-border bg-muted px-2 py-0.5 text-[10px] font-semibold uppercase tracking-wide">
      {label}
    </span>
  );
}
