/**
 * Launches of game instances, kept outside any one page so a launch started from an instance card
 * is the same launch the instance page shows: its spinner, its answer, and the question the
 * virtual file system can raise. One state per instance, held for the app session.
 *
 * This is the minimal lift of the launch out of `InstanceSessionProvider`: the request and its
 * answer live here; the session keeps what only the open page needs (launch-anyway, the fallback
 * question's "always", refreshing the header).
 */

import { useCallback, useSyncExternalStore } from 'react';
import { isGamesError } from '../shared/types';
import {
  gamesErrorCode,
  gamesErrorMessage,
  launchGameInstance,
  onInstanceExited,
  type DeploymentMode,
  type LaunchReply,
} from './api';

export interface GameLaunchState {
  /** A launch request is in flight. */
  busy: boolean;
  /** When the request started (ms since the epoch), or null. */
  startedAt: number | null;
  /** The last answer, until it is dismissed or another launch starts. */
  reply: LaunchReply | null;
  /** The last launch failed outright, in a sentence. */
  error: string | null;
  canLaunchWithoutMods: boolean;
  /** The launch stopped on a folder inside the instance that points somewhere else. */
  canSkipRedirected: boolean;
  /**
   * The launch was refused because another instance of the same game is running, so the page can
   * offer "Start anyway" (the launch's `alongside` answer) beside the sentence it shows.
   */
  canStartAlongside: boolean;
  retryOptions?: LaunchOptions;
  /** The before-launch tool Agora is running now, when exactly one is running. */
  runningTool: string | null;
  /** How many before-launch tools the launch is running, so the page can avoid naming one. */
  runningTools: number;
}

export interface LaunchOptions {
  /** Start past checks that would stop the launch. Only the instance page offers this. */
  launchAnyway?: boolean;
  /** Run this once with another deployment (the answer to the virtual file system question). */
  deployment?: DeploymentMode;
  /** How to answer each before-launch tool; leave out to be asked. */
  beforeLaunch?: Record<string, 'run' | 'launch_anyway'>;
  /** Launch without running any before-launch tool. */
  skipBeforeLaunch?: boolean;
  /** Leave alone the files below a folder inside the instance that points somewhere else. */
  skipRedirected?: boolean;
  viaLauncher?: boolean;
  withoutMods?: boolean;
  /** Start even though another instance of the same game is running. Only "Start anyway" sends it. */
  alongside?: boolean;
  /** The tool whose run the progress line names, when exactly one is running. */
  runningTool?: string;
  /** How many before-launch tools are running. */
  runningTools?: number;
}

const IDLE: GameLaunchState = Object.freeze({ busy: false, startedAt: null, reply: null, error: null, canLaunchWithoutMods: false, canSkipRedirected: false, canStartAlongside: false, runningTool: null, runningTools: 0 });

const states = new Map<string, GameLaunchState>();
const listeners = new Set<() => void>();

function update(instanceId: string, next: GameLaunchState): void {
  if (next.busy || next.reply !== null || next.error !== null) states.set(instanceId, next);
  else states.delete(instanceId);
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/**
 * "The game is starting" describes a run in progress, so it goes away by itself when that run
 * ends. The store listens for the exit itself, once for the app session, so the answer clears even
 * when no page showing it was open at the time. Other answers (refusals, errors, questions) stay
 * until they are dismissed: they still need the player.
 */
let exitWatch: Promise<unknown> | null = null;

function watchExits(): void {
  if (exitWatch !== null) return;
  exitWatch = onInstanceExited((exited) => {
    const current = gameLaunchState(exited.instanceId);
    if (!current.busy && current.reply?.status === 'launched') update(exited.instanceId, IDLE);
  }).catch(() => {
    // No event channel (not running in the app): answers stay until dismissed, as before.
    exitWatch = null;
  });
}

/** The launch state of one instance (the same object until it changes). */
export function gameLaunchState(instanceId: string): GameLaunchState {
  return states.get(instanceId) ?? IDLE;
}

/**
 * Launch an instance. Resolves with the answer, or null when the launch failed outright (the
 * state's `error` says why) or another launch of the same instance is already in flight.
 */
export async function startGameLaunch(instanceId: string, options: LaunchOptions = {}): Promise<LaunchReply | null> {
  if (gameLaunchState(instanceId).busy) return null;
  watchExits();
  update(instanceId, {
    ...IDLE,
    busy: true,
    startedAt: Date.now(),
    runningTool: options.runningTool ?? null,
    runningTools: options.runningTools ?? 0,
  });
  try {
    const request = {
      launchAnyway: options.launchAnyway ?? false,
      deployment: options.deployment,
      beforeLaunch: options.beforeLaunch,
      skipBeforeLaunch: options.skipBeforeLaunch,
      ...(options.skipRedirected ? { skipRedirected: true } : {}),
      ...(options.viaLauncher ? { viaLauncher: true } : {}),
      ...(options.withoutMods ? { withoutMods: true } : {}),
      ...(options.alongside ? { alongside: true } : {}),
    };
    let reply = await launchGameInstance(instanceId, request);
    // Run-mode tools run by themselves, visibly. Ask-mode tools stay for the page's dialog.
    if (
      reply.status === 'before_launch_needed'
      && options.beforeLaunch === undefined
      && options.skipBeforeLaunch !== true
    ) {
      const needs = reply.beforeLaunch ?? [];
      const asks = needs.filter((need) => need.mode === 'ask');
      const runs = needs.filter((need) => need.mode === 'run');
      if (asks.length === 0 && runs.length > 0) {
        const answers: Record<string, 'run' | 'launch_anyway'> = {};
        for (const need of runs) answers[need.tool] = 'run';
        update(instanceId, {
          ...IDLE,
          busy: true,
          startedAt: Date.now(),
          runningTool: runs.length === 1 ? runs[0]?.name ?? null : null,
          runningTools: runs.length,
        });
        reply = await launchGameInstance(instanceId, {
          ...request,
          beforeLaunch: answers,
        });
      }
    }
    update(instanceId, { ...IDLE, reply });
    return reply;
  } catch (failure) {
    const sandboxRefusal = isGamesError(failure) && failure.coreCode === 'ERR_STEAM_SANDBOXED';
    const anotherInstance = gamesErrorCode(failure) === 'another_instance_running';
    update(instanceId, {
      ...IDLE,
      canLaunchWithoutMods: sandboxRefusal,
      canSkipRedirected: gamesErrorCode(failure) === 'redirected_folder',
      canStartAlongside: anotherInstance,
      retryOptions: options,
      error: gamesErrorCode(failure) === 'instance_running'
        ? 'The game is already running from this instance.'
        : sandboxRefusal || anotherInstance
          ? gamesErrorMessage(failure)
          : `The game did not start. ${gamesErrorMessage(failure)}`,
    });
    return null;
  }
}

/** Forget the last answer (and error) of an instance that is not launching. */
export function dismissGameLaunch(instanceId: string): void {
  const current = gameLaunchState(instanceId);
  if (current.busy || (current.reply === null && current.error === null)) return;
  update(instanceId, IDLE);
}

/** Forget every launch state. Tests use it; nothing else needs to. */
export function clearGameLaunches(): void {
  states.clear();
  exitWatch = null;
  for (const listener of listeners) listener();
}

/** One instance's launch, kept current: what a card or a header shows. */
export function useGameLaunch(instanceId: string): GameLaunchState {
  const read = useCallback(() => gameLaunchState(instanceId), [instanceId]);
  return useSyncExternalStore(subscribe, read, read);
}

/** True while any instance is launching, so a list page does not start a second one meanwhile. */
export function useAnyGameLaunching(): boolean {
  const read = useCallback(() => {
    for (const state of states.values()) if (state.busy) return true;
    return false;
  }, []);
  return useSyncExternalStore(subscribe, read, read);
}
