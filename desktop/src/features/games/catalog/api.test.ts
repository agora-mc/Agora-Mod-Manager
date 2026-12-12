import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { installCatalogEntry, listCatalogEntries, lookupManualDownload } from './api';

function fixture(name: string): unknown {
  return JSON.parse(readFileSync(resolve(process.cwd(), 'src/features/games/catalog/fixtures', name), 'utf8'));
}

beforeEach(() => {
  invokeMock.mockReset();
});

describe('listCatalogEntries', () => {
  it('accepts the listing the desktop command really sends (fixtures/catalog-listing.json, pinned by a Rust test)', async () => {
    const reply = fixture('catalog-listing.json');
    invokeMock.mockResolvedValueOnce(reply);
    // Every field the command sends is kept; fields an older build leaves out get defaults.
    await expect(listCatalogEntries('skyrim-se')).resolves.toMatchObject(reply as object);
  });

  it('fills in the vote, category and date fields when the reply leaves them out', async () => {
    invokeMock.mockResolvedValueOnce({
      entries: [{ id: 'skyui', name: 'SkyUI', compatibility: [], upvotes: 4, downvotes: 1, categories: [{ id: 'ui' }, 7] }],
      instances: [],
    });
    const listing = await listCatalogEntries('skyrim-se');
    expect(listing.entries[0]).toMatchObject({
      upvotes: 4,
      downvotes: 1,
      netScore: 3,
      isImmune: false,
      voteIssueNumber: null,
      curatorNote: null,
      categories: [{ id: 'ui', community: false }],
      dateAdded: null,
      contentType: 'mod',
    });
  });

  it('rejects a listing whose entries carry no compatibility list rather than showing them', async () => {
    invokeMock.mockResolvedValueOnce({ entries: [{ id: 'skyui', name: 'SkyUI' }], instances: [] });
    await expect(listCatalogEntries('skyrim-se')).rejects.toThrow('games_catalog_list did not return a catalog.');
  });

  it('rejects a reply that is not a listing at all', async () => {
    invokeMock.mockResolvedValueOnce([]);
    await expect(listCatalogEntries('skyrim-se')).rejects.toThrow('games_catalog_list did not return a catalog.');
  });
});

describe('installCatalogEntry', () => {
  const request = {
    gameId: 'skyrim-se',
    instanceId: 'sky-1',
    entryId: 'skyui',
    installAnyway: false,
    allowMissingFrameworks: false,
    dryRun: true,
  };

  it('accepts a manual-download question, which carries no plan', async () => {
    const reply = {
      state: 'manual_download',
      itemId: 'skyui',
      itemName: 'SkyUI',
      pageUrl: 'https://example.invalid/skyui',
      asset: 'SkyUI_5_2_SE',
      hint: null,
    };
    invokeMock.mockResolvedValueOnce(reply);
    await expect(installCatalogEntry(request)).resolves.toEqual(reply);
  });

  it('rejects a dry run with no unmet-framework list rather than reading it as none unmet', async () => {
    invokeMock.mockResolvedValueOnce({ state: 'dry_run', itemId: 'skyui', itemName: 'SkyUI' });
    await expect(installCatalogEntry(request)).rejects.toThrow('games_catalog_install did not return an install result.');
  });
});

describe('lookupManualDownload', () => {
  it('accepts the offer the desktop command really sends (fixtures/manual-download-found.json, pinned by a Rust test)', async () => {
    const reply = fixture('manual-download-found.json');
    invokeMock.mockResolvedValueOnce(reply);
    await expect(lookupManualDownload({ gameId: 'skyrim-se', instanceId: 'inst-1', entryId: 'skse' })).resolves.toEqual(reply);
    expect(invokeMock).toHaveBeenCalledWith('games_catalog_manual_download_lookup', {
      request: { gameId: 'skyrim-se', instanceId: 'inst-1', entryId: 'skse' },
    });
  });

  it('reads no file yet as nothing found', async () => {
    invokeMock.mockResolvedValueOnce(null);
    await expect(lookupManualDownload({ gameId: 'skyrim-se', instanceId: 'inst-1', entryId: 'skse' })).resolves.toBeNull();
  });

  it('rejects a reply that names no path rather than offering an install with none', async () => {
    invokeMock.mockResolvedValueOnce({ fileName: 'SKSE64-30379-2-3-1.7z', size: 10 });
    await expect(lookupManualDownload({ gameId: 'skyrim-se', instanceId: 'inst-1', entryId: 'skse' })).rejects.toThrow(
      'games_catalog_manual_download_lookup did not return a file.',
    );
  });
});
