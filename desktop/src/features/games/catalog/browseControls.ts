/**
 * The pure parts of a game's Browse controls: whether an entry fits an instance, the sorts, the
 * category chips, search, and which catalog entry provides a framework. A game's catalog is small
 * and loaded whole, so all of this runs here, on the list already on screen (Minecraft's Browse
 * asks the backend instead, because its results come a page at a time).
 */

import type { CategoryChip } from '@/components/browse/CategoryChips';
import type { CatalogEntry, CatalogRequirement } from './api';

/**
 * Whether a game version matches a compatibility pattern. The same rule as the install's
 * `version_matches` in `crates/agora-core/src/catalog_install.rs` (keep the two in step): a `*`
 * component matches any one component, and a `*` that ends the pattern matches one or more, so
 * `1.7.*` covers `1.7.104.0`. Anything else must match component for component.
 */
export function versionMatches(pattern: string, version: string): boolean {
  const parts = pattern.split('.');
  const components = version.split('.');
  for (let index = 0; index < parts.length; index += 1) {
    const part = parts[index];
    const component = components[index];
    if (component === undefined) return false;
    if (part === '*' && index === parts.length - 1) return true;
    if (part !== '*' && part !== component) return false;
  }
  return components.length === parts.length;
}

/** An instance's game, as far as the fit filter needs it. */
export interface InstanceRuntime {
  store: string | null;
  version: string | null;
}

/**
 * Whether an entry offers a build for this instance: one compatibility entry lists the instance's
 * store and a version pattern that matches its game version. The install chooses its entry the
 * same way, so "fits" here is "Install will not stop on the version". An instance whose store or
 * version Agora does not know fits nothing (the page says why and offers to show everything).
 */
export function fitsInstance(entry: CatalogEntry, runtime: InstanceRuntime): boolean {
  const { store, version } = runtime;
  if (!store || !version) return false;
  return entry.compatibility.some(
    (compat) => compat.stores.includes(store) && compat.gameVersions.some((pattern) => versionMatches(pattern, version)),
  );
}

export type CatalogSort = 'best' | 'name' | 'newest';

export const CATALOG_SORTS: { value: CatalogSort; label: string }[] = [
  { value: 'best', label: 'Best' },
  { value: 'name', label: 'Name' },
  { value: 'newest', label: 'Newest' },
];

const byName = (left: CatalogEntry, right: CatalogEntry) =>
  left.name.localeCompare(right.name, undefined, { sensitivity: 'base', numeric: true });

/** A date's time, or null when it is missing or unreadable (those sort last). */
function addedAt(entry: CatalogEntry): number | null {
  if (!entry.dateAdded) return null;
  const time = Date.parse(entry.dateAdded);
  return Number.isNaN(time) ? null : time;
}

/**
 * The entries in the chosen order, as a new list. Best is the net score (upvotes minus downvotes),
 * highest first; Newest is the date an entry joined the catalog, newest first, with undated
 * entries last. Ties go by name, so the order never shuffles between renders.
 */
export function sortEntries(entries: readonly CatalogEntry[], sort: CatalogSort): CatalogEntry[] {
  const sorted = [...entries];
  switch (sort) {
    case 'name':
      return sorted.sort(byName);
    case 'newest':
      return sorted.sort((left, right) => {
        const a = addedAt(left);
        const b = addedAt(right);
        if (a !== b) {
          if (a === null) return 1;
          if (b === null) return -1;
          return b - a;
        }
        return byName(left, right);
      });
    case 'best':
      return sorted.sort((left, right) => (right.netScore ?? 0) - (left.netScore ?? 0) || byName(left, right));
  }
}

function sortKey(gameId: string): string {
  return `browse_sort:${gameId}`;
}

/** The sort the user last chose on this game's Browse (Minecraft keeps its own in `browse_sort`). */
export function loadSort(gameId: string): CatalogSort {
  try {
    const saved = localStorage.getItem(sortKey(gameId));
    if (CATALOG_SORTS.some((sort) => sort.value === saved)) return saved as CatalogSort;
  } catch {
    // Storage unavailable: the default.
  }
  return 'best';
}

export function saveSort(gameId: string, sort: CatalogSort): void {
  try {
    localStorage.setItem(sortKey(gameId), sort);
  } catch {
    // Storage unavailable: the choice lasts until the page closes.
  }
}

/** A category id as words: `ui-tweaks` is "ui tweaks" (the chips capitalise it, like Minecraft's). */
export function categoryLabel(id: string): string {
  return id.replace(/[-_]+/g, ' ').trim();
}

/** One chip per category any entry has, the curators' own first, then the community's, by name. */
export function categoryChips(entries: readonly CatalogEntry[]): CategoryChip[] {
  const base = new Set<string>();
  const community = new Set<string>();
  for (const entry of entries) {
    for (const category of entry.categories ?? []) {
      (category.community ? community : base).add(category.id);
    }
  }
  for (const id of base) community.delete(id);
  const chip = (id: string) => ({ id, label: categoryLabel(id) });
  const ordered = (ids: Set<string>) => [...ids].sort((a, b) => categoryLabel(a).localeCompare(categoryLabel(b)));
  return [...ordered(base).map(chip), ...ordered(community).map(chip)];
}

export function inCategory(entry: CatalogEntry, category: string | null): boolean {
  return category === null || (entry.categories ?? []).some((each) => each.id === category);
}

/** True when an entry matches every word of the search, in its name, author or description. */
export function matchesQuery(entry: CatalogEntry, query: string): boolean {
  const words = query.toLocaleLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return true;
  const text = [entry.name, entry.author ?? '', entry.description ?? ''].join(' ').toLocaleLowerCase();
  return words.every((word) => text.includes(word));
}

/**
 * The catalog entry that provides a required framework, for a link from "Needs". The core's
 * fallback rule (`framework_catalog_entry` in `catalog_install.rs`): the entry's id is the
 * framework's id, optionally followed by a number (`skse`, `skse64`), or its name is the
 * framework's name, ignoring case. Two candidates give no link rather than a guess. The core also
 * honours an entry's `provides_framework`, which the listing does not carry; an install plan's
 * `catalogEntry` is the core's exact answer and wins where there is one.
 */
export function frameworkEntry(
  entries: readonly CatalogEntry[],
  requirement: Pick<CatalogRequirement, 'framework' | 'name'>,
  excludeId?: string,
): CatalogEntry | null {
  const id = requirement.framework.toLowerCase();
  const name = requirement.name.toLowerCase();
  const candidates = entries.filter((entry) => {
    if (entry.id === excludeId) return false;
    const entryId = entry.id.toLowerCase();
    const numbered = entryId.startsWith(id) && /^\d*$/.test(entryId.slice(id.length));
    return numbered || entry.name.toLowerCase() === name;
  });
  return candidates.length === 1 ? candidates[0] : null;
}
