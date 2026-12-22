/**
 * The instance a game's Browse and its mod pages install into, remembered for the session so the
 * choice follows the user from Browse to a mod's page and back. Not persisted: a restart starts
 * from the first instance again, as Browse always has.
 */

import { useEffect, useState } from 'react';
import { listGameInstances } from '../instances/api';
import type { InstanceRuntime } from './browseControls';
import type { InstanceChoice } from './api';

const chosen = new Map<string, string>();

export function rememberInstallTarget(gameId: string, instanceId: string): void {
  if (instanceId) chosen.set(gameId, instanceId);
}

/** The remembered instance when it is still one of `instances`, else the first one, else ''. */
export function initialInstallTarget(gameId: string, instances: readonly InstanceChoice[]): string {
  const remembered = chosen.get(gameId);
  if (remembered && instances.some((instance) => instance.instanceId === remembered)) return remembered;
  return instances[0]?.instanceId ?? '';
}

/** Forget every choice (tests). */
export function forgetInstallTargets(): void {
  chosen.clear();
}

export type RuntimeState =
  | { status: 'loading' }
  | { status: 'failed' }
  | { status: 'loaded'; runtimes: ReadonlyMap<string, InstanceRuntime> };

/**
 * Each instance's store and game version, for "Only mods that fit". The catalog listing names
 * instances only, so this reads the game's instance list (a local read, no network).
 */
export function useInstanceRuntimes(gameId: string): RuntimeState {
  const [state, setState] = useState<RuntimeState>({ status: 'loading' });
  useEffect(() => {
    let cancelled = false;
    setState({ status: 'loading' });
    listGameInstances(gameId)
      .then((list) => {
        if (cancelled) return;
        setState({
          status: 'loaded',
          runtimes: new Map(list.instances.map((card) => [card.instanceId, { store: card.store, version: card.version }])),
        });
      })
      .catch(() => {
        if (!cancelled) setState({ status: 'failed' });
      });
    return () => {
      cancelled = true;
    };
  }, [gameId]);
  return state;
}
