/** How a catalog entry is described on its card and its page, in a player's words. */

import { runtimeText } from '../instances/instanceIdentity';
import type { CatalogEntry, CatalogRequirement } from './api';
import { pageHost } from './ManualDownloadDialog';

/** Where an entry's file comes from: "Downloads from GitHub", "You download it from nexusmods.com". */
export function sourceText(entry: CatalogEntry): string {
  return entry.downloadStrategy === 'github_release'
    ? 'Downloads from GitHub'
    : entry.downloadStrategy === 'manual_link'
      ? `You download it from ${entry.pageUrl ? pageHost(entry.pageUrl) : 'its page'}`
      : 'Direct download';
}

/** The card's subtitle: the author, then where the file comes from. */
export function bylineText(entry: CatalogEntry): string {
  const from = sourceText(entry);
  return entry.author ? `by ${entry.author} · ${from}` : from;
}

/** A version pattern as a player reads it: `1.6.*` is "1.6.x", a lone `*` is "any version". */
export function versionText(pattern: string): string {
  if (pattern === '*') return 'any version';
  return pattern.replace(/\*/g, 'x');
}

/** The game versions an entry is for: "Steam 1.6.1170", one per store. */
export function fitsText(entry: CatalogEntry): string[] {
  const fits = entry.compatibility.flatMap((compat) => {
    const versions = compat.gameVersions.map(versionText).join(', ') || 'any version';
    const stores = compat.stores.length > 0 ? compat.stores : [null];
    return stores.map((store) => runtimeText(store, versions) ?? versions);
  });
  return [...new Set(fits)];
}

/** Every framework an entry needs, across its builds, once each. */
export function requirementsOf(entry: CatalogEntry): CatalogRequirement[] {
  const seen = new Map<string, CatalogRequirement>();
  for (const requirement of entry.compatibility.flatMap((compat) => compat.requires)) {
    const key = `${requirement.framework}\n${requirement.minVersion ?? ''}`;
    if (!seen.has(key)) seen.set(key, requirement);
  }
  return [...seen.values()];
}

/** "Skyrim Script Extender 2.2 or newer". */
export function requirementText(requirement: Pick<CatalogRequirement, 'name' | 'minVersion'>): string {
  return requirement.minVersion ? `${requirement.name} ${requirement.minVersion} or newer` : requirement.name;
}

/** The label of the primary button: Install, or "Get from nexusmods.com" for a page the player downloads from. */
export function getLabel(entry: CatalogEntry): string {
  return `Get from ${entry.pageUrl ? pageHost(entry.pageUrl) : 'the page'}`;
}
