/**
 * IPC wrappers for the content slice: the content store (the Library's archives and folders) and
 * what each instance has, in load order. Replies are typed to match `games/content.rs`.
 *
 * The list calls reject on a reply that is not the documented shape, so a caller never reads a
 * missing answer as "nothing stored" (the same rule the discovery slice follows).
 */

import { invoke } from '@tauri-apps/api/core';
import type { CollectOutcome } from '@/lib/tauri';

export type SourceKind = 'archive' | 'folder' | 'fomod' | 'thunderstore' | 'mo2' | 'catalog' | 'unknown';

export interface StoreItem {
  itemId: string;
  name: string;
  fileCount: number;
  totalSize: number;
  sourceKind: SourceKind;
  sourceLabel: string;
  addedAtUnixMs: number;
  /** The games the store recorded for the item. Empty when nothing says (an item added by hand). */
  gameIds: string[];
}

export interface StoreSkippedEntry {
  /** The entry name exactly as the archive stores it. */
  name: string;
  /** Why it was not stored, in words that name the problem. */
  reason: string;
}

export interface StoreAdded {
  status: 'added' | 'existing';
  item: StoreItem;
  objectsNew: number;
  objectsRestored: number;
  /** Entries left out because a disk cannot hold their names. Empty unless the caller opted in. */
  skipped: StoreSkippedEntry[];
}

export type VerifyProblemKind = 'missing' | 'size_mismatch' | 'hash_mismatch' | 'unprotected' | 'corrupt_manifest';

export interface VerifyProblem {
  path: string;
  kind: VerifyProblemKind;
  message: string;
}

export interface VerifyReport {
  itemId: string;
  checked: number;
  hashed: number;
  problems: VerifyProblem[];
}

export interface InstanceContentRow {
  position: number;
  itemId: string;
  layerId: string;
  name: string;
  sourceKind: SourceKind;
  sourceLabel: string;
  enabled: boolean;
  mountPath: string;
  sourcePath: string;
  /** The instance deploys its own copies of this item's files instead of sharing them. */
  ownCopy?: boolean;
}

export interface InstanceContentList {
  instanceId: string;
  items: InstanceContentRow[];
}

export interface ThunderstoreAdded {
  packageId: string;
  version: string;
  summary: string;
  missingDependencies: string[];
}

export interface AddedToInstance {
  itemId: string;
  layerId: string;
  mountPath: string;
  sourcePath: string;
  placementReason: string | null;
  thunderstore: ThunderstoreAdded | null;
}

export interface NeedsInstaller {
  itemId: string;
  reason: string;
  topLevel: string[];
}

/** `needs_installer` is not a failure: the archive's installer asks questions first. */
export type InstanceAddOutcome =
  | ({ status: 'added' } & AddedToInstance)
  | ({ status: 'needs_installer' } & NeedsInstaller);

function hasItemList(value: unknown): value is { items: unknown[] } {
  return typeof value === 'object' && value !== null && Array.isArray((value as { items?: unknown }).items);
}

/**
 * Add an archive or a folder to the store. A blank name keeps the item's own. `gameId` records the
 * game whose Library added it, unless the item already names one.
 *
 * An archive entry whose name a disk cannot hold refuses the whole import with the code
 * `UNWRITABLE_NAMES` and the entries in `details.entries`. `withoutUnwritableNames` is the answer to
 * that refusal: the files that can be written are stored and the rest come back in `skipped`.
 */
export const addToStore = (
  sourcePath: string,
  name: string | null,
  gameId: string | null = null,
  withoutUnwritableNames = false,
) =>
  invoke<StoreAdded>('games_content_add', {
    sourcePath,
    name,
    gameId,
    withoutUnwritableNames,
  });

/** Check a stored item. `full` hashes every file. */
export const verifyStored = (itemId: string, full: boolean) =>
  invoke<VerifyReport>('games_content_verify', { itemId, full });

/**
 * Remove an item from the store. Refused while an instance or a snapshot uses
 * it. `ignoreUnreadableSnapshots` is the explicit override for snapshots whose
 * manifests cannot be read; the core names each one it ignored.
 *
 * The reply is what the removal's collection did with the objects the item named: what it
 * reclaimed, or nothing was reclaimed and why (MASTER_SPEC §32.8).
 */
export const removeStored = (itemId: string, ignoreUnreadableSnapshots = false) =>
  invoke<CollectOutcome>('games_content_remove', { itemId, ignoreUnreadableSnapshots });

/** The content layers an instance has, in load order. Rejects if the reply is not that list. */
export async function listInstanceContent(instanceId: string): Promise<InstanceContentList> {
  const reply: unknown = await invoke<unknown>('games_instance_content_list', { instanceId });
  if (!hasItemList(reply) || typeof (reply as { instanceId?: unknown }).instanceId !== 'string') {
    throw new Error('games_instance_content_list did not return an instance content list.');
  }
  return reply as InstanceContentList;
}

/** Add a stored item to an instance, placed by the game's rules. */
export const addInstanceContent = (instanceId: string, itemId: string) =>
  invoke<InstanceAddOutcome>('games_instance_content_add', { instanceId, itemId });

export const removeInstanceContent = (instanceId: string, itemId: string) =>
  invoke<void>('games_instance_content_remove', { instanceId, itemId });

export const setInstanceContentEnabled = (instanceId: string, itemId: string, enabled: boolean) =>
  invoke<void>('games_instance_content_set_enabled', { instanceId, itemId, enabled });

/** Move an item to a 1-based position (1 is the lowest priority). */
/**
 * Deploy this item from the instance's own copies of its files (a tool or the game may then
 * change them without touching other instances), or go back to the shared files.
 */
export const setInstanceContentOwnCopy = (instanceId: string, itemId: string, ownCopy: boolean) =>
  invoke<void>('games_instance_content_set_own_copy', { instanceId, itemId, ownCopy });

export const moveInstanceContent = (instanceId: string, itemId: string, position: number) =>
  invoke<void>('games_instance_content_move', { instanceId, itemId, position });

/** Ask the user for an archive (null if they cancel). Uses the app's existing picker command. */
export const pickArchive = () => invoke<string | null>('pick_open_file', {
  title: 'Choose a mod archive',
  extensions: ['zip', '7z', 'rar'],
});

/**
 * Ask the user for several archives at once (empty if they cancel). The single-file picker cannot
 * return more than one path, so this is its own command; a reply that is not a list of paths is an
 * error rather than "they picked nothing".
 */
export async function pickArchives(): Promise<string[]> {
  const reply: unknown = await invoke<unknown>('pick_open_files', {
    title: 'Choose mod archives',
    extensions: ['zip', '7z', 'rar'],
  });
  if (!Array.isArray(reply) || reply.some((path) => typeof path !== 'string')) {
    throw new Error('pick_open_files did not return a list of files.');
  }
  return (reply as string[]).filter((path) => path.trim() !== '');
}

/** Ask the user for a folder (null if they cancel). Uses the app's existing picker command. */
export const pickFolder = () => invoke<string | null>('pick_directory', { title: 'Choose a mod folder' });

/** A size as a person reads it. */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return 'unknown size';
  if (bytes < 1024) return `${bytes} bytes`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(value >= 10 ? 0 : 1)} ${units[unit]}`;
}
