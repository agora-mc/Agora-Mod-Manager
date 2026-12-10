/**
 * An instance's Content tab: the content it has, in load order, with where each item came from.
 * The user turns items on and off, moves them, removes them, and adds items from the library.
 * An archive with a FOMOD installer opens the installer's questions before anything is added.
 *
 * The list itself is Minecraft's installed-content panel, reused through the adapter in
 * `panelAdapter.ts`. Reusing it means search, sort, filters and bulk actions stay in one place;
 * the panel only shows the columns and filters the game's data can fill, and its optional
 * load-order mode adds positions, Move up/down and drag-and-drop.
 */

import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { Check, Library } from 'lucide-react';
import { badgeVariants } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip';
import { Input } from '@/components/ui/input';
import { cn } from '@/lib/utils';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { DropdownMenuItem } from '@/components/ui/dropdown-menu';
import { useConfirm } from '@/components/ui/confirm';
import { InstalledContentPanel } from '@/components/installed-content/InstalledContentPanel';
import type { LoadOrderConfig } from '@/components/installed-content/types';
import type { InstalledContentRow } from '@/lib/tauri';
import { itemsForInstanceOf, listLibrary, type LibraryItem } from '@/features/library/api';
import { describeAddQueue, runAddQueue, type AddStep } from '@/features/library/addQueue';
import { plural } from '@/features/library/format';
import { importIntoLibrary } from '@/features/library/importFile';
import { openGameInstanceFolder } from '../instances/api';
import { listGameTools, runGameTool, saveGameToolInputs, type ToolRow } from '../tools/api';
import { ToolInputsForm } from '../tools/ToolInputsForm';
import { FomodWizard } from '../fomod';
import { isGamesError } from '../shared/types';
import {
  addInstanceContent,
  listInstanceContent,
  moveInstanceContent,
  pickArchives,
  pickFolder,
  removeInstanceContent,
  setInstanceContentEnabled,
  setInstanceContentOwnCopy,
  type InstanceContentList,
  type InstanceContentRow,
  type InstanceAddOutcome,
} from './api';
import {
  GAME_CONTENT_COLUMNS,
  GAME_CONTENT_COLUMN_LABELS,
  GAME_CONTENT_FILTERS,
  toPanelRows,
  whereItGoes,
} from './panelAdapter';

export interface InstanceContentTabProps {
  /** The game the instance belongs to. The instance's own record says which game it is. */
  gameId: string;
  instanceId: string;
  /**
   * Show one item's card on this game's Library page. The Library page owns the scroll and the
   * ring; getting there is the shell's job, so the tab only asks.
   */
  onOpenLibrary?: (itemId: string) => void;
}

function errorMessage(error: unknown): string {
  if (isGamesError(error)) return error.message;
  if (error instanceof Error) return error.message;
  return 'Something went wrong. Try again.';
}

/**
 * An add the game's rules could not place. The placement dialog says why, so this is not shown as
 * an error line as well; a queue reports its note against the item's name.
 */
class PlacementUnknown extends Error {}

/** The last part of a picked path, for naming a file the import could not read. */
function fileName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

function addedNotice(outcome: Extract<InstanceAddOutcome, { status: 'added' }>, name: string): string {
  if (outcome.thunderstore) {
    const pkg = outcome.thunderstore;
    const missing = pkg.missingDependencies.length > 0
      ? ` It needs ${pkg.missingDependencies.join(', ')}, which this instance does not have yet.`
      : '';
    return `Installed Thunderstore package ${pkg.packageId} ${pkg.version}. ${pkg.summary}${missing}`;
  }
  return outcome.placementReason
    ? `Added ${name}. ${outcome.placementReason}`
    : `Added ${name}.`;
}

export function InstanceContentTab({ gameId, instanceId, onOpenLibrary }: InstanceContentTabProps) {
  const { confirm } = useConfirm();
  const [content, setContent] = useState<InstanceContentList | null>(null);
  const [contentError, setContentError] = useState<string | null>(null);
  const [store, setStore] = useState<LibraryItem[] | null>(null);
  const [storeError, setStoreError] = useState<string | null>(null);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const [cursorId, setCursorId] = useState('');
  const [query, setQuery] = useState('');
  const listRef = useRef<HTMLDivElement | null>(null);
  // One answer the add queue waits for: a wizard's questions, or a placement note being read.
  const answerWaiter = useRef<(() => void) | null>(null);
  // What this instance already has, kept as a ref because a queue adds several in a row: each one
  // must see the list as it is once the one before it landed, not as it was when the button was
  // pressed. Every read of the instance, and every landed add, writes it.
  const instanceItems = useRef<Set<string>>(new Set());
  const [notice, setNotice] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [wizardFor, setWizardFor] = useState<string | null>(null);
  const [itemTools, setItemTools] = useState<ToolRow[]>([]);
  const [itemToolsError, setItemToolsError] = useState<string | null>(null);
  const [toolTarget, setToolTarget] = useState<{ tool: ToolRow; item: InstanceContentRow } | null>(null);
  const [toolBusy, setToolBusy] = useState(false);
  const [toolError, setToolError] = useState<string | null>(null);
  const [placementNote, setPlacementNote] = useState<{ topLevel: string[]; note: string } | null>(null);

  const refresh = useCallback(async () => {
    setContentError(null);
    try {
      const list = await listInstanceContent(instanceId);
      instanceItems.current = new Set(list.items.map((row) => row.itemId));
      setContent(list);
    } catch (error) {
      setContent(null);
      setContentError(errorMessage(error));
    }
  }, [instanceId]);

  // The Library's own listing, because it alone knows every game an item is tied to: it counts the
  // instances that use an item, which is what ties most Minecraft mods to Minecraft. Moving or
  // switching a row does not change the library, so this is read only when it can have changed.
  const refreshLibrary = useCallback(async () => {
    setStoreError(null);
    try {
      setStore((await listLibrary()).items);
    } catch (error) {
      setStore(null);
      setStoreError(errorMessage(error));
    }
  }, []);

  useEffect(() => {
    setNotice(null);
    setActionError(null);
    setSelectedIds(new Set());
    setCursorId('');
    setQuery('');
    setItemToolsError(null);
    void refresh();
    void refreshLibrary();
    listGameTools(instanceId)
      .then((view) => setItemTools(view.tools.filter((tool) => tool.scope === 'item')))
      .catch((error: unknown) => {
        setItemTools([]);
        setItemToolsError(errorMessage(error));
      });
  }, [instanceId, refresh, refreshLibrary]);

  // A row the arrow keys moved to may be out of view in a long list.
  useEffect(() => {
    const chosen = listRef.current?.querySelector('[data-cursor="true"]');
    if (chosen instanceof HTMLElement && typeof chosen.scrollIntoView === 'function') {
      chosen.scrollIntoView({ block: 'nearest' });
    }
  }, [cursorId]);

  const items = content?.items ?? [];
  const panelRows = useMemo(() => toPanelRows(items), [items]);
  const originalsByKey = useMemo(
    () => new Map(items.map((row) => [row.layerId, row])),
    [items],
  );

  const originalFor = (row: InstalledContentRow): InstanceContentRow => {
    const original = originalsByKey.get(row.key);
    if (!original) throw new Error('That item is no longer in this instance.');
    return original;
  };

  const originalsFor = (rows: InstalledContentRow[]): InstanceContentRow[] =>
    rows.flatMap((row) => {
      const original = originalsByKey.get(row.key);
      return original ? [original] : [];
    });

  const loadOrder = useMemo<LoadOrderConfig>(() => ({
    positionForRow: (row) => originalsByKey.get(row.key)?.position ?? 0,
    onMove: async (row, position) => {
      const original = originalFor(row);
      setNotice(null);
      setActionError(null);
      try {
        await moveInstanceContent(instanceId, original.itemId, position);
      } catch (error) {
        await refresh();
        throw new Error(`Could not move ${original.name}. ${errorMessage(error)}`);
      }
      await refresh();
    },
  }), [instanceId, originalsByKey, refresh]);

  const toggleRow = async (row: InstalledContentRow) => {
    const original = originalFor(row);
    setNotice(null);
    setActionError(null);
    try {
      await setInstanceContentEnabled(instanceId, original.itemId, !original.enabled);
      await refresh();
      return true;
    } catch (error) {
      await refresh();
      throw new Error(`Could not turn ${original.name} ${original.enabled ? 'off' : 'on'}. ${errorMessage(error)}`);
    }
  };

  const toggleOwnCopy = async (original: InstanceContentRow) => {
    setNotice(null);
    setActionError(null);
    try {
      await setInstanceContentOwnCopy(instanceId, original.itemId, !original.ownCopy);
      setNotice(original.ownCopy
        ? `${original.name} uses the shared files again from the next launch.`
        : `${original.name} uses this instance's own copies of its files from the next launch.`);
    } catch (error) {
      setActionError(`Could not change how ${original.name} is deployed. ${errorMessage(error)}`);
    }
    await refresh();
  };

  const bulkToggle = async (rows: InstalledContentRow[], enabled: boolean) => {
    setNotice(null);
    setActionError(null);
    try {
      for (const row of originalsFor(rows)) {
        await setInstanceContentEnabled(instanceId, row.itemId, enabled);
      }
      await refresh();
      return true;
    } catch (error) {
      await refresh();
      throw new Error(`Could not change all the selected items. ${errorMessage(error)}`);
    }
  };

  const bulkRemove = async (rows: InstalledContentRow[]) => {
    const targets = originalsFor(rows);
    const confirmed = await confirm({
      title: `Remove ${targets.length} item${targets.length === 1 ? '' : 's'} from this instance?`,
      body: 'They stay in your library, so you can add them again later.',
      confirmLabel: 'Remove',
      tone: 'danger',
    });
    if (!confirmed) return false;
    setNotice(null);
    setActionError(null);
    try {
      for (const row of targets) {
        await removeInstanceContent(instanceId, row.itemId);
      }
      await refresh();
      return true;
    } catch (error) {
      await refresh();
      setActionError(`Could not remove all the selected items. ${errorMessage(error)}`);
      return false;
    }
  };

  const removeRow = async (row: InstalledContentRow) => {
    const original = originalFor(row);
    const confirmed = await confirm({
      title: `Remove ${original.name} from this instance?`,
      body: 'It stays in your library, so you can add it again later.',
      confirmLabel: 'Remove',
      tone: 'danger',
    });
    if (!confirmed) return;
    setNotice(null);
    setActionError(null);
    try {
      await removeInstanceContent(instanceId, original.itemId);
      await refresh();
    } catch (error) {
      await refresh();
      setActionError(`Could not remove ${original.name}. ${errorMessage(error)}`);
    }
  };

  const revealRow = async () => {
    setActionError(null);
    try {
      await openGameInstanceFolder(instanceId);
    } catch (error) {
      setActionError(`Could not open the instance folder. ${errorMessage(error)}`);
    }
  };

  // A placement note is not a failure in its own right: the dialog names the entries the game's
  // rules cannot judge. The queue still reports it by name, so the summary is honest about it.
  const answerGiven = () => {
    const resolve = answerWaiter.current;
    answerWaiter.current = null;
    if (resolve) resolve();
  };
  const waitForAnswer = () => new Promise<void>((resolve) => { answerWaiter.current = resolve; });
  // Closing the note any way — the close button, the backdrop, Escape — lets a queue carry on.
  const closePlacementNote = () => {
    setPlacementNote(null);
    answerGiven();
  };

  /**
   * Add one library item through the single-item path, whatever picked it: the item's FOMOD wizard
   * opens when its installer has questions, and the placement note shows when the game's rules
   * cannot place it. Throws with the reason when the item could not be added, so that a queue can
   * name it; the single-item caller turns that into the error line it always showed.
   */
  const addOneToInstance = async (item: { itemId: string; name: string }): Promise<AddStep> => {
    // Checked here as well as on the picker's rows: an import adds items the picker never listed,
    // and an answer the person gives mid-queue must not be counted as a failure.
    if (instanceItems.current.has(item.itemId)) return 'already_in_instance';
    try {
      const outcome = await addInstanceContent(instanceId, item.itemId);
      if (outcome.status === 'needs_installer') {
        setNotice(`${item.name} has an installer. Answer its questions to choose what gets added.`);
        setWizardFor(outcome.itemId);
        return 'needs_installer';
      }
      instanceItems.current.add(item.itemId);
      setNotice(addedNotice(outcome, item.name));
      await refresh();
      return 'added';
    } catch (error) {
      // The add command's own answer for an item the instance already has: it went in elsewhere
      // (a second window, an earlier run), which is the outcome the person asked for.
      if (isGamesError(error) && error.code === 'content_already_present') {
        instanceItems.current.add(item.itemId);
        return 'already_in_instance';
      }
      if (isGamesError(error) && error.code === 'placement_unknown') {
        const details = error.details as { topLevel?: unknown; note?: unknown } | undefined;
        if (typeof details?.note === 'string' && details.note !== '') {
          const note = details.note;
          setPlacementNote({
            topLevel: Array.isArray(details.topLevel) ? details.topLevel.filter((entry): entry is string => typeof entry === 'string') : [],
            note,
          });
          // The add queue goes on only once the person has read why.
          await waitForAnswer();
          throw new PlacementUnknown(note);
        }
      }
      throw new Error(errorMessage(error));
    }
  };

  const clearChoice = () => {
    setSelectedIds(new Set());
    setCursorId('');
  };

  const addSelected = async () => {
    const toAdd = matching.filter((item) => !inInstance.has(item.itemId) && selectedIds.has(item.itemId));
    if (toAdd.length === 0) return;
    setNotice(null);
    setActionError(null);
    setBusy('add');
    try {
      if (toAdd.length === 1) {
        // One item behaves as it did before the picker could take several, down to keeping the
        // row chosen when it could not be added, so the person can try again.
        try {
          await addOneToInstance(toAdd[0]);
          clearChoice();
        } catch (error) {
          if (!(error instanceof PlacementUnknown)) {
            setActionError(`Could not add ${toAdd[0].name}: ${errorMessage(error)}`);
          }
        }
        return;
      }
      const report = await runAddQueue(toAdd, (item) => addOneToInstance(item), () => waitForAnswer());
      setNotice(describeAddQueue(report));
      clearChoice();
      await refreshLibrary();
    } finally {
      setBusy(null);
    }
  };

  /**
   * Import archives, or one folder, into the library and then into this instance, one at a time.
   * The import already recognises the archive, its installer and the game it belongs to, and it
   * says when it stored nothing because the library had the item (the same bytes) already; such an
   * item is added from the library rather than imported twice.
   *
   * An entry whose name a disk cannot hold refuses the whole file, and the same question the
   * Library page asks is asked here (`importIntoLibrary`); the answer is awaited before the queue
   * of adds starts, so nothing is added while the question is open. A file the person chose not to
   * store is named in the summary rather than dropped quietly.
   */
  const importPaths = async (paths: string[], what: 'archive' | 'folder') => {
    if (paths.length === 0) return;
    setNotice(null);
    setActionError(null);
    setBusy('import');
    // Read what the instance has now, so an item it already has is named rather than attempted.
    await refresh();
    const failures: { name: string; reason: string }[] = [];
    const leftOut: string[] = [];
    const entries: { name: string; itemId: string; alreadyInLibrary: boolean }[] = [];
    for (const path of paths) {
      try {
        const attempt = await importIntoLibrary(path, gameId, what, confirm);
        if (attempt.added === null) {
          failures.push({ name: fileName(path), reason: attempt.declined ?? 'it was not imported' });
          continue;
        }
        entries.push({
          name: attempt.added.item.name,
          itemId: attempt.added.item.itemId,
          alreadyInLibrary: attempt.added.status === 'existing',
        });
        leftOut.push(...attempt.added.skipped.map((entry) => entry.name));
      } catch (error) {
        failures.push({ name: fileName(path), reason: errorMessage(error) });
      }
    }
    try {
      const report = await runAddQueue(entries, (entry) => addOneToInstance(entry), () => waitForAnswer());
      const stored = describeAddQueue({ ...report, failures: [...failures, ...report.failures] });
      const missing = leftOut.length > 0
        ? `${plural(leftOut.length, 'file')} left out: ${leftOut.join(', ')}.`
        : null;
      setNotice([stored, missing].filter(Boolean).join(' ') || null);
      await refresh();
      await refreshLibrary();
    } finally {
      setBusy(null);
    }
  };

  const importMods = async () => {
    setActionError(null);
    try {
      const paths = await pickArchives();
      await importPaths(paths, 'archive');
    } catch (error) {
      setActionError(`Could not read what you picked. ${errorMessage(error)}`);
    }
  };

  const importModFolder = async () => {
    setActionError(null);
    try {
      const path = await pickFolder();
      if (path !== null) await importPaths([path], 'folder');
    } catch (error) {
      setActionError(`Could not read what you picked. ${errorMessage(error)}`);
    }
  };

  const runItemTool = async (tool: ToolRow, item: InstanceContentRow, values: Record<string, string>) => {
    setToolBusy(true);
    setToolError(null);
    try {
      if (tool.inputs.length > 0) await saveGameToolInputs(instanceId, tool.toolId, values);
      const result = await runGameTool(instanceId, tool.toolId, 'auto', { itemId: item.itemId });
      if (result.status === 'finished') {
        const warning = result.outcome.dpiWarning;
        setNotice(`Ran ${tool.name} on ${item.name}.${warning ? ` ${warning}` : ''}`);
        setToolTarget(null);
      } else if (result.status === 'vfsRefused') {
        setToolError(`${tool.name} could not start the usual way. Open the Tools tab and run it there, where Agora can offer another way.`);
      } else if (result.status === 'needsSwap') {
        setToolError(`${tool.name} needs the game's real install folder. Open the Tools tab and run it there so Agora can ask before it swaps files.`);
      } else if (result.status === 'busyPrefix') {
        setToolError(result.message);
      } else {
        setToolError(`${tool.name}'s output folder already has files. Open the Tools tab and choose to move them aside there.`);
      }
    } catch (error) {
      setToolError(errorMessage(error));
    } finally {
      setToolBusy(false);
    }
  };

  const inInstance = new Set(items.map((row) => row.itemId));
  const forThisGame = itemsForInstanceOf(store ?? [], gameId);
  const addable = forThisGame.filter((item) => !inInstance.has(item.itemId));
  // Every item for this game, narrowed by the search box. Items this instance already has stay
  // listed, muted, so that their absence from the choices is explained rather than silent. A row
  // matches on its name, its version and its source — not on its description and not on its plugin
  // files, which the Library page's own search reads: a finding-the-mod search here would otherwise
  // match almost every row on a word like "sky", which is also why the description is shown but not
  // searched.
  const matchingFor = (text: string) => {
    const words = text.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (words.length === 0) return forThisGame;
    return forThisGame.filter((item) => {
      const shown = `${item.name} ${item.version ?? ''} ${item.sourceLabel}`.toLowerCase();
      return words.every((word) => shown.includes(word));
    });
  };
  const matching = matchingFor(query);
  // The rows the search leaves that can still be added; the ones this instance has stayed disabled.
  const selectable = matching.filter((item) => !inInstance.has(item.itemId));
  const chosen = selectable.filter((item) => selectedIds.has(item.itemId));

  // The picker takes several rows: a click anywhere on a row toggles it, and the arrows move a
  // cursor that Space toggles and Enter adds. Text the search changes can hide a chosen row, so a
  // choice is dropped once its row is no longer shown; Add never sends what the person cannot see.
  const toggleChoice = (itemId: string) => {
    setSelectedIds((previous) => {
      const next = new Set(previous);
      if (next.has(itemId)) next.delete(itemId);
      else next.add(itemId);
      return next;
    });
  };

  const changeSearch = (text: string) => {
    setQuery(text);
    setCursorId('');
    const shown = new Set(matchingFor(text).map((item) => item.itemId));
    setSelectedIds((previous) => new Set([...previous].filter((itemId) => shown.has(itemId))));
  };

  const movePick = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      if (selectable.length === 0) return;
      event.preventDefault();
      const current = selectable.findIndex((item) => item.itemId === cursorId);
      const step = event.key === 'ArrowUp' ? -1 : 1;
      const next = current === -1
        ? (step > 0 ? 0 : selectable.length - 1)
        : (current + step + selectable.length) % selectable.length;
      setCursorId(selectable[next].itemId);
      return;
    }
    if (event.key === ' ' || event.key === 'Spacebar') {
      // Space toggles the row the arrows are on; before the arrows are used it types a space.
      if (cursorId === '') return;
      event.preventDefault();
      toggleChoice(cursorId);
      return;
    }
    if (event.key === 'Enter') {
      if (chosen.length === 0) return;
      event.preventDefault();
      void addSelected();
    }
  };

  return (
    <section className="space-y-4" data-testid="instance-content">
      {notice && <p role="status" className="text-sm text-muted-foreground">{notice}</p>}
      {actionError && (
        <p role="alert" className="rounded-lg border border-destructive/50 bg-destructive/10 p-3 text-sm">
          {actionError}
        </p>
      )}
      {itemToolsError && (
        <p role="status" className="text-xs text-muted-foreground">
          Tools that run on one item could not be read: {itemToolsError}
        </p>
      )}
      {toolError && (
        <p role="alert" className="rounded-lg border border-destructive/50 bg-destructive/10 p-3 text-sm">
          {toolError}
        </p>
      )}

      {contentError && (
        <div role="alert" className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-destructive/50 bg-destructive/10 p-3 text-sm">
          <span>This instance’s content could not be read: {contentError}</span>
          <Button variant="outline" size="sm" onClick={() => void refresh()}>Try again</Button>
        </div>
      )}

      {!contentError && content === null && <p className="text-sm text-muted-foreground">Reading the content…</p>}

      {content !== null && (
        <InstalledContentPanel
          contentType="mod"
          preferencesKey="agora.installed-content.v2.game"
          title="Content"
          contentLabel="content"
          description="What this instance uses, in load order. Items load from the top down, so when two change the same file, the lower one wins."
          rows={panelRows}
          locked={false}
          availableColumns={GAME_CONTENT_COLUMNS}
          columnLabels={GAME_CONTENT_COLUMN_LABELS}
          defaultColumns={GAME_CONTENT_COLUMNS}
          availableFilters={GAME_CONTENT_FILTERS}
          rowTestId="instance-content-row"
          rowSubtitle={(row) => {
            const original = originalsByKey.get(row.key);
            return original ? whereItGoes(original) : null;
          }}
          emptyState={(
            <p className="mt-4 rounded-xl border border-dashed border-border p-4 text-sm text-muted-foreground">
              This instance has no content yet. Add something from your library below. If your library is empty, add an
              archive or folder on the Library tab first.
            </p>
          )}
          onToggle={toggleRow}
          onBulkToggle={bulkToggle}
          onBulkRemove={bulkRemove}
          onRemove={(row) => void removeRow(row)}
          onRevealFile={() => void revealRow()}
          revealLabel="Open instance folder"
          canRevealFile={() => true}
          showCopyFilename={false}
          onError={setActionError}
          loadOrder={loadOrder}
          extraRowMenuItems={(row) => {
            const original = originalsByKey.get(row.key);
            if (!original) return null;
            return [
              ...itemTools.map((tool) => (
                <DropdownMenuItem key={tool.toolId} onSelect={() => {
                  setToolError(null);
                  setToolTarget({ tool, item: original });
                }}>
                  Run {tool.name} on this
                </DropdownMenuItem>
              )),
              <DropdownMenuItem key="own-copy" onSelect={() => void toggleOwnCopy(original)}>
                {original.ownCopy ? 'Use the shared files' : "Use this instance's own copies"}
              </DropdownMenuItem>,
            ];
          }}
        />
      )}

      <div className="space-y-2 rounded-xl border border-border p-4">
        <div className="flex flex-wrap items-start justify-between gap-2">
          <div>
            <h3 className="text-sm font-medium">Add from your library</h3>
            <p className="text-xs text-muted-foreground">Items for this game, and items not tied to any game.</p>
          </div>
          <div className="flex items-center gap-1">
            <Button size="sm" variant="outline" onClick={() => void importMods()} disabled={busy !== null}>
              Import mods…
            </Button>
            <Button size="sm" variant="ghost" onClick={() => void importModFolder()} disabled={busy !== null}>
              Import a folder…
            </Button>
          </div>
        </div>
        <p className="text-xs text-muted-foreground">Import adds the files to your library and to this instance.</p>
        {storeError && (
          <p role="alert" className="text-sm">Your library could not be read, so nothing can be added: {storeError}</p>
        )}
        {!storeError && store !== null && forThisGame.length === 0 && (
          <p className="text-sm text-muted-foreground">
            Your library has nothing for this game yet. Add an archive or folder on the Library tab first.
          </p>
        )}
        {!storeError && store !== null && forThisGame.length > 0 && addable.length === 0 && (
          <p className="text-sm text-muted-foreground">
            Everything in your library for this game is already in this instance.
          </p>
        )}
        {!storeError && addable.length > 0 && (
          <>
            <Input
              value={query}
              onChange={(event) => changeSearch(event.target.value)}
              onKeyDown={movePick}
              placeholder="Search your library…"
              aria-label="Search your library"
            />
            {matching.length === 0 ? (
              <p className="text-sm text-muted-foreground">Nothing in your library matches “{query}”.</p>
            ) : (
              <>
                <div className="flex flex-wrap items-center gap-1">
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => setSelectedIds(new Set(selectable.map((item) => item.itemId)))}
                    disabled={selectable.length === 0 || busy !== null}
                  >
                    Select all shown
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => setSelectedIds(new Set())}
                    disabled={selectedIds.size === 0 || busy !== null}
                  >
                    Clear
                  </Button>
                </div>
                <div
                  ref={listRef}
                  role="listbox"
                  aria-label="Library items for this game"
                  aria-multiselectable="true"
                  className="max-h-64 space-y-0.5 overflow-y-auto overflow-x-hidden rounded-lg border border-border bg-popover p-1 text-popover-foreground"
                >
                  {matching.map((item) => {
                    const added = inInstance.has(item.itemId);
                    const picked = !added && selectedIds.has(item.itemId);
                    const cursor = !added && item.itemId === cursorId;
                    // The description the Library saved, if it saved one: no item invents text.
                    const description = typeof item.description === 'string' && item.description.trim() !== ''
                      ? item.description
                      : null;
                    return (
                      // The "View in library" button is a control of its own, so a click lands on
                      // the one it was aimed at and never chooses the row. `presentation` keeps
                      // the row's own div out of the accessibility tree, leaving the option where
                      // the listbox expects it.
                      <div
                        key={item.itemId}
                        role="presentation"
                        className={cn(
                          'flex items-start gap-2 rounded-md px-2 py-1.5 transition-colors',
                          added && 'text-muted-foreground',
                          picked && 'bg-accent text-accent-foreground',
                          !added && !picked && (cursor ? 'bg-accent/60' : 'hover:bg-accent'),
                        )}
                      >
                        <button
                          type="button"
                          role="option"
                          aria-selected={picked}
                          data-cursor={cursor ? 'true' : undefined}
                          disabled={added}
                          onClick={() => {
                            if (!added) toggleChoice(item.itemId);
                          }}
                          className="flex min-w-0 flex-1 items-start gap-2 text-left text-sm wrap-anywhere"
                        >
                          {/* The row's own box, drawn rather than a form control: the listbox
                              says what is chosen (`aria-selected`) and the box shows it. It is
                              inside the option, so a click on it is a click on the row. Its tick
                              takes the box's own foreground — `--primary-foreground` against
                              `--primary` — never the row's `text-accent-foreground`, which in the
                              light theme is a shade away from the fill and would hide it. */}
                          <span
                            aria-hidden="true"
                            data-testid="library-choice-box"
                            className={cn(
                              'mt-0.5 flex h-4 w-4 shrink-0 items-center justify-center rounded border',
                              picked ? 'border-primary bg-primary text-primary-foreground' : 'border-input',
                            )}
                          >
                            {picked && <Check className="h-3 w-3" />}
                          </span>
                          <span className="min-w-0 flex-1">
                            <span className="flex flex-wrap items-center gap-2">
                              <span className="block" data-testid="library-choice-name">{item.name}</span>
                              {added && (
                                // A span with the badge's look: a div is not allowed inside the option's button.
                                <span className={cn(badgeVariants({ variant: 'outline' }), 'font-normal text-muted-foreground')}>
                                  Already added
                                </span>
                              )}
                            </span>
                            {description !== null && (
                              <span
                                className="mt-0.5 block truncate text-xs text-muted-foreground"
                                title={description}
                              >
                                {description}
                              </span>
                            )}
                          </span>
                        </button>
                        {/* Beside the option, never inside it: opening the card is not choosing
                            the row, so a click here must not toggle the choice. Shown only when
                            there is somewhere to open it: no dead button. */}
                        {onOpenLibrary !== undefined && (
                          <Tooltip>
                            <TooltipTrigger asChild>
                              <button
                                type="button"
                                aria-label="View in library"
                                onClick={() => onOpenLibrary(item.itemId)}
                                className="shrink-0 rounded-md p-1.5 text-muted-foreground transition-colors hover:bg-accent hover:text-accent-foreground"
                              >
                                <Library className="h-4 w-4" aria-hidden="true" />
                              </button>
                            </TooltipTrigger>
                            <TooltipContent>View in library</TooltipContent>
                          </Tooltip>
                        )}
                      </div>
                    );
                  })}
                </div>
              </>
            )}
            <Button onClick={() => void addSelected()} disabled={chosen.length === 0 || busy !== null}>
              {chosen.length > 1 ? `Add ${chosen.length} to instance` : 'Add to instance'}
            </Button>
          </>
        )}
      </div>

      <Dialog open={placementNote !== null} onOpenChange={(open) => { if (!open) closePlacementNote(); }}>
        <DialogContent data-testid="placement-unknown">
          <DialogHeader>
            <DialogTitle>Agora cannot tell where these files go</DialogTitle>
            <DialogDescription>
              {placementNote !== null && placementNote.topLevel.length > 0
                ? `Top-level entries: ${placementNote.topLevel.join(', ')}`
                : 'This game has no rule for these files.'}
            </DialogDescription>
          </DialogHeader>
          {placementNote !== null && (
            <p className="text-sm text-muted-foreground">{placementNote.note}</p>
          )}
          <DialogFooter>
            <Button type="button" onClick={closePlacementNote}>Close</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={toolTarget !== null} onOpenChange={(open) => { if (!open && !toolBusy) setToolTarget(null); }}>
        <DialogContent data-testid="item-tool-dialog">
          <DialogHeader>
            <DialogTitle>{toolTarget === null ? 'Run a tool' : `Run ${toolTarget.tool.name} on ${toolTarget.item.name}`}</DialogTitle>
            <DialogDescription>
              {toolTarget?.tool.inputs.length
                ? 'Fill in what the tool needs, then run it on this item.'
                : 'This tool runs on this item only.'}
            </DialogDescription>
          </DialogHeader>
          {toolTarget !== null && toolTarget.tool.inputs.length > 0 ? (
            <ToolInputsForm
              inputs={toolTarget.tool.inputs}
              initialValues={toolTarget.tool.inputValues}
              busy={toolBusy}
              submitLabel={`Run ${toolTarget.tool.name}`}
              onSubmit={(values) => runItemTool(toolTarget.tool, toolTarget.item, values)}
              onCancel={() => setToolTarget(null)}
            />
          ) : (
            <DialogFooter>
              <Button type="button" variant="outline" onClick={() => setToolTarget(null)} disabled={toolBusy}>Cancel</Button>
              <Button type="button" disabled={toolBusy} onClick={() => {
                if (toolTarget !== null) void runItemTool(toolTarget.tool, toolTarget.item, {});
              }}>
                Run {toolTarget?.tool.name}
              </Button>
            </DialogFooter>
          )}
        </DialogContent>
      </Dialog>

      {wizardFor && (
        <FomodWizard
          contentId={wizardFor}
          instanceId={instanceId}
          onClose={() => {
            setWizardFor(null);
            // The add queue waits for the wizard's answer, whether it installed or was cancelled.
            answerGiven();
            void refresh();
            void refreshLibrary();
          }}
        />
      )}
    </section>
  );
}
