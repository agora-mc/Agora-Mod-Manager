/**
 * One catalog entry's own page, for a game other than Minecraft: a variant of Minecraft's mod page
 * (`pages/ModDetail.tsx`) with the same back button, hero, Community votes, tab bar and sections,
 * and the parts this game's catalog has: where the file comes from, the stores and game versions
 * it works with, the frameworks it needs (each linking to its own page when the catalog has it),
 * the curators' note, and "What Install will do" for the chosen instance.
 *
 * Install is the Browse card's (`useCatalogInstall`), so the framework, changed-file and
 * compatibility answers behave the same on both.
 */

import { useEffect, useMemo, useState } from 'react';
import { ExternalLink } from 'lucide-react';
import { BrowseIcon } from '@/components/browse/BrowseIcon';
import '@/components/browse/browse-cards.css';
import { VoteArrows } from '@/components/governance/VoteBox';
import { useItemVote } from '@/components/governance/useItemVote';
import { formatError, getAuthStatus, openExternalUrl } from '@/lib/tauri';
import { listCatalogEntries, type CatalogEntry, type CatalogListing } from './api';
import { categoryLabel, frameworkEntry } from './browseControls';
import { bylineText, fitsText, getLabel, requirementText, requirementsOf } from './catalogText';
import { EntryOutcome } from './CatalogResult';
import { initialInstallTarget, rememberInstallTarget } from './installTarget';
import { InstallPlanBox } from './InstallPlanBox';
import { ManualDownloadDialog, pageHost } from './ManualDownloadDialog';
import { useCatalogInstall } from './useCatalogInstall';

type ListState =
  | { status: 'loading' }
  | { status: 'error'; message: string }
  | { status: 'loaded'; listing: CatalogListing };

interface GameModPageProps {
  gameId: string;
  gameName: string;
  entryId: string;
  /** Back to the game's Browse. */
  onBack: () => void;
  /** Open another entry's page (a framework it needs). */
  onOpenEntry: (entryId: string) => void;
  /** Open this game's My Instances, to make the first instance. */
  onOpenInstances?: () => void;
}

function BackButton({ onBack }: { onBack: () => void }) {
  return (
    <button
      type="button"
      onClick={onBack}
      className="rounded-lg border border-border bg-card px-3 py-1.5 text-sm font-medium hover:bg-accent"
    >
      ← Back
    </button>
  );
}

function sourceChip(entry: CatalogEntry): string {
  if (entry.downloadStrategy === 'github_release') return 'GitHub';
  if (entry.downloadStrategy === 'manual_link') return entry.pageUrl ? pageHost(entry.pageUrl) : 'Manual download';
  return 'Direct download';
}

function formatDate(value: string): string {
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : date.toLocaleDateString(undefined, { year: 'numeric', month: 'long', day: 'numeric' });
}

export function GameModPage({ gameId, gameName, entryId, onBack, onOpenEntry, onOpenInstances }: GameModPageProps) {
  const [list, setList] = useState<ListState>({ status: 'loading' });
  const [instanceId, setInstanceIdState] = useState('');
  const [tab, setTab] = useState<'about' | 'agora'>('about');
  const [manualOpen, setManualOpen] = useState(false);
  // Plans "What Install will do" again after an install, so it can say "already installed".
  const [planRefresh, setPlanRefresh] = useState(0);
  const installer = useCatalogInstall({ gameId, instanceId, installAnyway: false });

  const load = () => {
    setList({ status: 'loading' });
    listCatalogEntries(gameId)
      .then((listing) => {
        setList({ status: 'loaded', listing });
        setInstanceIdState((current) => current || initialInstallTarget(gameId, listing.instances));
      })
      .catch((error: unknown) => setList({ status: 'error', message: formatError(error) }));
  };
  useEffect(() => {
    load();
    // Loaded again only when the game changes; Retry calls load().
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [gameId]);

  useEffect(() => {
    setTab('about');
    setManualOpen(false);
  }, [entryId]);

  const entries = useMemo(() => (list.status === 'loaded' ? list.listing.entries : []), [list]);
  const instances = list.status === 'loaded' ? list.listing.instances : [];
  const entry = entries.find((each) => each.id === entryId) ?? null;
  const instanceName = instances.find((instance) => instance.instanceId === instanceId)?.name ?? '';

  const setInstanceId = (next: string) => {
    setInstanceIdState(next);
    rememberInstallTarget(gameId, next);
  };

  if (list.status === 'loading') {
    return (
      <div className="space-y-6">
        <BackButton onBack={onBack} />
        <div role="status" className="rounded-xl border border-dashed border-border bg-card p-6 text-center text-muted-foreground">
          Loading…
        </div>
      </div>
    );
  }
  if (list.status === 'error') {
    return (
      <div className="space-y-6">
        <BackButton onBack={onBack} />
        <div role="alert" className="rounded-lg border border-destructive bg-destructive/10 p-3 text-sm text-destructive">
          <p>Agora could not load the mods for {gameName}: {list.message}</p>
          <button
            type="button"
            onClick={load}
            className="mt-2 rounded-lg bg-primary px-3 py-1 text-xs font-medium text-primary-foreground hover:bg-primary/90"
          >
            Retry
          </button>
        </div>
      </div>
    );
  }
  if (!entry) {
    return (
      <div className="space-y-6">
        <BackButton onBack={onBack} />
        <div className="rounded-xl border border-dashed border-border bg-card p-6 text-center" data-testid="game-mod-missing">
          <p className="font-medium">This mod isn&apos;t in the {gameName} catalog anymore.</p>
          <p className="mt-1 text-sm text-muted-foreground">It may have been removed in a catalog update. Browse has everything that&apos;s there now.</p>
        </div>
      </div>
    );
  }

  return (
    <ModPageBody
      key={entry.id}
      gameId={gameId}
      gameName={gameName}
      entry={entry}
      entries={entries}
      instances={instances}
      instanceId={instanceId}
      instanceName={instanceName}
      onInstanceChange={setInstanceId}
      installer={installer}
      tab={tab}
      onTabChange={setTab}
      manualOpen={manualOpen}
      onManualOpenChange={setManualOpen}
      planRefresh={planRefresh}
      onInstalled={() => setPlanRefresh((value) => value + 1)}
      onBack={onBack}
      onOpenEntry={onOpenEntry}
      onOpenInstances={onOpenInstances}
    />
  );
}

interface ModPageBodyProps {
  gameId: string;
  gameName: string;
  entry: CatalogEntry;
  entries: readonly CatalogEntry[];
  instances: CatalogListing['instances'];
  instanceId: string;
  instanceName: string;
  onInstanceChange: (instanceId: string) => void;
  installer: ReturnType<typeof useCatalogInstall>;
  tab: 'about' | 'agora';
  onTabChange: (tab: 'about' | 'agora') => void;
  manualOpen: boolean;
  onManualOpenChange: (open: boolean) => void;
  planRefresh: number;
  onInstalled: () => void;
  onBack: () => void;
  onOpenEntry: (entryId: string) => void;
  onOpenInstances?: () => void;
}

function ModPageBody({
  gameId,
  gameName,
  entry,
  entries,
  instances,
  instanceId,
  instanceName,
  onInstanceChange,
  installer,
  tab,
  onTabChange,
  manualOpen,
  onManualOpenChange,
  planRefresh,
  onInstalled,
  onBack,
  onOpenEntry,
  onOpenInstances,
}: ModPageBodyProps) {
  const result = installer.resultFor(entry.id);
  const busy = result?.status === 'busy';
  const installing = busy && !result.dryRun;
  const fits = fitsText(entry);
  const needs = requirementsOf(entry);
  const baseCategories = (entry.categories ?? []).filter((category) => !category.community);
  const communityCategories = (entry.categories ?? []).filter((category) => category.community);

  // Settled installs plan the box again, so it says what the instance has now.
  useEffect(() => {
    if (result?.status === 'done' && result.reply.state !== 'dry_run') onInstalled();
    // Only when an install finishes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [result]);

  return (
    <div className="space-y-6" data-testid="game-mod-page">
      <BackButton onBack={onBack} />

      {entry.isImmune && (
        <div className="rounded-lg border border-sky-600/50 bg-sky-500/10 px-4 py-3 text-sm text-sky-800 dark:text-sky-200">
          <div className="flex items-center gap-2 font-semibold">
            <span aria-hidden>🛡️</span>
            <span>Immunity Shield Active</span>
          </div>
          <p className="mt-1 text-xs opacity-90">The Agora team protects this mod in the catalog, so it doesn&apos;t take votes.</p>
        </div>
      )}

      {/* Flex column: `order` puts the community votes above the install controls on screen,
          while the DOM (so Tab order) reaches the install controls first, as on Minecraft's page. */}
      <section className="flex flex-col rounded-xl border border-border bg-card p-6">
        <div className="flex items-start gap-4">
          <BrowseIcon iconUrl={null} name={entry.name} className="h-16 w-16 shrink-0 text-2xl" />
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-2">
              <h2 className="text-2xl font-bold wrap-break-word">{entry.name}</h2>
              <span className="rounded-full border border-amber-500 bg-amber-50 px-2 py-0.5 text-xs font-semibold uppercase tracking-wide text-amber-800 dark:border-amber-600 dark:bg-amber-900/30 dark:text-amber-300">
                Agora Curated
              </span>
              <span className="rounded-full border border-border px-2 py-0.5 text-xs text-muted-foreground">{sourceChip(entry)}</span>
            </div>
            {entry.description && <p className="mt-2 text-sm text-foreground">{entry.description}</p>}
            {entry.dateAdded && <p className="mt-1 text-xs text-muted-foreground">Added {formatDate(entry.dateAdded)}</p>}
            <p className="mt-2 flex flex-wrap gap-x-3 gap-y-1 text-xs text-muted-foreground">
              <span>{bylineText(entry)}</span>
              {entry.pageUrl && (
                <button
                  type="button"
                  // target="_blank" is inert in the Tauri webview.
                  onClick={() => void openExternalUrl(entry.pageUrl!)}
                  className="inline-flex items-center gap-1 text-primary hover:underline"
                >
                  View source <ExternalLink aria-hidden size={12} />
                </button>
              )}
            </p>
          </div>
        </div>

        <div className="order-2 mt-5 space-y-3" data-testid="game-mod-install">
          {instances.length === 0 ? (
            <div className="flex flex-wrap items-center gap-3 text-sm">
              <p className="text-muted-foreground">You have no {gameName} instance to install into yet.</p>
              {onOpenInstances && (
                <button
                  type="button"
                  onClick={onOpenInstances}
                  className="rounded-lg border border-input bg-background px-4 py-2 text-sm font-medium hover:bg-accent"
                >
                  Go to My Instances
                </button>
              )}
            </div>
          ) : (
            <div className="flex flex-wrap items-end gap-2">
              <label className="min-w-[14rem] flex-1">
                <span className="mb-1 block text-xs font-medium">Install into</span>
                <select
                  value={instanceId}
                  onChange={(event) => onInstanceChange(event.target.value)}
                  className="w-full rounded-lg border border-border bg-background px-3 py-2 text-sm"
                >
                  {instances.map((instance) => (
                    <option key={instance.instanceId} value={instance.instanceId}>{instance.name}</option>
                  ))}
                </select>
              </label>
              {entry.downloadStrategy === 'manual_link' ? (
                <button
                  type="button"
                  onClick={() => onManualOpenChange(true)}
                  disabled={!instanceId || !entry.pageUrl}
                  className="rounded-lg bg-primary px-4 py-2 text-sm font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
                >
                  {getLabel(entry)}
                </button>
              ) : (
                <button
                  type="button"
                  onClick={() => void installer.act(entry, false)}
                  disabled={!instanceId || busy}
                  className="rounded-lg bg-primary px-4 py-2 text-sm font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
                >
                  {installing ? 'Installing…' : 'Install'}
                </button>
              )}
            </div>
          )}
          <EntryOutcome
            result={result?.status === 'done' && result.reply.state === 'dry_run' && result.reply.unmetFrameworks.length === 0 ? undefined : result}
            onInstallAnyway={() => void installer.installAnyway(entry)}
            onInstallWithoutFrameworks={() => void installer.installWithoutFrameworks(entry)}
            onDismiss={() => installer.dismiss(entry)}
            onOpenEntry={onOpenEntry}
          />
        </div>

        <CommunityVotes entry={entry} />
      </section>

      <InstallPlanBox
        gameId={gameId}
        entry={entry}
        entries={entries}
        instanceId={instanceId}
        instanceName={instanceName}
        refresh={planRefresh}
        onOpenEntry={onOpenEntry}
      />

      <div className="agora-tabbar">
        {([
          { key: 'about' as const, label: 'About' },
          { key: 'agora' as const, label: 'Agora' },
        ]).map((each) => (
          <button
            key={each.key}
            type="button"
            onClick={() => onTabChange(each.key)}
            data-active={tab === each.key}
            className={`agora-tab text-sm ${each.key === 'agora' && tab !== each.key ? 'text-amber-700 dark:text-amber-400' : ''}`}
          >
            {each.label}
          </button>
        ))}
      </div>

      {tab === 'about' && (
        <section className="space-y-5 rounded-xl border border-border bg-card p-4" data-testid="game-mod-about">
          <div>
            <h3 className="mb-2 text-sm font-semibold">About</h3>
            <p className="text-sm text-foreground">{entry.description ?? 'No description yet.'}</p>
          </div>
          {(entry.categories ?? []).length > 0 && (
            <div>
              <h3 className="mb-2 text-sm font-semibold">Categories</h3>
              <div className="browse-category-list">
                {(entry.categories ?? []).map((category) => <span key={category.id}>{categoryLabel(category.id)}</span>)}
              </div>
            </div>
          )}
          <div>
            <h3 className="mb-2 text-sm font-semibold">Works with</h3>
            {fits.length > 0 ? (
              <div className="flex flex-wrap gap-1.5">
                {fits.map((fit) => (
                  <span key={fit} className="rounded-full border border-border px-2 py-0.5 text-xs text-muted-foreground">{fit}</span>
                ))}
              </div>
            ) : (
              <p className="text-sm text-muted-foreground">The catalog doesn&apos;t say which game versions it works with.</p>
            )}
          </div>
          <div data-testid="game-mod-needs">
            <h3 className="mb-2 text-sm font-semibold">Needs</h3>
            {needs.length > 0 ? (
              <ul className="space-y-1 text-sm">
                {needs.map((requirement) => {
                  const provider = frameworkEntry(entries, requirement, entry.id);
                  return (
                    <li key={`${requirement.framework}-${requirement.minVersion ?? ''}`}>
                      {provider ? (
                        <button type="button" onClick={() => onOpenEntry(provider.id)} className="font-medium text-primary hover:underline">
                          {requirementText(requirement)}
                        </button>
                      ) : (
                        <span>{requirementText(requirement)}</span>
                      )}
                      {provider && provider.name !== requirement.name && (
                        <span className="text-muted-foreground"> (in the catalog as {provider.name})</span>
                      )}
                    </li>
                  );
                })}
              </ul>
            ) : (
              <p className="text-sm text-muted-foreground">Nothing else: it works on its own.</p>
            )}
          </div>
        </section>
      )}

      {tab === 'agora' && (
        <section className="space-y-5 rounded-xl border border-amber-200/50 bg-card p-4 dark:border-amber-800/30" data-testid="game-mod-agora">
          <div>
            <h3 className="mb-2 flex items-center gap-2 text-sm font-semibold">
              <span className="rounded-full bg-amber-500 px-2 py-0.5 text-[10px] font-bold uppercase tracking-wide text-white">
                Agora Curated
              </span>
              <span className="text-xs text-muted-foreground">net score: {entry.netScore ?? 0}</span>
            </h3>
            {entry.curatorNote ? (
              <p className="whitespace-pre-wrap rounded-lg border border-amber-200/50 bg-amber-50/50 p-3 text-sm text-foreground dark:border-amber-800/30 dark:bg-amber-900/10">
                {entry.curatorNote}
              </p>
            ) : (
              <p className="text-sm text-muted-foreground">The curators left no note for this mod.</p>
            )}
          </div>
          {baseCategories.length > 0 && (
            <div>
              <h3 className="mb-2 text-sm font-semibold">The Agora team&apos;s categories</h3>
              <div className="flex flex-wrap gap-1.5">
                {baseCategories.map((category) => (
                  <span key={category.id} className="rounded-full border border-amber-300/50 px-2 py-0.5 text-xs text-muted-foreground dark:border-amber-700/50">
                    {categoryLabel(category.id)}
                  </span>
                ))}
              </div>
            </div>
          )}
          {communityCategories.length > 0 && (
            <div>
              <h3 className="mb-2 text-sm font-semibold">Suggested by the community</h3>
              <div className="flex flex-wrap gap-1.5">
                {communityCategories.map((category) => (
                  <span key={category.id} className="rounded-full border border-border px-2 py-0.5 text-xs text-muted-foreground">
                    {categoryLabel(category.id)}
                  </span>
                ))}
              </div>
            </div>
          )}
        </section>
      )}

      {manualOpen && (
        <ManualDownloadDialog
          entry={entry}
          open
          onOpenChange={(open) => {
            if (!open) onManualOpenChange(false);
          }}
          gameId={gameId}
          instanceId={instanceId}
          installAnyway={false}
          onInstalled={onInstalled}
        />
      )}
    </div>
  );
}

/**
 * The Community area of Minecraft's mod page, for this entry: the vote box with its status line.
 * The vote is read from GitHub once, when the page opens and you are signed in (the Browse cards
 * read it only on a press), and shared with the cards for the session.
 */
function CommunityVotes({ entry }: { entry: CatalogEntry }) {
  const [authed, setAuthed] = useState<boolean | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const subject = {
    itemId: entry.id,
    name: entry.name,
    upvotes: entry.upvotes ?? 0,
    downvotes: entry.downvotes ?? 0,
    immune: entry.isImmune ?? false,
    voteIssueNumber: entry.voteIssueNumber ?? null,
  };
  const controls = useItemVote(subject);
  const { load } = controls;
  const votable = !subject.immune && subject.voteIssueNumber !== null;

  useEffect(() => {
    let cancelled = false;
    setLoadError(null);
    void (async () => {
      const signedIn = await getAuthStatus().catch(() => false);
      if (cancelled) return;
      setAuthed(signedIn);
      if (signedIn && votable) {
        const error = await load();
        if (!cancelled) setLoadError(error);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [entry.id, votable, load]);

  const { vote, pending } = controls;
  return (
    <div className="order-1 mt-5 border-t border-border pt-4" data-testid="game-mod-community">
      <p className="mb-2 text-xs font-semibold uppercase tracking-wide text-muted-foreground">Community</p>
      {votable ? (
        <div className="space-y-1.5">
          <div className="flex flex-wrap items-center gap-x-6 gap-y-2 text-xs">
            <VoteArrows subject={subject} controls={controls} size="full" disabled={authed !== true || !vote} />
            <span className="text-muted-foreground">Net score {entry.netScore ?? 0}</span>
          </div>
          <p className="text-[11px] text-muted-foreground" role="status">
            {pending
              ? 'Updating your public GitHub vote…'
              : authed === false
                ? 'Sign in with GitHub in Settings to vote.'
                : loadError
                  ? `Your vote couldn’t be loaded: ${loadError}`
                  : vote?.conflicted
                    ? 'Conflicting reactions detected. Choose one direction to resolve them.'
                    : vote?.vote
                      ? `Your ${vote.vote} is recorded. Published scores update after the next catalog build.`
                      : 'Votes are public GitHub reactions. Published scores update after the next catalog build.'}
          </p>
        </div>
      ) : (
        <div className="space-y-1">
          <p className="text-xs text-muted-foreground">
            {subject.upvotes} up · {subject.downvotes} down · net score {entry.netScore ?? 0}
          </p>
          <p className="text-xs text-muted-foreground">
            {subject.immune
              ? 'The Agora team protects this mod, so it doesn’t take votes.'
              : 'Voting opens once this mod has a catalog vote thread.'}
          </p>
        </div>
      )}
    </div>
  );
}
