/**
 * The page for one of a non-Minecraft game's own pages (Home, Browse, Instances, Library), each a
 * variant of Minecraft's page of the same name. Each page's content comes from its owning slice's
 * folder. The game's import is a dialog on its Instances page, and its installs, bases and
 * recovery are in Settings.
 */

import { useLayoutEffect, useRef } from 'react';
import type { GameTabId } from '@/lib/useDestination';
import { GameHomePage } from '../home';
import { GameInstancesPage } from '../instances';
import { GameBrowsePage } from '../catalog';
import { GameModPage } from '../catalog/GameModPage';
import { LibraryPage } from '@/features/library/LibraryPage';

interface GameTabPageProps {
  gameId: string;
  tab: GameTabId;
  /** Short game names by id ("Skyrim SE"), for pages that name the game. */
  gameNames?: Record<string, string>;
  /** Open an instance's page from the Instances tab. */
  onOpenInstance: (instanceId: string) => void;
  /** Open another of this game's pages (Home and Browse link to the others). */
  onOpenTab?: (tab: GameTabId) => void;
  /** Open Help & Guide (Home's guide card). */
  onOpenGuide?: () => void;
  /** The catalog entry whose page is open over Browse (a `game-mod` destination), if any. */
  entryId?: string;
  /** Open a catalog entry's page. */
  onOpenEntry?: (entryId: string) => void;
  /** Leave the entry's page (Back). */
  onCloseEntry?: () => void;
}

export function GameTabPage({
  gameId,
  tab,
  gameNames = {},
  onOpenInstance,
  onOpenTab,
  onOpenGuide,
  entryId,
  onOpenEntry,
  onCloseEntry,
}: GameTabPageProps) {
  const gameName = gameNames[gameId] ?? gameId;
  switch (tab) {
    case 'home':
      return (
        <GameHomePage
          key={gameId}
          gameId={gameId}
          gameName={gameName}
          onOpenInstance={onOpenInstance}
          onOpenInstances={() => onOpenTab?.('instances')}
          onOpenBrowse={() => onOpenTab?.('browse')}
          onOpenGuide={() => onOpenGuide?.()}
        />
      );
    case 'browse':
      return (
        <GameBrowseArea
          gameId={gameId}
          gameName={gameName}
          entryId={entryId}
          onOpenEntry={onOpenEntry}
          onCloseEntry={onCloseEntry}
          onOpenTab={onOpenTab}
        />
      );
    case 'instances':
      return <GameInstancesPage gameId={gameId} onOpenInstance={onOpenInstance} />;
    case 'library':
      // Minecraft's Library page, for this game. Its catalog is on Browse, as Minecraft's is.
      return <LibraryPage key={gameId} gameId={gameId} gameName={gameName} gameNames={gameNames} />;
  }
}

/**
 * A game's Browse with an entry's page over it. Browse stays mounted (hidden) while the page is
 * open, so Back finds the search, filters, selection and scroll position where they were, as
 * Minecraft's Browse does behind its mod page.
 */
function GameBrowseArea({ gameId, gameName, entryId, onOpenEntry, onCloseEntry, onOpenTab }: {
  gameId: string;
  gameName: string;
  entryId?: string;
  onOpenEntry?: (entryId: string) => void;
  onCloseEntry?: () => void;
  onOpenTab?: (tab: GameTabId) => void;
}) {
  const area = useRef<HTMLDivElement>(null);
  const browseScroll = useRef(0);
  const showingEntry = useRef(false);
  useLayoutEffect(() => {
    const scroller = area.current?.closest('main');
    if (!scroller) return;
    if (entryId && !showingEntry.current) {
      browseScroll.current = scroller.scrollTop;
      scroller.scrollTo?.({ top: 0, behavior: 'auto' });
    } else if (entryId) {
      // One entry's page to another (a framework it needs): start at the top of the new one.
      scroller.scrollTo?.({ top: 0, behavior: 'auto' });
    } else if (showingEntry.current) {
      scroller.scrollTo?.({ top: browseScroll.current, behavior: 'auto' });
    }
    showingEntry.current = Boolean(entryId);
  }, [entryId]);
  return (
    <div ref={area} className="contents">
      <div className={entryId ? 'hidden' : undefined}>
        <GameBrowsePage
          gameId={gameId}
          gameName={gameName}
          onOpenLibrary={onOpenTab ? () => onOpenTab('library') : undefined}
          onOpenInstances={onOpenTab ? () => onOpenTab('instances') : undefined}
          onOpenEntry={onOpenEntry}
        />
      </div>
      {entryId && (
        <GameModPage
          gameId={gameId}
          gameName={gameName}
          entryId={entryId}
          onBack={() => onCloseEntry?.()}
          onOpenEntry={(id) => onOpenEntry?.(id)}
          onOpenInstances={onOpenTab ? () => onOpenTab('instances') : undefined}
        />
      )}
    </div>
  );
}
