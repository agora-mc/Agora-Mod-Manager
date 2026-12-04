/**
 * The one request that merges a pack found in the catalog or in Browse, from how
 * it is published (MASTER_SPEC §34.7). "Add a pack…" and Browse's "Add to an
 * instance" both use it, so a pack is never offered where its merge cannot work.
 */

import type { PackPlanRequest, RegistryItem } from '@/lib/tauri';

type PackItem = Pick<RegistryItem, 'id' | 'download_strategy' | 'source_identifier' | 'sha256' | 'modrinth_id'>;

/** The request that merges this pack into an instance, or null when Agora cannot merge it. */
export function packAddRequest(item: PackItem): PackPlanRequest | null {
  switch (item.download_strategy) {
    // A curated recipe, and a pack from a content source that the curators
    // pinned: the core checks the source still serves the reviewed plan.
    case 'curated_pack':
    case 'provider_pack':
      return { operation: { kind: 'addCatalog', catalog: item.id } };
    case 'modrinth_id': {
      // A catalog entry pins its .mrpack by hash, which the merge cannot check yet;
      // a Modrinth project seen in Browse pins nothing, so it merges the newest release.
      if (item.sha256?.trim()) return null;
      const project = (item.modrinth_id ?? item.source_identifier ?? '').trim();
      return project ? { operation: { kind: 'addProvider', provider: 'modrinth', project } } : null;
    }
    case 'technic_pack': {
      // Browse names a Technic pack `technic:<slug>`; the Technic provider takes the slug.
      if (!item.id.startsWith('technic:')) return null;
      const slug = item.id.slice('technic:'.length).trim();
      return slug ? { operation: { kind: 'addProvider', provider: 'technic', project: slug } } : null;
    }
    default:
      return null;
  }
}
