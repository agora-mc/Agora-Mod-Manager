/**
 * IPC wrappers for the catalog slice (the curated catalog for games other than Minecraft).
 * Mirrors `desktop/src-tauri/src/games/catalog.rs`. A reply that is not the documented shape
 * rejects, so a failure is never shown as an empty catalog.
 */

import { invoke } from '@tauri-apps/api/core';

/** Where a differing hash expectation came from (`HashOrigin` in agora-core). */
export type HashOrigin = 'curator_pin' | 'previous_install';

export interface CatalogRequirement {
  framework: string;
  /** The game's name for it, or the id when the game does not declare it. */
  name: string;
  minVersion: string | null;
}

export interface CatalogCompatibility {
  stores: string[];
  gameVersions: string[];
  requires: CatalogRequirement[];
  asset: string | null;
  /** One short line shown with a manual download, such as which file to pick. */
  downloadHint: string | null;
}

export interface CatalogEntry {
  id: string;
  name: string;
  author: string | null;
  description: string | null;
  /** `github_release`, `direct_hash` or `manual_link`. */
  downloadStrategy: string;
  status: string;
  pageUrl: string | null;
  compatibility: CatalogCompatibility[];
  /** `mod` today; the manifest's `content_type`. */
  contentType: string;
  /** Published vote counts from the signed registry build (0 when the registry predates them). */
  upvotes: number;
  downvotes: number;
  netScore: number;
  /** Curator-protected: takes no votes. */
  isImmune: boolean;
  /** The GitHub issue votes are cast on, or null when the entry has none yet. */
  voteIssueNumber: number | null;
  /** The curator's note, shown on the mod page. */
  curatorNote: string | null;
  /** Base (curator-vetted) categories first, then community ones; ids are slugs like `ui-tweaks`. */
  categories: CatalogCategory[];
  /** When the entry was added to the catalog (ISO date), if known. */
  dateAdded: string | null;
}

export interface CatalogCategory {
  id: string;
  /** A community (unvetted) category rather than a curator's base one. */
  community: boolean;
}

export interface InstanceChoice {
  instanceId: string;
  name: string;
}

export interface CatalogListing {
  entries: CatalogEntry[];
  instances: InstanceChoice[];
}

export interface CatalogFramework {
  framework: string;
  name: string;
  minVersion: string | null;
  foundVersion: string | null;
}

export interface CatalogHash {
  sha256: string;
  verified: boolean;
  basis: string;
  confirmedPast: HashOrigin | null;
}

/** A required framework the instance does not satisfy (`UnmetFramework` in agora-core). */
export interface CatalogUnmetFramework {
  framework: string;
  name: string;
  minVersion: string | null;
  problem: 'absent' | 'too_old' | 'undetectable' | 'undeclared';
  /** The version found, when it is `too_old`. */
  foundVersion: string | null;
  /** The warning to show, as the core words it. */
  message: string;
  /** The catalog entry that provides it, when there is one. */
  catalogEntry: { id: string; name: string } | null;
}

/** The plan fields every outcome carries. */
export interface CatalogPlan {
  itemId: string;
  itemName: string;
  instanceId: string;
  source: string;
  fileName: string;
  release: string | null;
  size: number | null;
  frameworks: CatalogFramework[];
  /** Only a dry run, or an install the user chose to run past them, gets as far as naming these. */
  unmetFrameworks: CatalogUnmetFramework[];
  warnings: string[];
}

/** A `manual_link` entry that needs the player's file. Nothing changed. */
export interface CatalogManualDownload {
  state: 'manual_download';
  itemId: string;
  itemName: string;
  pageUrl: string;
  /** The file-name pattern the chosen file must match. */
  asset: string;
  hint: string | null;
}

/** The chosen file's name does not match the entry's pattern. Nothing changed. */
export interface CatalogWrongFileName {
  state: 'wrong_file_name';
  itemId: string;
  itemName: string;
  pageUrl: string;
  asset: string;
  fileName: string;
  hint: string | null;
}

/** The page publishes no checksum Agora can read. Nothing changed until the player confirms. */
export interface CatalogNeedsChecksum {
  state: 'needs_checksum';
  itemId: string;
  itemName: string;
  pageUrl: string;
  asset: string;
  fileName: string;
  hint: string | null;
}

export type CatalogInstallReply =
  | ({ state: 'dry_run' } & CatalogPlan)
  | ({ state: 'already_installed'; installedRelease: string | null; sameRelease: boolean } & CatalogPlan)
  | ({ state: 'placed'; contentItemId: string; mountPath: string; storedSize: number; hash: CatalogHash } & CatalogPlan)
  | ({
      state: 'needs_installer';
      contentItemId: string;
      storedSize: number;
      hash: CatalogHash;
      reason: string;
      topLevel: string[];
    } & CatalogPlan)
  | CatalogManualDownload
  | CatalogWrongFileName
  | CatalogNeedsChecksum;

export interface CatalogInstallRequest {
  gameId: string;
  instanceId: string;
  entryId: string;
  /** Accept a file that differs from a curator pin or an earlier install. Frameworks are separate. */
  installAnyway: boolean;
  ignoreCompatibility?: boolean;
  /** Install although a required framework is unmet, as the user chose. */
  allowMissingFrameworks: boolean;
  dryRun: boolean;
  /** The file the player chose for a `manual_link` entry. */
  filePath?: string | null;
  /** The player has seen the no-checksum notice and chose to install. */
  confirmNoChecksum?: boolean;
}

export const COMPATIBILITY_REFUSAL = 'ERR_CATALOG_NO_COMPATIBLE_ENTRY';
export const COMPATIBILITY_WARNING = 'This mod lists other game versions or stores. It may not work with yours.';
/** A file of the entry that is in the player's Downloads folder, offered for the player's click. */
export interface ManualDownloadFound {
  /** The file's name as the folder shows it. */
  fileName: string;
  /** The path to hand to the install as `filePath`. */
  path: string;
  size: number;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isCatalogEntry(value: unknown): value is CatalogEntry {
  return isRecord(value)
    && typeof value.id === 'string'
    && typeof value.name === 'string'
    && Array.isArray(value.compatibility);
}

function isInstanceChoice(value: unknown): value is InstanceChoice {
  return isRecord(value) && typeof value.instanceId === 'string' && typeof value.name === 'string';
}

/** The curated entries for a game, and the instances they can be installed into. */
export async function listCatalogEntries(gameId: string): Promise<CatalogListing> {
  const reply: unknown = await invoke<unknown>('games_catalog_list', { gameId });
  if (
    !isRecord(reply)
    || !Array.isArray(reply.entries)
    || !reply.entries.every(isCatalogEntry)
    || !Array.isArray(reply.instances)
    || !reply.instances.every(isInstanceChoice)
  ) {
    throw new Error('games_catalog_list did not return a catalog.');
  }
  const listing = reply as unknown as CatalogListing;
  return { ...listing, entries: listing.entries.map(withEntryDefaults) };
}

/**
 * An entry with the vote, category and date fields filled in when the reply left them out (a
 * desktop build from before they existed): no votes, no categories, no date. Never a reason to
 * reject the whole catalog.
 */
function withEntryDefaults(entry: CatalogEntry): CatalogEntry {
  const raw = entry as Partial<CatalogEntry> & Pick<CatalogEntry, 'id' | 'name' | 'compatibility'>;
  const upvotes = typeof raw.upvotes === 'number' ? raw.upvotes : 0;
  const downvotes = typeof raw.downvotes === 'number' ? raw.downvotes : 0;
  return {
    ...entry,
    contentType: typeof raw.contentType === 'string' ? raw.contentType : 'mod',
    upvotes,
    downvotes,
    netScore: typeof raw.netScore === 'number' ? raw.netScore : upvotes - downvotes,
    isImmune: raw.isImmune === true,
    voteIssueNumber: typeof raw.voteIssueNumber === 'number' ? raw.voteIssueNumber : null,
    curatorNote: typeof raw.curatorNote === 'string' ? raw.curatorNote : null,
    categories: Array.isArray(raw.categories)
      ? raw.categories.filter((category): category is CatalogCategory =>
        isRecord(category) && typeof category.id === 'string')
        .map((category) => ({ id: category.id, community: category.community === true }))
      : [],
    dateAdded: typeof raw.dateAdded === 'string' ? raw.dateAdded : null,
  };
}

/** Plan (`dryRun`) or install one entry into an instance. */
export async function installCatalogEntry(request: CatalogInstallRequest): Promise<CatalogInstallReply> {
  const reply: unknown = await invoke<unknown>('games_catalog_install', { request });
  if (!isRecord(reply) || typeof reply.state !== 'string' || typeof reply.itemId !== 'string') {
    throw new Error('games_catalog_install did not return an install result.');
  }
  // A manual-link question carries no plan; every other state carries one.
  if (
    reply.state !== 'manual_download'
    && reply.state !== 'wrong_file_name'
    && reply.state !== 'needs_checksum'
    && !Array.isArray(reply.unmetFrameworks)
  ) {
    throw new Error('games_catalog_install did not return an install result.');
  }
  return reply as unknown as CatalogInstallReply;
}

/**
 * The newest file of this entry that is in the player's Downloads folder, or `null` when there is
 * none yet. The file is the one the entry names for this instance's store and version — the same
 * choice an install makes — so an entry with several assets offers only the player's build. The
 * desktop command reads names and sizes in that folder only: nothing is installed, and no file is
 * opened, moved or deleted. The dialog asks every couple of seconds while it is open.
 */
export async function lookupManualDownload(request: {
  gameId: string;
  instanceId: string;
  entryId: string;
}): Promise<ManualDownloadFound | null> {
  const reply: unknown = await invoke<unknown>('games_catalog_manual_download_lookup', { request });
  if (reply === null) return null;
  if (
    !isRecord(reply)
    || typeof reply.fileName !== 'string'
    || typeof reply.path !== 'string'
    || typeof reply.size !== 'number'
  ) {
    throw new Error('games_catalog_manual_download_lookup did not return a file.');
  }
  return reply as unknown as ManualDownloadFound;
}
