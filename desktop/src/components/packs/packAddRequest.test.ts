import { describe, expect, it } from 'vitest';
import { packAddRequest } from './packAddRequest';

const item = (download_strategy: string, extra: Partial<Parameters<typeof packAddRequest>[0]> = {}) => ({
  id: 'cozy',
  download_strategy,
  source_identifier: 'cozy',
  sha256: null,
  modrinth_id: null,
  ...extra,
});

describe('packAddRequest', () => {
  it('merges a curated recipe and a pinned content-source pack through the catalog', () => {
    expect(packAddRequest(item('curated_pack'))).toEqual({ operation: { kind: 'addCatalog', catalog: 'cozy' } });
    expect(packAddRequest(item('provider_pack', { source_identifier: 'modrinth:cozy@v1', sha256: 'a'.repeat(64) })))
      .toEqual({ operation: { kind: 'addCatalog', catalog: 'cozy' } });
  });

  it('merges a Modrinth project from Browse as its newest release', () => {
    expect(packAddRequest(item('modrinth_id', { id: 'AbCd', source_identifier: 'AbCd', sha256: '' })))
      .toEqual({ operation: { kind: 'addProvider', provider: 'modrinth', project: 'AbCd' } });
  });

  it('does not offer a catalog .mrpack whose pinned hash the merge cannot check', () => {
    expect(packAddRequest(item('modrinth_id', { sha256: 'b'.repeat(64) }))).toBeNull();
  });

  it('merges a Technic pack by its slug', () => {
    expect(packAddRequest(item('technic_pack', { id: 'technic:tekkit', source_identifier: 'https://x/tekkit.zip' })))
      .toEqual({ operation: { kind: 'addProvider', provider: 'technic', project: 'tekkit' } });
    expect(packAddRequest(item('technic_pack', { id: 'tekkit' }))).toBeNull();
  });

  it('offers nothing for a source it cannot merge', () => {
    for (const strategy of ['github_release', 'direct_hash', 'manual_link', '']) {
      expect(packAddRequest(item(strategy))).toBeNull();
    }
  });
});
