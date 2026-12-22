import { useCallback, useEffect, useRef, useState } from 'react';
import { requestGameImport } from './gameImportRequest';
import { requestSettingsSection } from './settingsSection';

// A non-Minecraft game's pages are `game-tab` destinations, which carry the game they belong to;
// in the sidebar they sit under the shared entries of the same name (MASTER_SPEC §26.14).
export type Tab = 'home' | 'browse' | 'library' | 'instances' | 'governance' | 'ai' | 'guide' | 'field-guide' | 'living-background' | 'lab' | 'about' | 'settings';

/** A non-Minecraft game's own pages, by the name a `game-tab` destination uses. */
export type GameTabId = 'home' | 'browse' | 'instances' | 'library';

/** The pages of one instance of a non-Minecraft game. */
export type GameInstancePage = 'overview' | 'content' | 'plugins' | 'ini-saves' | 'loadouts' | 'tools' | 'snapshots';

export const GAME_TAB_IDS: readonly GameTabId[] = ['home', 'browse', 'instances', 'library'];
export const GAME_INSTANCE_PAGE_IDS: readonly GameInstancePage[] = ['overview', 'content', 'plugins', 'ini-saves', 'loadouts', 'tools', 'snapshots'];

/**
 * A single typed application destination. Replaces the previous pattern of
 * three independent state variables (activeTab, selectedModId, editingInstanceId).
 *
 * Destinations:
 * - `tab` — one of the sidebar tabs (home, browse, instances, governance, ai, guide, settings).
 * - `mod-detail` — browsing a specific curated item.
 * - `instance-detail` — editing a specific instance.
 * - `game-tab` — one of a non-Minecraft game's own pages (Home, Browse, Instances, Library).
 * - `game-instance` — an instance page of a non-Minecraft game.
 * - `game-mod` — one catalog entry's page of a non-Minecraft game (its `mod-detail`), opened from
 *   that game's Browse.
 * - `plugin-page` — a page contributed by a community plugin, identified by its
 *   namespaced contribution id (`publisher.plugin/local`). Namespaced rather
 *   than a bare id so a saved destination always says which plugin owned it,
 *   and so a page whose plugin has since been removed can be recognised as
 *   such instead of silently matching someone else's.
 */
export type Destination =
  | { type: 'tab'; tab: Tab; browseInstanceId?: string; browseContentType?: string }
  | { type: 'mod-detail'; itemId: string; browseInstanceId?: string; browseContentType?: string }
  | { type: 'instance-detail'; instanceId: string }
  | { type: 'plugin-page'; contributionId: string }
  // A game's own page (Home, Browse, Instances, Library) and an instance page of that game.
  | { type: 'game-tab'; gameId: string; tab: GameTabId }
  | { type: 'game-instance'; gameId: string; instanceId: string; page: GameInstancePage }
  | { type: 'game-mod'; gameId: string; entryId: string };

export interface UseDestinationReturn {
  destination: Destination;
  canGoBack: boolean;
  navigate: (dest: Destination) => void;
  goBack: () => void;
  navigateToTab: (tab: Tab) => void;
  navigateToBrowse: (instanceId?: string, contentType?: string) => void;
  navigateToModDetail: (itemId: string, browseInstanceId?: string, browseContentType?: string) => void;
  navigateToInstanceDetail: (instanceId: string) => void;
  navigateToPluginPage: (contributionId: string) => void;
  navigateToGameTab: (gameId: string, tab: GameTabId) => void;
  navigateToGameInstance: (gameId: string, instanceId: string, page?: GameInstancePage) => void;
  navigateToGameMod: (gameId: string, entryId: string) => void;
  /**
   * Show a game tab in place of the current page, adding no history entry. Used to land on the
   * remembered game at startup: it is where the app starts, so Back must not lead to Home.
   */
  replaceWithGameTab: (gameId: string, tab: GameTabId) => void;
}

function isValidDestination(d: unknown): d is Destination {
  if (!d || typeof d !== 'object') return false;
  const dest = d as Record<string, unknown>;
  if (dest.type === 'tab') {
    return typeof dest.tab === 'string'
      && (dest.browseInstanceId === undefined || typeof dest.browseInstanceId === 'string')
      && (dest.browseContentType === undefined || typeof dest.browseContentType === 'string');
  }
  if (dest.type === 'mod-detail') {
    return typeof dest.itemId === 'string'
      && (dest.browseInstanceId === undefined || typeof dest.browseInstanceId === 'string')
      && (dest.browseContentType === undefined || typeof dest.browseContentType === 'string');
  }
  if (dest.type === 'instance-detail') return typeof dest.instanceId === 'string';
  if (dest.type === 'plugin-page') return typeof dest.contributionId === 'string';
  if (dest.type === 'game-tab') {
    return typeof dest.gameId === 'string'
      && GAME_TAB_IDS.includes(dest.tab as GameTabId);
  }
  if (dest.type === 'game-mod') {
    return typeof dest.gameId === 'string' && typeof dest.entryId === 'string';
  }
  if (dest.type === 'game-instance') {
    return typeof dest.gameId === 'string'
      && typeof dest.instanceId === 'string'
      && GAME_INSTANCE_PAGE_IDS.includes(dest.page as GameInstancePage);
  }
  return false;
}

const HOME: Destination = { type: 'tab', tab: 'home' };

/**
 * A destination saved before a game's Import and Setup pages were folded into its Instances page
 * and its Settings section (an entry in the browser history, which survives a reload). Returns
 * where that page lives now, after asking the new place to open the right part of it, or null for
 * anything else. Never a blank page: an old link lands where its content went.
 */
function upgradeRetiredDestination(d: unknown): Destination | null {
  if (!d || typeof d !== 'object') return null;
  const dest = d as Record<string, unknown>;
  if (dest.type !== 'game-tab' || typeof dest.gameId !== 'string') return null;
  if (dest.tab === 'import') {
    requestGameImport(dest.gameId);
    return { type: 'game-tab', gameId: dest.gameId, tab: 'instances' };
  }
  if (dest.tab === 'setup') {
    requestSettingsSection({ tab: 'game', page: 'installs' });
    return { type: 'tab', tab: 'settings' };
  }
  return null;
}

export function useDestination(): UseDestinationReturn {
  // Depth into the browser's history stack, not a mirror of it.
  //
  // This used to be an array that `push` appended to. Because `goBack()`
  // delegates to `window.history.back()`, the resulting `popstate` came back
  // through the same handler and appended *again* — so navigating backwards
  // grew the stack, and `canGoBack` could never return to false. Browser
  // history is already the source of truth; carrying a position in its state
  // is enough, and cannot drift from it.
  const depthRef = useRef(0);
  const [destination, setDestination] = useState<Destination>(HOME);
  const [canGoBack, setCanGoBack] = useState(false);

  const push = useCallback((dest: Destination) => {
    const depth = depthRef.current + 1;
    depthRef.current = depth;
    setCanGoBack(depth > 0);
    setDestination(dest);
    window.history.pushState({ __agora: dest, __agoraDepth: depth }, '');
  }, []);

  // Replaces the current entry, keeping its depth, so the page it shows is not a step the user took.
  const replace = useCallback((dest: Destination) => {
    setDestination(dest);
    window.history.replaceState({ __agora: dest, __agoraDepth: depthRef.current }, '');
  }, []);

  // Handle browser back/forward via popstate.
  useEffect(() => {
    // Initialize from existing history state on page reload to preserve
    // the destination across refreshes. Only write Home when no valid
    // Agora destination exists in the history.
    const existingState = window.history.state as Record<string, unknown> | null;
    const upgraded = upgradeRetiredDestination(existingState?.__agora);
    if (upgraded) {
      window.history.replaceState({ ...existingState, __agora: upgraded }, '');
    }
    const restoredDest = (upgraded ?? existingState?.__agora) as Destination | undefined;
    if (restoredDest && isValidDestination(restoredDest)) {
      const restoredDepth = typeof existingState?.__agoraDepth === 'number'
        ? existingState.__agoraDepth
        : 0;
      depthRef.current = restoredDepth;
      setDestination(restoredDest);
      // Entries behind us survive a reload, so back really does still work.
      setCanGoBack(restoredDepth > 0);
    } else {
      depthRef.current = 0;
      window.history.replaceState({ __agora: HOME, __agoraDepth: 0 }, '');
    }

    const handlePopState = (e: PopStateEvent) => {
      const state = e.state as Record<string, unknown> | null;
      const upgraded = upgradeRetiredDestination(state?.__agora);
      if (upgraded) {
        window.history.replaceState({ ...state, __agora: upgraded }, '');
      }
      const restored = (upgraded ?? state?.__agora) as Destination | undefined;
      if (restored && isValidDestination(restored)) {
        const depth = typeof state?.__agoraDepth === 'number' ? state.__agoraDepth : 0;
        depthRef.current = depth;
        setDestination(restored);
        setCanGoBack(depth > 0);
      } else {
        // Stepped off the entries this app owns, so there is nothing of ours
        // left behind us.
        depthRef.current = 0;
        setDestination(HOME);
        setCanGoBack(false);
      }
    };
    window.addEventListener('popstate', handlePopState);
    return () => window.removeEventListener('popstate', handlePopState);
  }, []);

  const navigate = useCallback((dest: Destination) => push(dest), [push]);
  // Refuses to step off the entries this app owns. Cancel on a controller is
  // bound to this, so an unguarded `history.back()` at the root would walk the
  // webview out of the app entirely.
  const goBack = useCallback(() => {
    if (depthRef.current <= 0) return;
    window.history.back();
  }, []);
  const navigateToTab = useCallback((tab: Tab) => push({ type: 'tab', tab }), [push]);
  const navigateToBrowse = useCallback(
    (instanceId?: string, contentType?: string) => push({
      type: 'tab',
      tab: 'browse',
      ...(instanceId ? { browseInstanceId: instanceId } : {}),
      ...(contentType ? { browseContentType: contentType } : {}),
    }),
    [push],
  );
  const navigateToModDetail = useCallback(
    (itemId: string, browseInstanceId?: string, browseContentType?: string) => push({
      type: 'mod-detail',
      itemId,
      ...(browseInstanceId ? { browseInstanceId } : {}),
      ...(browseContentType ? { browseContentType } : {}),
    }),
    [push],
  );
  const navigateToInstanceDetail = useCallback(
    (instanceId: string) => push({ type: 'instance-detail', instanceId }),
    [push],
  );
  const navigateToPluginPage = useCallback(
    (contributionId: string) => push({ type: 'plugin-page', contributionId }),
    [push],
  );
  const navigateToGameTab = useCallback(
    (gameId: string, tab: GameTabId) => push({ type: 'game-tab', gameId, tab }),
    [push],
  );
  const replaceWithGameTab = useCallback(
    (gameId: string, tab: GameTabId) => replace({ type: 'game-tab', gameId, tab }),
    [replace],
  );
  const navigateToGameInstance = useCallback(
    (gameId: string, instanceId: string, page: GameInstancePage = 'overview') =>
      push({ type: 'game-instance', gameId, instanceId, page }),
    [push],
  );

  const navigateToGameMod = useCallback(
    (gameId: string, entryId: string) => push({ type: 'game-mod', gameId, entryId }),
    [push],
  );

  return {
    destination,
    canGoBack,
    navigate,
    goBack,
    navigateToTab,
    navigateToBrowse,
    navigateToModDetail,
    navigateToInstanceDetail,
    navigateToPluginPage,
    navigateToGameTab,
    navigateToGameInstance,
    navigateToGameMod,
    replaceWithGameTab,
  };
}
