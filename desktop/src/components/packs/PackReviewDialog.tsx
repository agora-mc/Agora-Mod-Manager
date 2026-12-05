/**
 * The one review every pack change goes through (MASTER_SPEC §34.7): add,
 * update, remove and detach all open it. It shows the planner's plan, asks its
 * questions, and changes nothing until Apply.
 *
 * Layout: the title and summary line are pinned to the top and the footer
 * (snapshot box, Apply) to the bottom; only the body between them scrolls, so
 * Apply is always in view however long the review is (owner, 2026-12-03).
 */

import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { ChevronRight } from 'lucide-react';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '@/components/ui/dialog';
import { Button } from '@/components/ui/button';
import { ChoiceCards } from '@/components/instance-kit/ChoiceCards';
import {
  errorCode,
  formatError,
  getSetting,
  packApply,
  packDiscard,
  packPlan,
  packReplan,
  type PackApplied,
  type PackChange,
  type PackChoices,
  type PackDecision,
  type PackPlanRequest,
  type PackReview,
  type PinMismatch,
} from '@/lib/tauri';
import { cn } from '@/lib/utils';
import {
  fileName,
  groupChanges,
  groupLabel,
  groupOf,
  identityName,
  issueSeverity,
  issueText,
  openQuestions,
  optionLabel,
  pathVersionLabel,
  CHANGED_REFUSAL,
  HOST_UNDECLARED_REFUSAL,
  NO_OVERRIDES,
  pinsText,
  RUNNING_REFUSAL,
  sameIdentity,
  sameModAnswer,
  summaryLine,
  takesAcceptChanged,
  takesUnverified,
  UNVERIFIED_REFUSAL,
  withAllFiles,
  withAllVersions,
  withFile,
  withOverrides,
  withPath,
  withSameMod,
  withVersion,
  type ChangeGroupId,
  type PackOverrides,
} from './packReview';

type Busy = 'planning' | 'replanning' | 'applying' | null;
type VersionDecision = Extract<PackDecision, { kind: 'version' }>;
type FileDecision = Extract<PackDecision, { kind: 'file' }>;
type PathDecision = Extract<PackDecision, { kind: 'pathCollision' }>;
type SameModDecision = Extract<PackDecision, { kind: 'sameMod' }>;

export interface PackReviewDialogProps {
  instanceId: string;
  /** "Add Fabulously Optimized", "Update Better Combat Kit", ... */
  title: string;
  request: PackPlanRequest;
  onClose: () => void;
  onApplied: (result: PackApplied) => void;
}

const SNAPSHOT_SETTING = 'snapshot_before_pack_changes';
const STALE = 'ERR_PACK_REVIEW_STALE';
const NOT_REVIEWED = 'ERR_PACK_NOT_REVIEWED';

export function PackReviewDialog({ instanceId, title, request, onClose, onApplied }: PackReviewDialogProps) {
  const [review, setReview] = useState<PackReview | null>(null);
  const [choices, setChoices] = useState<PackChoices>({});
  const [busy, setBusy] = useState<Busy>('planning');
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  // The setting's answer and the player's own are kept apart, so a setting read that arrives
  // after the player clicked never overwrites the click.
  const [snapshotDefault, setSnapshotDefault] = useState(true);
  const [snapshotAnswer, setSnapshotAnswer] = useState<boolean | null>(null);
  const snapshot = snapshotAnswer ?? snapshotDefault;
  // The planner drops a look-alike question once it is answered, so the review remembers every
  // one it has asked: the player can still change an answer before applying.
  const [asked, setAsked] = useState<SameModDecision[]>([]);
  // The review the server holds for this dialog, for discarding it when it is replaced or the
  // dialog closes unapplied. `generation` ties each plan request to the dialog that is still
  // waiting for it: a late answer (a closed dialog, a superseded request) is discarded at once,
  // so its staged downloads are not left behind.
  const openId = useRef<string | null>(null);
  const generation = useRef(0);
  // A refusal the player may override (files with no hash, a running game), and the overrides
  // they have given for this dialog. The ref is what `plan` sends; the state is what renders.
  const [refusal, setRefusal] = useState<string | null>(null);
  const [overrides, setOverrides] = useState<PackOverrides>(NO_OVERRIDES);
  const overridesRef = useRef(overrides);

  const forget = () => {
    if (openId.current) void packDiscard(openId.current).catch(() => undefined);
    openId.current = null;
  };

  const plan = useCallback(async () => {
    const mine = ++generation.current;
    forget();
    setBusy('planning');
    setError(null);
    setRefusal(null);
    setReview(null);
    try {
      const planned = await packPlan(instanceId, withOverrides(request, overridesRef.current));
      if (mine !== generation.current) {
        void packDiscard(planned.reviewId).catch(() => undefined);
        return;
      }
      openId.current = planned.reviewId;
      setReview(planned);
      setChoices({});
      setAsked([]);
    } catch (cause) {
      if (mine === generation.current) {
        setError(formatError(cause));
        setRefusal(errorCode(cause));
      }
    } finally {
      if (mine === generation.current) setBusy(null);
    }
    // `forget` only reads the ref.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [instanceId, request]);

  useEffect(() => {
    void plan();
    let live = true;
    void getSetting(SNAPSHOT_SETTING)
      .then((value) => { if (live) setSnapshotDefault(value !== false); })
      .catch(() => undefined);
    return () => {
      live = false;
      generation.current += 1;
      forget();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [plan]);

  /** Plan again with one more override, after the player chose it over a refusal. */
  const override = (which: keyof PackOverrides) => {
    const next = { ...overridesRef.current, [which]: true };
    overridesRef.current = next;
    setOverrides(next);
    setNotice(null);
    void plan();
  };

  /** The review is gone on the server (spent, expired, or the instance changed). */
  const replanAfter = async (message: string) => {
    openId.current = null;
    setNotice(message);
    await plan();
  };

  const answer = async (next: PackChoices) => {
    if (!review || busy) return;
    const previous = choices;
    setChoices(next);
    setBusy('replanning');
    setError(null);
    try {
      setReview(await packReplan(review.reviewId, next));
    } catch (cause) {
      setChoices(previous);
      const code = errorCode(cause);
      if (code === STALE) {
        forget();
        await replanAfter('Something changed in the instance since this review opened. Here is the new plan.');
        return;
      }
      if (code === NOT_REVIEWED) {
        await replanAfter('This review was open too long and expired. Here is a fresh plan.');
        return;
      }
      // A refused answer keeps the original preview, so the old answers stand.
      setError(formatError(cause));
    } finally {
      setBusy((current) => (current === 'replanning' ? null : current));
    }
  };

  const migrating = review?.plan.decisions.some(
    (decision) => decision.kind === 'packPinMismatch' && decision.selected === 'migrate',
  ) ?? false;

  const apply = async () => {
    if (!review) return;
    setBusy('applying');
    setError(null);
    try {
      const result = await packApply(review.reviewId, review.revision, instanceId, migrating ? true : snapshot);
      openId.current = null;
      onApplied(result);
    } catch (cause) {
      // A confirmation spends the review whether or not the change then succeeds, so there is
      // nothing left to apply: a stale one plans again, any other failure says why and offers to.
      openId.current = null;
      if (errorCode(cause) === STALE) {
        await replanAfter('Files changed since you opened this. Here is the new plan.');
        return;
      }
      setReview(null);
      setError(formatError(cause));
      setRefusal(errorCode(cause));
      setBusy(null);
    }
  };

  useEffect(() => {
    const seen = (review?.plan.decisions ?? []).filter((d): d is SameModDecision => d.kind === 'sameMod');
    if (seen.length === 0) return;
    setAsked((current) => [
      ...current,
      ...seen.filter((decision) => !current.some((known) => sameIdentity(known.first, decision.first) && sameIdentity(known.second, decision.second))),
    ]);
  }, [review]);

  const preview = review?.plan ?? null;
  const questions = preview ? openQuestions(preview, choices) : [];
  // Shown: every look-alike question asked so far (answered or not), then the other open ones.
  // Shown: every look-alike question asked so far, then the move-or-adapt and update-or-add
  // questions whether answered or not, so an answer can still change.
  const shownQuestions: PackDecision[] = [
    ...asked,
    ...(preview?.decisions ?? []).filter((d) => d.kind === 'packPinMismatch' || d.kind === 'localArchive'),
  ];
  const groups = useMemo(() => groupChanges(preview?.changes ?? []), [preview]);
  const versionDecisions = (preview?.decisions ?? []).filter((d): d is VersionDecision => d.kind === 'version');
  const fileDecisions = (preview?.decisions ?? []).filter((d): d is FileDecision => d.kind === 'file');
  const pathDecisions = (preview?.decisions ?? []).filter((d): d is PathDecision => d.kind === 'pathCollision');
  const packMods = (preview?.decisions ?? []).filter(
    (d): d is Extract<PackDecision, { kind: 'packMod' }> => d.kind === 'packMod',
  );
  const applyAnyway = preview?.decisions.find(
    (d): d is Extract<PackDecision, { kind: 'applyAnyway' }> => d.kind === 'applyAnyway',
  );
  const problems = (preview?.issues ?? []).filter((issue) => issueSeverity(issue) === 'blocks');
  const warnings = (preview?.issues ?? []).filter((issue) => issueSeverity(issue) === 'warning');
  const notes = (preview?.issues ?? []).filter((issue) => issueSeverity(issue) === 'note');
  const decisionGroups = new Set<ChangeGroupId>([
    ...(versionDecisions.length > 0 ? (['mods'] as const) : []),
    ...fileDecisions.map((d) => groupOf(d.path)),
    ...pathDecisions.map((d) => groupOf(d.path)),
  ]);
  const shownGroups = [
    ...groups,
    ...[...decisionGroups]
      .filter((id) => !groups.some((group) => group.id === id))
      .map((id) => ({ id, label: groupLabel(id), changes: [] as PackChange[] })),
  ];

  const working = busy !== null;
  const applyLabel = (() => {
    if (busy === 'applying') return 'Applying…';
    if (questions.length > 0) return `Answer ${questions.length === 1 ? 'the question' : `${questions.length} questions`} first`;
    const count = preview?.changes.length ?? 0;
    return count === 0 ? 'Apply' : `Apply ${count} change${count === 1 ? '' : 's'}`;
  })();

  return (
    <Dialog open onOpenChange={(open) => { if (!open && busy !== 'applying') onClose(); }}>
      <DialogContent
        className="max-w-3xl max-h-[85vh] flex flex-col p-0 gap-0"
        onEscapeKeyDown={busy === 'applying' ? (event) => event.preventDefault() : undefined}
        onInteractOutside={busy === 'applying' ? (event) => event.preventDefault() : undefined}
      >
        <div className="shrink-0 border-b border-border px-6 pt-6 pb-3 space-y-1" data-testid="pack-review-header">
          <DialogTitle className="text-base font-semibold">{title}</DialogTitle>
          {preview?.packs?.map(({ name, version }, index) => (
            <p className="text-sm" key={index}>{version ? `${name} (${version})` : name}</p>
          ))}
          <DialogDescription className="text-sm text-muted-foreground" data-testid="pack-review-summary">
            {preview ? summaryLine(preview, choices) : busy === 'planning' ? 'Reading the pack…' : 'The review could not be made.'}
            {busy === 'replanning' && <span className="ml-2 text-xs">Updating…</span>}
          </DialogDescription>
        </div>

        <div className="flex-1 min-h-0 overflow-y-auto px-6 py-4 space-y-5" data-testid="pack-review-body">
          {notice && <p className="rounded-md border border-primary/40 bg-primary/10 px-3 py-2 text-sm">{notice}</p>}
          {error && <p className="rounded-md border border-destructive/50 bg-destructive/10 px-3 py-2 text-sm text-destructive">{error}</p>}
          {!preview && busy === null && error && refusal === UNVERIFIED_REFUSAL
            && takesUnverified(request) && !overrides.allowUnverified && (
            <div className="rounded-md border border-amber-500/50 bg-amber-500/10 px-3 py-2 text-sm space-y-2">
              <p>
                Without a hash, Agora cannot check that these files downloaded intact or that they are the
                ones the pack's author published. Use them only if you trust where this pack comes from.
              </p>
              <Button variant="outline" size="sm" onClick={() => override('allowUnverified')}>Use them without a check</Button>
            </div>
          )}
          {!preview && busy === null && error && refusal === HOST_UNDECLARED_REFUSAL
            && takesUnverified(request) && !overrides.allowUnverified && (
            <div className="rounded-md border border-amber-500/50 bg-amber-500/10 px-3 py-2 text-sm space-y-2">
              <p>
                This pack's download comes from a site its source didn't list. Continue only if you trust it.
              </p>
              <Button variant="outline" size="sm" onClick={() => override('allowUnverified')}>Use it anyway</Button>
            </div>
          )}
          {!preview && busy === null && error && refusal === CHANGED_REFUSAL
            && takesAcceptChanged(request) && !overrides.acceptChanged && (
            <div className="rounded-md border border-amber-500/50 bg-amber-500/10 px-3 py-2 text-sm space-y-2">
              <p>
                Agora's curators reviewed an earlier set of files for this pack. You can still add what its
                source serves now, but it is no longer curated content.
              </p>
              <Button variant="outline" size="sm" onClick={() => override('acceptChanged')}>Add it as uncurated content</Button>
            </div>
          )}
          {!preview && busy === null && error && refusal === RUNNING_REFUSAL && !overrides.allowWhileRunning && (
            <div className="rounded-md border border-amber-500/50 bg-amber-500/10 px-3 py-2 text-sm space-y-2">
              <p>
                Changing a running game's files can crash it or damage the world it has open. Closing the
                game first is safer.
              </p>
              <Button variant="outline" size="sm" onClick={() => override('allowWhileRunning')}>Change it while the game runs</Button>
            </div>
          )}
          {!preview && busy === null && error && (
            <Button variant="outline" size="sm" onClick={() => void plan()}>Review again</Button>
          )}
          {busy === 'planning' && !preview && (
            <p className="text-sm text-muted-foreground">
              Agora is reading the pack and comparing it with this instance. A pack from a provider may need to download first.
            </p>
          )}

          {preview && !preview.alreadyInstalled && (
            <>
              {shownQuestions.length > 0 && (
                <Section title="Questions" hint="These have no default. Answer each one before applying.">
                  {shownQuestions.map((decision, index) => (
                    <QuestionRow key={index} decision={decision} choices={choices} overrides={overrides} disabled={working} onAnswer={(next) => void answer(next)} />
                  ))}
                </Section>
              )}

              {shownGroups.map((group) => {
                const groupVersions = group.id === 'mods' ? versionDecisions : [];
                const groupFiles = fileDecisions.filter((d) => groupOf(d.path) === group.id);
                const groupPaths = pathDecisions.filter((d) => groupOf(d.path) === group.id);
                const choiceCount = groupVersions.length + groupFiles.length + groupPaths.length;
                return (
                  <section key={group.id} className="space-y-2" data-testid={`pack-review-group-${group.id}`}>
                    <div className="flex flex-wrap items-center gap-2">
                      <h3 className="text-sm font-semibold">{group.label}</h3>
                      <span className="text-xs text-muted-foreground">
                        {group.changes.length} change{group.changes.length === 1 ? '' : 's'}
                        {choiceCount > 0 && ` · ${choiceCount} to choose`}
                      </span>
                      <div className="ml-auto flex gap-2">
                        {groupVersions.length > 1 && (
                          <>
                            <Button size="sm" variant="outline" disabled={working} onClick={() => void answer(withAllVersions(choices, groupVersions, 'installed'))}>Keep installed for all</Button>
                            <Button size="sm" variant="outline" disabled={working} onClick={() => void answer(withAllVersions(choices, groupVersions, 'incoming'))}>Use the pack's for all</Button>
                          </>
                        )}
                        {groupFiles.length > 1 && (
                          <>
                            <Button size="sm" variant="outline" disabled={working} onClick={() => void answer(withAllFiles(choices, groupFiles, 'installed'))}>Keep mine for all</Button>
                            <Button size="sm" variant="outline" disabled={working} onClick={() => void answer(withAllFiles(choices, groupFiles, 'incoming'))}>Use the pack's for all</Button>
                          </>
                        )}
                      </div>
                    </div>
                    {groupVersions.map((decision) => (
                      <ChoiceRow
                        key={JSON.stringify(decision.identity)}
                        title={identityName(decision.identity)}
                        hint={versionHint(decision)}
                        options={decision.options.map((option) => ({ key: option ?? 'none', label: optionLabel(option, decision, 'version'), chosen: option === decision.selected }))}
                        disabled={working}
                        onChoose={(index) => void answer(withVersion(choices, decision.identity, decision.options[index]))}
                      />
                    ))}
                    {groupFiles.map((decision) => (
                      <ChoiceRow
                        key={decision.path}
                        title={decision.path}
                        hint="You and the pack both changed this file."
                        options={decision.options.map((option) => ({ key: option ?? 'none', label: optionLabel(option, decision, 'file'), chosen: option === decision.selected }))}
                        disabled={working}
                        onChoose={(index) => void answer(withFile(choices, decision.path, decision.options[index]))}
                      />
                    ))}
                    {groupPaths.map((decision) => (
                      <ChoiceRow
                        key={decision.path}
                        title={decision.path}
                        hint="Two mods want this same file. Choose whose it is."
                        options={decision.options.map((option, index) => ({
                          key: option ? `${option.sha256}-${index}` : 'none',
                          label: pathVersionLabel(option),
                          chosen: JSON.stringify(option) === JSON.stringify(decision.selected),
                        }))}
                        disabled={working}
                        onChoose={(index) => void answer(withPath(choices, decision.path, decision.options[index]))}
                      />
                    ))}
                    {group.changes.length > 0 && <ChangeList changes={group.changes} />}
                  </section>
                );
              })}

              {packMods.length > 0 && (
                <Section title="Recommended and optional mods" hint="The pack suggests these. Recommended ones start ticked.">
                  {packMods.map((decision) => (
                    <label key={decision.key} className="flex items-center gap-3 rounded-md border border-border px-3 py-2 text-sm">
                      <input
                        type="checkbox"
                        checked={decision.selected}
                        disabled={working}
                        onChange={(event) => void answer({ ...choices, packMods: { ...(choices.packMods ?? {}), [decision.key]: event.target.checked } })}
                      />
                      <span className="flex-1">{decision.modId}</span>
                      <span className="text-xs text-muted-foreground">{decision.default ? 'Recommended' : 'Optional'}</span>
                    </label>
                  ))}
                </Section>
              )}

              {problems.length > 0 && (
                <section className="space-y-2 rounded-lg border border-destructive/50 bg-destructive/5 p-3" data-testid="pack-review-problems">
                  <h3 className="text-sm font-semibold text-destructive">Problems</h3>
                  <ul className="list-disc space-y-1 pl-5 text-sm">
                    {problems.map((issue, index) => <li key={index}>{issueText(issue)}</li>)}
                  </ul>
                  {applyAnyway && (
                    <label className="flex items-center gap-2 pt-1 text-sm font-medium">
                      <input
                        type="checkbox"
                        checked={applyAnyway.selected}
                        disabled={working}
                        onChange={(event) => void answer({ ...choices, applyAnyway: event.target.checked })}
                      />
                      Apply anyway, I understand the game may not start
                    </label>
                  )}
                </section>
              )}

              {warnings.length > 0 && (
                <section className="space-y-1 rounded-lg border border-amber-500/50 bg-amber-500/5 p-3" data-testid="pack-review-warnings">
                  <h3 className="text-sm font-semibold">Worth checking</h3>
                  <p className="text-xs text-muted-foreground">These do not stop the change, but the game may not like them.</p>
                  <ul className="list-disc space-y-1 pl-5 text-sm">
                    {warnings.map((issue, index) => <li key={index}>{issueText(issue)}</li>)}
                  </ul>
                </section>
              )}

              {(notes.length > 0 || (review?.warnings.length ?? 0) > 0) && (
                <section className="space-y-1" data-testid="pack-review-notes">
                  <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">Good to know</h3>
                  <ul className="list-disc space-y-1 pl-5 text-xs text-muted-foreground">
                    {notes.map((issue, index) => <li key={`issue-${index}`}>{issueText(issue)}</li>)}
                    {(review?.warnings ?? []).map((warning, index) => <li key={`warning-${index}`}>{warning}</li>)}
                  </ul>
                </section>
              )}
            </>
          )}
        </div>

        <div className="shrink-0 border-t border-border px-6 py-3 flex flex-wrap items-center gap-3" data-testid="pack-review-footer">
          {preview && !preview.alreadyInstalled && (
            <label
              className="flex items-center gap-2 text-sm"
              title={migrating ? 'Moving the instance to another version always takes a snapshot first.' : 'An undo point you can restore from Snapshots.'}
            >
              <input
                type="checkbox"
                checked={migrating || snapshot}
                disabled={migrating || busy === 'applying'}
                onChange={(event) => setSnapshotAnswer(event.target.checked)}
              />
              Take a snapshot first
            </label>
          )}
          <div className="ml-auto flex gap-2">
            <Button variant="outline" onClick={onClose} disabled={busy === 'applying'}>
              {preview?.alreadyInstalled ? 'Close' : 'Cancel'}
            </Button>
            {!preview?.alreadyInstalled && (
              <Button
                onClick={() => void apply()}
                disabled={!preview || !preview.applicable || working || questions.length > 0}
                data-testid="pack-review-apply"
              >
                {applyLabel}
              </Button>
            )}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}

function versionHint(decision: VersionDecision): string {
  switch (decision.reason) {
    case 'different_versions': return 'Your version and the pack’s differ.';
    case 'removed_vs_modified': return 'You removed it, and the pack changed it.';
    case 'modified_vs_removed': return 'You changed it, and the pack drops it.';
    case 'override_unavailable': return 'The version you chose before is not in this pack.';
  }
}

function Section({ title, hint, children }: { title: string; hint?: string; children: ReactNode }) {
  return (
    <section className="space-y-2">
      <div>
        <h3 className="text-sm font-semibold">{title}</h3>
        {hint && <p className="text-xs text-muted-foreground">{hint}</p>}
      </div>
      {children}
    </section>
  );
}

interface RowOption {
  key: string;
  label: string;
  chosen: boolean;
}

function ChoiceRow({ title, hint, options, disabled, onChoose }: {
  title: string;
  hint: string;
  options: RowOption[];
  disabled: boolean;
  onChoose: (index: number) => void;
}) {
  return (
    <div className="rounded-md border border-border px-3 py-2">
      <p className="text-sm font-medium break-all">{title}</p>
      <p className="text-xs text-muted-foreground">{hint}</p>
      <div className="mt-2 flex flex-wrap gap-2" role="radiogroup" aria-label={title}>
        {options.map((option, index) => (
          <button
            key={option.key}
            type="button"
            role="radio"
            aria-checked={option.chosen}
            disabled={disabled}
            onClick={() => { if (!option.chosen) onChoose(index); }}
            className={cn(
              'rounded-md border px-2.5 py-1 text-xs disabled:opacity-50',
              option.chosen ? 'border-primary bg-primary text-primary-foreground' : 'border-input hover:bg-accent',
            )}
          >
            {option.label}
          </button>
        ))}
      </div>
    </div>
  );
}

/** The group's changes, collapsed to one line until opened (owner, 2026-12-03). */
function ChangeList({ changes }: { changes: PackChange[] }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="rounded-md border border-border">
      <button
        type="button"
        onClick={() => setOpen((value) => !value)}
        aria-expanded={open}
        className="flex w-full items-center gap-2 px-3 py-2 text-left text-xs text-muted-foreground hover:bg-accent"
      >
        <ChevronRight className={cn('size-3.5 transition-transform', open && 'rotate-90')} />
        {open ? 'Hide' : 'Show'} {changes.length === 1 ? 'the change' : `all ${changes.length} changes`}
      </button>
      {open && (
        <ul className="border-t border-border px-3 py-2 space-y-1">
          {changes.map((change) => (
            <li key={change.path} className="flex items-center gap-2 text-xs">
              <ChangeBadge change={change.change} />
              <span className="break-all" title={change.path}>{fileName(change.path)}</span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function ChangeBadge({ change }: { change: PackChange['change'] }) {
  const style = {
    added: 'border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300',
    updated: 'border-sky-500/40 bg-sky-500/10 text-sky-700 dark:text-sky-300',
    removed: 'border-rose-500/40 bg-rose-500/10 text-rose-700 dark:text-rose-300',
  }[change];
  const label = { added: 'Adds', updated: 'Updates', removed: 'Removes' }[change];
  return <span className={cn('w-16 shrink-0 rounded-full border px-2 py-0.5 text-center text-[10px] font-semibold uppercase', style)}>{label}</span>;
}

function QuestionRow({ decision, choices, overrides, disabled, onAnswer }: {
  decision: PackDecision;
  choices: PackChoices;
  /** The refusals the player has overridden; a running game rules out a migration. */
  overrides: PackOverrides;
  disabled: boolean;
  onAnswer: (next: PackChoices) => void;
}) {
  switch (decision.kind) {
    case 'sameMod': {
      const current = sameModAnswer(choices, decision.first, decision.second);
      return (
        <ChoiceRow
          title={`Are ${identityName(decision.first)} and ${identityName(decision.second)} the same mod?`}
          hint={`Both say they are "${decision.primaryId}". If they are the same mod, only one is kept.`}
          options={[
            { key: 'same', label: 'Same mod', chosen: current === true },
            { key: 'different', label: 'Different mods', chosen: current === false },
          ]}
          disabled={disabled}
          onChoose={(index) => onAnswer(withSameMod(choices, decision.first, decision.second, index === 0))}
        />
      );
    }
    case 'localArchive':
      return (
        <ChoiceRow
          title="Is this a newer version of a pack already here?"
          hint="If it is, the pack is updated in place and keeps your choices for it."
          options={[
            ...decision.members.map((member) => ({
              key: member.memberId,
              label: `Yes, it updates ${member.name}`,
              chosen: typeof decision.selected === 'object' && decision.selected?.update_member === member.memberId,
            })),
            { key: 'new', label: 'No, add it as another pack', chosen: decision.selected === 'new_member' },
          ]}
          disabled={disabled}
          onChoose={(index) => onAnswer({
            ...choices,
            localArchive: index < decision.members.length ? { update_member: decision.members[index].memberId } : 'new_member',
          })}
        />
      );
    case 'packPinMismatch': {
      const target = pinsText(decision.members[0]?.pins ?? { minecraft: null, loader: null, loader_version: null }) ?? 'the pack’s version';
      const here = pinsText(decision.instance) ?? 'this instance’s version';
      // A migration never runs while the game is open (`pack_service.rs`: apply refuses it), so
      // once the player chose to change the files of a running game, moving is not possible.
      // Move cannot already be chosen here: the override only comes from a refused plan, and a
      // refused plan has no answers yet.
      const moveBlocked = overrides.allowWhileRunning;
      const options = decision.options.map((value: PinMismatch) => value === 'migrate'
        ? {
            value,
            label: `Move this instance to ${target}`,
            description: moveBlocked
              ? 'Close the game to move this instance; then review again.'
              : 'Your other packs and mods are checked for the new version first. A snapshot is always taken.',
            disabled: moveBlocked,
          }
        : { value, label: `Adapt the pack to ${here}`, description: 'Each of the pack’s mods is matched to your version. Some may have no match and are left out.' });
      return (
        <div className="space-y-2 rounded-md border border-border px-3 py-2">
          <p className="text-sm font-medium">
            {decision.members.map((member) => member.name).join(', ')} {decision.members.length === 1 ? 'was' : 'were'} made for {target}.
          </p>
          <ChoiceCards
            label="How to take a pack made for another version"
            options={options}
            value={(decision.selected ?? '') as PinMismatch}
            onChange={(value) => onAnswer({ ...choices, pinMismatch: value })}
            disabled={disabled}
          />
          {decision.migrateUnavailable && <p className="text-xs text-muted-foreground">Moving is not offered: {decision.migrateUnavailable}</p>}
        </div>
      );
    }
    default:
      return null;
  }
}
