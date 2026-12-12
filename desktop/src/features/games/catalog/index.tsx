/**
 * Browse for a game other than Minecraft: Minecraft's Browse page (`pages/Browse.tsx`) with this
 * game's catalog in its results list. The same header, the same "for an instance" card, the same
 * search, sort and category chips, the same result cards (`components/browse/browse-cards.css`)
 * with the same vote box, and the same selection bar for installing several at once.
 *
 * The results are the game's curated catalog, loaded whole, so sorting and filtering happen here
 * (`browseControls.ts`). A game has no content sources (providers) yet, so a game with no catalog
 * entries says so and points to Settings, where plugins that add sources are installed.
 *
 * Install fetches, checks, stores and places an entry in the chosen instance (`useCatalogInstall`,
 * shared with the mod page); an archive with an installer opens the FOMOD wizard. An entry on a
 * page Agora does not download from opens the "download it yourself" dialog. View Details (or the
 * card's title) opens the entry's own page, which also says what Install will do.
 */

import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type MouseEvent } from 'react';
import { Boxes, Check, Compass, Download, ExternalLink, Library as LibraryGlyph, Puzzle } from 'lucide-react';
import { EmptyState, PageHero, PageHeroAction } from '@/components/instance-kit';
import { BrowseIcon } from '@/components/browse/BrowseIcon';
import { CuratedBadge } from '@/components/browse/BrowseContextLabels';
import { CategoryChips } from '@/components/browse/CategoryChips';
import { VoteBox } from '@/components/governance/VoteBox';
import '@/components/browse/browse-cards.css';
import { Switch } from '@/components/ui/switch';
import { formatError, openExternalUrl } from '@/lib/tauri';
import { openSettingsSection } from '@/lib/settingsSection';
import { listCatalogEntries, type CatalogEntry, type CatalogListing } from './api';
import {
  CATALOG_SORTS,
  categoryChips,
  categoryLabel,
  fitsInstance,
  inCategory,
  loadSort,
  matchesQuery,
  saveSort,
  sortEntries,
  type CatalogSort,
} from './browseControls';
import { bylineText, fitsText, getLabel, requirementText, requirementsOf } from './catalogText';
import { EntryOutcome } from './CatalogResult';
import { initialInstallTarget, rememberInstallTarget, useInstanceRuntimes } from './installTarget';
import { ManualDownloadDialog } from './ManualDownloadDialog';
import { useBulkInstallQueue } from './useBulkInstallQueue';
import { useCatalogInstall, type EntryState } from './useCatalogInstall';

/**
 * The "Allow changed files" switch. What it does (agora-core `catalog_install`, `InstallRequest`):
 * accept a file whose SHA-256 differs from the curator's pin for that release file, or from the
 * hash it had when this release was installed before. It never accepts a file that differs from
 * the hash its source published (GitHub's digest, or a direct download's manifest hash), and it
 * does not touch the required-framework check.
 */
export const ALLOW_CHANGED_FILES_COPY = {
  label: 'Allow changed files',
  description:
    'Use the file even if it has changed since the Agora team checked it, or since you last installed it. '
    + 'Agora still stops if the download doesn’t match the checksum its source published, because that means it was damaged or changed.',
} as const;

type ListState =
  | { status: 'loading' }
  | { status: 'error'; message: string }
  | { status: 'loaded'; listing: CatalogListing };

/** Scroll to a card and put focus on it: the link from a mod to the framework it needs. */
interface RevealedEntry {
  id: string;
  /** Changes with every request, so asking for the same card twice scrolls to it again. */
  request: number;
}

interface GameBrowsePageProps {
  gameId: string;
  /** The game's short name ("Skyrim SE"). */
  gameName: string;
  /** Open this game's Library (the hero's "Your Library"). */
  onOpenLibrary?: () => void;
  /** Open this game's My Instances, to make the first instance. */
  onOpenInstances?: () => void;
  /** Open an entry's own page (View Details, or the card's title). */
  onOpenEntry?: (entryId: string) => void;
}

export function GameBrowsePage({ gameId, gameName, onOpenLibrary, onOpenInstances, onOpenEntry }: GameBrowsePageProps) {
  const [list, setList] = useState<ListState>({ status: 'loading' });
  const [instanceId, setInstanceIdState] = useState('');
  const [installAnyway, setInstallAnyway] = useState(false);
  const [revealed, setRevealed] = useState<RevealedEntry | null>(null);
  const [query, setQuery] = useState('');
  const [sort, setSort] = useState<CatalogSort>(() => loadSort(gameId));
  const [category, setCategory] = useState<string | null>(null);
  const [fitsOnly, setFitsOnly] = useState(false);
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set());
  // The manual_link entry whose "download it yourself" dialog was opened from its card.
  const [manualEntry, setManualEntry] = useState<CatalogEntry | null>(null);
  const runtimes = useInstanceRuntimes(gameId);
  const installer = useCatalogInstall({ gameId, instanceId, installAnyway });
  const queue = useBulkInstallQueue((entry) => installer.act(entry, false));
  // Only the newest list request may answer: a slow reply for the previous game must not land.
  const latest = useRef(0);

  const setInstanceId = (next: string) => {
    setInstanceIdState(next);
    rememberInstallTarget(gameId, next);
  };

  const load = () => {
    const request = ++latest.current;
    setList({ status: 'loading' });
    listCatalogEntries(gameId)
      .then((listing) => {
        if (request !== latest.current) return;
        setList({ status: 'loaded', listing });
        setInstanceIdState((current) => current || initialInstallTarget(gameId, listing.instances));
      })
      .catch((error: unknown) => {
        if (request === latest.current) setList({ status: 'error', message: formatError(error) });
      });
  };

  useEffect(() => {
    // The selection belongs to the game: a game switch must not keep the previous game's instance.
    setInstanceIdState('');
    installer.reset();
    setManualEntry(null);
    setSelected(new Set());
    setCategory(null);
    setSort(loadSort(gameId));
    load();
    // Loaded again only when the game changes; "Retry" calls load().
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [gameId]);

  const reveal = (id: string) => {
    setQuery('');
    setCategory(null);
    setFitsOnly(false);
    setRevealed((current) => ({ id, request: (current?.request ?? 0) + 1 }));
  };

  const changeSort = (next: CatalogSort) => {
    setSort(next);
    saveSort(gameId, next);
  };

  const toggleSelected = (entryId: string) =>
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(entryId)) next.delete(entryId);
      else next.add(entryId);
      return next;
    });

  const entries = useMemo(() => (list.status === 'loaded' ? list.listing.entries : []), [list]);
  const instances = list.status === 'loaded' ? list.listing.instances : [];
  const instanceName = instances.find((instance) => instance.instanceId === instanceId)?.name ?? '';
  const runtime = runtimes.status === 'loaded' ? runtimes.runtimes.get(instanceId) : undefined;
  const runtimeKnown = Boolean(runtime?.store && runtime?.version);
  const chips = useMemo(() => categoryChips(entries), [entries]);
  const shown = useMemo(
    () => sortEntries(
      entries.filter((entry) =>
        matchesQuery(entry, query)
        && inCategory(entry, category)
        && (!fitsOnly || (runtime !== undefined && fitsInstance(entry, runtime)))),
      sort,
    ),
    [entries, query, category, fitsOnly, runtime, sort],
  );
  const filtered = query !== '' || category !== null || fitsOnly;
  const onlySearch = query !== '' && category === null && !fitsOnly;
  // In the order the list shows them, so they install top to bottom.
  const selectedEntries = sortEntries(entries.filter((entry) => selected.has(entry.id)), sort);
  const openPlugins = () => openSettingsSection({ tab: 'services', page: 'plugins' });

  const clearFilters = () => {
    setQuery('');
    setCategory(null);
    setFitsOnly(false);
  };

  const installSelected = () => {
    if (queue.start(selectedEntries)) setSelected(new Set());
  };

  // The dialog open now: the next one of a bulk run, or the one a card's "Get from" opened.
  const dialogEntry = queue.manual ?? manualEntry;

  return (
    <div className="space-y-6" data-testid="game-browse-page">
      <PageHero
        icon={Compass}
        title="Browse"
        description="Mods the Agora team have personally reviewed and selected for the catalog."
        actions={onOpenLibrary && (
          <PageHeroAction icon={LibraryGlyph} onClick={onOpenLibrary} testId="open-library">
            Your Library
          </PageHeroAction>
        )}
      />

      {list.status === 'loaded' && entries.length > 0 && (
        <section className="rounded-xl border border-border bg-card p-4" data-testid="catalog-target">
          {instances.length === 0 ? (
            <div className="flex flex-wrap items-center justify-between gap-3" data-testid="catalog-no-instance">
              <div>
                <p className="text-sm font-semibold">Install into</p>
                <p className="mt-1 text-xs text-muted-foreground">
                  Mods are installed into an instance, and you have no {gameName} instance yet. Create an instance first.
                </p>
              </div>
              {onOpenInstances && (
                <PageHeroAction icon={Boxes} onClick={onOpenInstances}>
                  Go to My Instances
                </PageHeroAction>
              )}
            </div>
          ) : (
            <>
              <label className="block text-sm font-semibold" htmlFor="catalog-install-into">
                Install into
              </label>
              <p className="mt-1 text-xs text-muted-foreground">
                Install uses this instance. Agora checks that each mod fits its game version first.
              </p>
              <select
                id="catalog-install-into"
                value={instanceId}
                onChange={(event) => setInstanceId(event.target.value)}
                className="mt-3 w-full rounded-lg border border-input bg-background px-3 py-2 text-sm"
              >
                {instances.map((instance) => (
                  <option key={instance.instanceId} value={instance.instanceId}>
                    {instance.name}
                  </option>
                ))}
              </select>
              <div className="mt-4 flex items-start gap-3 border-t border-border pt-4">
                <Switch
                  id="catalog-install-anyway"
                  aria-describedby="catalog-install-anyway-help"
                  checked={installAnyway}
                  onCheckedChange={setInstallAnyway}
                  className="mt-0.5"
                />
                <div className="min-w-0">
                  <label htmlFor="catalog-install-anyway" className="text-sm font-medium">
                    {ALLOW_CHANGED_FILES_COPY.label}
                  </label>
                  <p id="catalog-install-anyway-help" className="mt-0.5 text-xs text-muted-foreground">
                    {ALLOW_CHANGED_FILES_COPY.description}
                  </p>
                </div>
              </div>
            </>
          )}
        </section>
      )}

      {list.status === 'loaded' && entries.length > 0 && (
        <div className="flex flex-col gap-4 lg:flex-row lg:flex-wrap lg:items-center" data-testid="catalog-controls">
          <input
            type="text"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder={`Search ${gameName} mods…`}
            aria-label="Search mods"
            className="flex-1 rounded-lg border border-input bg-background px-4 py-2 text-sm focus:outline-hidden focus:ring-2 focus:ring-ring"
          />
          <select
            aria-label="Sort"
            value={sort}
            onChange={(event) => changeSort(event.target.value as CatalogSort)}
            className="rounded-lg border border-input bg-background px-3 py-2 text-sm"
          >
            {CATALOG_SORTS.map((option) => (
              <option key={option.value} value={option.value}>{option.label}</option>
            ))}
          </select>
          {instances.length > 0 && (
            <div
              className="flex items-center gap-2 text-sm"
              title={runtimeKnown
                ? `Leave out mods that list no build for ${instanceName}'s store and game version`
                : `Agora doesn't know ${instanceName || 'this instance'}'s game version, so it can't tell which mods fit.`}
            >
              <Switch
                id="catalog-fits-only"
                aria-label={`Only mods that fit ${instanceName || 'this instance'}`}
                checked={fitsOnly && runtimeKnown}
                onCheckedChange={setFitsOnly}
                disabled={!runtimeKnown}
              />
              <label htmlFor="catalog-fits-only" className={runtimeKnown ? undefined : 'text-muted-foreground'}>
                Only mods that fit {instanceName || 'this instance'}
              </label>
            </div>
          )}
        </div>
      )}

      {list.status === 'loaded' && chips.length > 0 && (
        <section className="space-y-3 rounded-xl border border-border bg-card p-4" data-testid="catalog-categories">
          <div>
            <p className="text-sm font-semibold">Categories</p>
            <p className="text-xs text-muted-foreground">
              The Agora team&apos;s categories first, then ones the community suggested.
            </p>
          </div>
          <CategoryChips
            label="Categories"
            chips={chips.map((chip) => ({ ...chip, label: capitalise(chip.label) }))}
            selected={category}
            onSelect={setCategory}
          />
        </section>
      )}

      {list.status === 'error' && (
        <div role="alert" className="rounded-lg border border-destructive bg-destructive/10 p-3 text-sm text-destructive">
          <p>Agora could not load the mods for {gameName}: {list.message}</p>
          <div className="mt-2 flex gap-2">
            <button
              type="button"
              onClick={load}
              className="rounded-lg bg-primary px-3 py-1 text-xs font-medium text-primary-foreground hover:bg-primary/90"
            >
              Retry
            </button>
          </div>
        </div>
      )}

      {list.status === 'loading' ? (
        <div role="status" className="rounded-xl border border-dashed border-border bg-card p-6 text-center text-muted-foreground">
          Loading mods…
        </div>
      ) : list.status === 'loaded' && entries.length === 0 ? (
        <EmptyState
          icon={Compass}
          testId="catalog-empty"
          title={`Nothing to browse for ${gameName} yet`}
          body={
            <>
              The Agora team hasn’t added {gameName} mods to the catalog yet, and no other source of mods is set up
              for {gameName}. Sources come from plugins, which you add in Settings. Mods you download yourself go in
              your Library.
            </>
          }
          actions={
            <>
              <PageHeroAction primary icon={Puzzle} onClick={openPlugins}>
                Open Settings &gt; Plugins
              </PageHeroAction>
              {onOpenLibrary && (
                <PageHeroAction icon={LibraryGlyph} onClick={onOpenLibrary}>
                  Your Library
                </PageHeroAction>
              )}
            </>
          }
        />
      ) : list.status === 'loaded' && shown.length === 0 ? (
        <div className="rounded-xl border border-dashed border-border bg-card p-6 text-center">
          <p className="text-muted-foreground">{onlySearch ? 'No mods match this search.' : 'No mods match these filters.'}</p>
          <button
            type="button"
            onClick={clearFilters}
            className="mt-2 rounded-lg bg-primary px-3 py-1.5 text-sm font-medium text-primary-foreground hover:bg-primary/90"
          >
            {onlySearch ? 'Clear search' : 'Clear filters'}
          </button>
        </div>
      ) : list.status === 'loaded' ? (
        <div className="browse-list-results-shell">
          <ul className="browse-list-results" aria-label={`${gameName} mods`}>
            {shown.map((entry) => (
              <CatalogCard
                key={entry.id}
                entry={entry}
                canInstall={instanceId !== ''}
                result={installer.resultFor(entry.id)}
                selected={selected.has(entry.id)}
                onToggleSelect={() => toggleSelected(entry.id)}
                revealRequest={revealed?.id === entry.id ? revealed.request : null}
                onOpenDetails={onOpenEntry ? () => onOpenEntry(entry.id) : undefined}
                onInstall={() => void installer.act(entry, false)}
                onGet={() => setManualEntry(entry)}
                onInstallAnyway={() => void installer.installAnyway(entry)}
                onInstallWithoutFrameworks={() => void installer.installWithoutFrameworks(entry)}
                onDismiss={() => installer.dismiss(entry)}
                onOpenEntry={reveal}
              />
            ))}
          </ul>
          {filtered && shown.length < entries.length && (
            <p className="py-4 text-center text-xs text-muted-foreground">
              Showing {shown.length} of {entries.length} mods.{' '}
              <button type="button" onClick={clearFilters} className="font-medium text-primary hover:underline">
                Show all
              </button>
            </p>
          )}
        </div>
      ) : null}

      {/* Minecraft's bulk-selection bar: the selection, or the run it started. */}
      {(selected.size > 0 || queue.direct) && (
        <div className="pointer-events-none fixed inset-x-0 bottom-5 z-50 flex justify-center px-4">
          <div
            className="pointer-events-auto flex flex-wrap items-center justify-center gap-2 rounded-full border border-border bg-card px-4 py-2 shadow-xl"
            data-testid="catalog-selection-bar"
          >
            {queue.direct && (
              <span className="text-sm text-muted-foreground" role="status" data-testid="catalog-bulk-progress">
                Installing {queue.direct.position} of {queue.direct.total}: {queue.direct.current.name}…
              </span>
            )}
            {selected.size > 0 && (
              <>
                <span className="text-sm font-medium" data-testid="catalog-selection-count">
                  {selected.size} selected
                </span>
                <button
                  type="button"
                  onClick={installSelected}
                  disabled={instanceId === '' || queue.running}
                  title={instanceId === ''
                    ? `Create a ${gameName} instance first.`
                    : queue.running ? 'Wait for the current installs to finish.' : undefined}
                  className="inline-flex items-center gap-1.5 rounded-full bg-primary px-4 py-1.5 text-sm font-semibold text-primary-foreground hover:bg-primary/90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  <Download aria-hidden size={14} />
                  Install {selected.size}
                  {instanceName ? ` to ${instanceName}` : ''}
                </button>
                <button
                  type="button"
                  onClick={() => setSelected(new Set())}
                  className="rounded-full border border-border px-3 py-1.5 text-sm font-medium text-muted-foreground hover:bg-accent"
                >
                  Clear
                </button>
              </>
            )}
          </div>
        </div>
      )}

      {dialogEntry && (
        <ManualDownloadDialog
          key={dialogEntry.id}
          entry={dialogEntry}
          open
          onOpenChange={(open) => {
            if (open) return;
            if (queue.manual) queue.closeManual();
            else setManualEntry(null);
          }}
          gameId={gameId}
          instanceId={instanceId}
          installAnyway={installAnyway}
          onInstalled={load}
          queuePosition={queue.manual && queue.manualPosition && queue.manualPosition.total > 1 ? queue.manualPosition : undefined}
        />
      )}
    </div>
  );
}

function capitalise(text: string): string {
  return text.charAt(0).toLocaleUpperCase() + text.slice(1);
}

/**
 * Whether a click on a card is a click on the card itself (select it), not on one of its controls
 * or its install result. A click inside a dialog opened from the card (the FOMOD wizard) reaches
 * the card through React's tree but is not inside it on the page.
 */
function isCardClick(event: MouseEvent<HTMLElement>): boolean {
  const target = event.target as Element | null;
  if (!target || !event.currentTarget.contains(target)) return false;
  const control = target.closest('button, a, input, select, textarea, label, [data-no-card-select]');
  return control === null || !event.currentTarget.contains(control);
}

interface CatalogCardProps {
  entry: CatalogEntry;
  canInstall: boolean;
  result: EntryState | undefined;
  selected: boolean;
  onToggleSelect: () => void;
  /** Open the entry's own page. */
  onOpenDetails?: () => void;
  onInstall: () => void;
  /** Open the "download it yourself" dialog for a manual_link entry. */
  onGet: () => void;
  /** Set when the page asked to bring this card into view; changes with each request. */
  revealRequest: number | null;
  /** Retry this entry after accepting the refusal shown on its card. */
  onInstallAnyway: () => void;
  /** Install this one past an unmet framework (the answer to "this mod needs..."). */
  onInstallWithoutFrameworks: () => void;
  /** Close the result under this card. */
  onDismiss: () => void;
  /** Go to another entry's card. */
  onOpenEntry: (id: string) => void;
}

/** One catalog entry, on Minecraft's Browse list card. Clicking the card selects it, as on Minecraft's. */
function CatalogCard({
  entry,
  canInstall,
  result,
  selected,
  onToggleSelect,
  onOpenDetails,
  revealRequest,
  onInstall,
  onGet,
  onInstallAnyway,
  onInstallWithoutFrameworks,
  onDismiss,
  onOpenEntry,
}: CatalogCardProps) {
  const card = useRef<HTMLLIElement>(null);
  const primary = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (revealRequest === null) return;
    // Not smooth: it would ignore the Motion setting, and a jump is clear enough here.
    card.current?.scrollIntoView?.({ block: 'center' });
    primary.current?.focus({ preventScroll: true });
  }, [revealRequest]);
  const hasResult = result?.status === 'error' || result?.status === 'done';
  const busy = result?.status === 'busy';
  const installing = result?.status === 'busy' && !result.dryRun;
  const needs = requirementsOf(entry).map(requirementText);
  const fits = fitsText(entry);
  const categories = entry.categories ?? [];
  return (
    <li
      ref={card}
      className={[
        'browse-list-card browse-card--selectable',
        selected ? 'browse-card--selected' : '',
        // The card this page just sent the user to, until they act on it.
        revealRequest !== null && !result ? 'ring-2 ring-primary' : '',
      ].join(' ')}
      data-testid="catalog-entry"
      role="button"
      tabIndex={0}
      aria-pressed={selected}
      aria-label={`Select ${entry.name}`}
      onClick={(event) => {
        if (isCardClick(event)) onToggleSelect();
      }}
      onKeyDown={(event: KeyboardEvent<HTMLLIElement>) => {
        if (event.target !== event.currentTarget) return;
        if (event.key === 'Enter' || event.key === ' ') {
          event.preventDefault();
          onToggleSelect();
        }
      }}
    >
      {selected && (
        <span className="browse-card-check" aria-hidden>
          <Check size={14} />
        </span>
      )}
      {/* The shared layout fills its card, which would push a result below the card's edge. */}
      <div className="browse-list-card__layout" style={hasResult ? { height: 'auto' } : undefined}>
        <BrowseIcon iconUrl={null} name={entry.name} className="browse-list-card__icon" />
        <div className="browse-list-card__main">
          <div className="browse-card-title-row">
            <h3 className="browse-card-title">
              {onOpenDetails ? (
                <button type="button" className="browse-card-title-link" onClick={onOpenDetails}>
                  {entry.name}
                </button>
              ) : entry.name}
            </h3>
            <CuratedBadge />
          </div>
          <p className="browse-card-source">{bylineText(entry)}</p>
          {entry.description && <p className="browse-list-card__description">{entry.description}</p>}
          {categories.length > 0 && (
            <div className="browse-category-list mt-1.5" aria-label="Categories">
              {categories.slice(0, 4).map((each) => <span key={each.id}>{categoryLabel(each.id)}</span>)}
            </div>
          )}
          {fits.length > 0 && <p className="browse-versions mt-1">Works with {fits.join(' · ')}</p>}
          {needs.length > 0 && <p className="browse-versions">Needs {needs.join(', ')}</p>}
        </div>
        <aside className="browse-list-card__side">
          <VoteBox
            subject={{
              itemId: entry.id,
              name: entry.name,
              upvotes: entry.upvotes ?? 0,
              downvotes: entry.downvotes ?? 0,
              immune: entry.isImmune ?? false,
              voteIssueNumber: entry.voteIssueNumber ?? null,
            }}
          />
          <div className="browse-list-card__actions">
            <div className="browse-card-action-row browse-card-action-row--pair">
              {entry.downloadStrategy === 'manual_link' ? (
                <button
                  ref={primary}
                  type="button"
                  className="browse-primary-action browse-primary-action--manual"
                  onClick={onGet}
                  disabled={!canInstall || busy || !entry.pageUrl}
                >
                  {getLabel(entry)}
                </button>
              ) : (
                <button ref={primary} type="button" className="browse-primary-action" onClick={onInstall} disabled={!canInstall || busy}>
                  {installing ? 'Installing…' : 'Install'}
                </button>
              )}
              {onOpenDetails && (
                <button type="button" className="browse-secondary-action" onClick={onOpenDetails}>
                  View Details
                </button>
              )}
            </div>
            {entry.pageUrl && (
              <button
                type="button"
                className="browse-source-link"
                // `target="_blank"` is inert inside the Tauri webview, so the link goes through the OS opener.
                onClick={() => void openExternalUrl(entry.pageUrl!)}
              >
                View source <ExternalLink aria-hidden size={12} />
              </button>
            )}
          </div>
        </aside>
      </div>

      <div data-no-card-select>
        <EntryOutcome
          result={result}
          onInstallAnyway={onInstallAnyway}
          onInstallWithoutFrameworks={onInstallWithoutFrameworks}
          onDismiss={onDismiss}
          onOpenEntry={onOpenEntry}
        />
      </div>
    </li>
  );
}
