/**
 * Installing a catalog entry into an instance: the one implementation a game's Browse cards, its
 * bulk install and its mod page share.
 *
 * A required framework that is unmet stops an install the way a missing dependency stops
 * Minecraft's (`components/InstallFlow.tsx`): Agora plans again, names what is unmet before anything
 * is written, and goes on only if the user presses "Install anyway". A file that changed since the
 * curators checked it, and a mod that lists other game versions or stores, are refusals with their
 * own "Install anyway".
 *
 * Results are kept by instance and entry: what one instance has says nothing about another, so a
 * warning and the "Install anyway" under it must not follow the "Install into" choice elsewhere.
 */

import { useCallback, useRef, useState } from 'react';
import { formatError } from '@/lib/tauri';
import { isGamesError } from '../shared/types';
import {
  COMPATIBILITY_REFUSAL,
  installCatalogEntry,
  type CatalogEntry,
  type CatalogInstallReply,
  type CatalogInstallRequest,
} from './api';

/** The core's code for a file that differs from the curator's pin or an earlier install. */
export const NEEDS_INSTALL_ANYWAY = 'ERR_HASH_CONFIRMATION_REQUIRED';

/** The core's codes for a required framework that is unmet (`is_framework_refusal`). */
export const FRAMEWORK_REFUSALS: ReadonlySet<string> = new Set([
  'ERR_CATALOG_FRAMEWORK_MISSING',
  'ERR_CATALOG_FRAMEWORK_TOO_OLD',
  'ERR_CATALOG_FRAMEWORK_UNDETECTABLE',
  'ERR_CATALOG_UNKNOWN_FRAMEWORK',
  'ERR_CATALOG_BAD_REQUIREMENT',
]);

export interface InstallOverrides {
  anyway?: boolean;
  allowMissingFrameworks?: boolean;
  ignoreCompatibility?: boolean;
}

export type EntryState =
  | { status: 'busy'; dryRun: boolean }
  | {
      status: 'error';
      message: string;
      retry: 'changed-file' | 'compatibility' | null;
      overrides: InstallOverrides;
    }
  | { status: 'done'; reply: CatalogInstallReply; overrides: InstallOverrides };

/** A finished state (`busy` never resolves an `act`). */
export type SettledEntryState = Exclude<EntryState, { status: 'busy' }>;

export function resultKey(instanceId: string, entryId: string): string {
  return `${instanceId}\n${entryId}`;
}

interface UseCatalogInstallOptions {
  gameId: string;
  instanceId: string;
  /** The "Allow changed files" switch: sent with every install unless an override says otherwise. */
  installAnyway: boolean;
}

export interface CatalogInstaller {
  /** The state of an entry for the chosen instance, if it has one. */
  resultFor: (entryId: string) => EntryState | undefined;
  /** Plan (`dryRun`) or install one entry into the chosen instance. Resolves once it has settled. */
  act: (entry: CatalogEntry, dryRun: boolean, overrides?: InstallOverrides) => Promise<SettledEntryState>;
  /** Retry an entry after accepting the refusal shown under it. */
  installAnyway: (entry: CatalogEntry) => Promise<SettledEntryState> | null;
  /** Install past an unmet framework (the answer to "this mod needs..."). */
  installWithoutFrameworks: (entry: CatalogEntry) => Promise<SettledEntryState>;
  /** Close the result under an entry. */
  dismiss: (entry: CatalogEntry) => void;
  /** Forget every result (a game switch). */
  reset: () => void;
}

export function useCatalogInstall({ gameId, instanceId, installAnyway }: UseCatalogInstallOptions): CatalogInstaller {
  const [results, setResults] = useState<Record<string, EntryState>>({});
  // The latest results, for the retry helpers, which run from a click after a render.
  const latest = useRef(results);
  latest.current = results;

  const act = useCallback(
    (
      entry: CatalogEntry,
      dryRun: boolean,
      { anyway = installAnyway, allowMissingFrameworks = false, ignoreCompatibility = false }: InstallOverrides = {},
    ): Promise<SettledEntryState> => {
      const key = resultKey(instanceId, entry.id);
      const settle = (state: EntryState) => setResults((current) => ({ ...current, [key]: state }));
      const request: CatalogInstallRequest = {
        gameId,
        instanceId,
        entryId: entry.id,
        installAnyway: anyway,
        allowMissingFrameworks,
        ignoreCompatibility,
        dryRun,
      };
      const overrides = { anyway, allowMissingFrameworks, ignoreCompatibility };
      const done = (reply: CatalogInstallReply): SettledEntryState => {
        const state: SettledEntryState = { status: 'done', reply, overrides };
        settle(state);
        return state;
      };
      const fail = (error: unknown, message = formatError(error)): SettledEntryState => {
        const code = isGamesError(error) ? error.coreCode : null;
        const state: SettledEntryState = {
          status: 'error',
          message,
          retry: code === COMPATIBILITY_REFUSAL && !ignoreCompatibility
            ? 'compatibility'
            : code === NEEDS_INSTALL_ANYWAY && !anyway ? 'changed-file' : null,
          overrides,
        };
        settle(state);
        return state;
      };
      settle({ status: 'busy', dryRun });
      return installCatalogEntry(request)
        .then(done)
        .catch((error: unknown) => {
          if (!(isGamesError(error) && error.coreCode && FRAMEWORK_REFUSALS.has(error.coreCode))) {
            return fail(error);
          }
          // Plan again without stopping at the framework, as Minecraft's review does. That names
          // everything unmet, and shows whether anything else stands in the way: only a plan that
          // comes back may offer "Install anyway".
          return installCatalogEntry({ ...request, dryRun: true })
            .then(done)
            .catch((second: unknown) => fail(second, `${formatError(error)} ${formatError(second)}`));
        });
    },
    [gameId, instanceId, installAnyway],
  );

  const resultFor = (entryId: string) => results[resultKey(instanceId, entryId)];

  const retryAnyway = (entry: CatalogEntry) => {
    const result = latest.current[resultKey(instanceId, entry.id)];
    if (result?.status !== 'error') return null;
    const retry = result.retry === 'compatibility' ? { ignoreCompatibility: true } : { anyway: true };
    return act(entry, false, { ...result.overrides, ...retry });
  };

  const installWithoutFrameworks = (entry: CatalogEntry) => {
    const result = latest.current[resultKey(instanceId, entry.id)];
    return act(entry, false, {
      ...(result?.status === 'done' ? result.overrides : {}),
      allowMissingFrameworks: true,
    });
  };

  const dismiss = (entry: CatalogEntry) =>
    setResults((current) => {
      const rest = { ...current };
      delete rest[resultKey(instanceId, entry.id)];
      return rest;
    });

  const reset = useCallback(() => setResults({}), []);

  return { resultFor, act, installAnyway: retryAnyway, installWithoutFrameworks, dismiss, reset };
}
