import { describe, expect, it } from 'vitest';
import type { InstalledContentRow } from '../../lib/tauri';
import { filterInstalledContent, searchInstalledContent } from './contentTableState';
import type { ContentFilters } from './types';

function row(filename: string, displayName: string): InstalledContentRow {
  return {
    key: `mod:${filename}`,
    filename,
    display_name: displayName,
    version: '1.0.0',
    content_type: 'mod',
    enabled: true,
    installed_at: '2026-01-01T00:00:00Z',
    source: 'modrinth',
    source_label: 'Modrinth',
    pack_managed: false,
    installed_as_dependency: false,
    update_pinned: false,
    source_url: null,
    registry_id: null,
    modrinth_id: null,
    mod_jar_id: null,
    loader_mod_id: null,
    size_bytes: 1024,
    file_present: true,
    file_state: 'ok',
    resolved_path: `mods/${filename}`,
    author: 'Author',
    categories: [],
    icon_url: null,
    curation_status: 'unknown',
    agora_score: null,
    modrinth_downloads: null,
    metadata_status: 'unavailable',
  };
}

const SODIUM = row('sodium.jar', 'Sodium');
const COMBAT = row('combat.jar', 'Better Combat');
const JOURNEYMAP = row('journeymap.jar', 'JourneyMap');
const ROWS = [SODIUM, COMBAT, JOURNEYMAP];

/** The members claiming each file, as the page reads them from the packs. */
const CLAIMANTS: Record<string, string[]> = {
  'sodium.jar': ['fabulously-optimized'],
  'combat.jar': ['kit-1'],
};
const claimantsOf = (entry: InstalledContentRow) => CLAIMANTS[entry.filename] ?? [];

const filters = (pack: string, overrides: Partial<ContentFilters> = {}): ContentFilters => ({
  categories: [],
  curation: 'all',
  source: 'all',
  enabled: 'all',
  pack,
  ...overrides,
});

const names = (rows: InstalledContentRow[]) => rows.map((entry) => entry.display_name);

describe('the Pack filter', () => {
  it('shows every row on All', () => {
    expect(names(filterInstalledContent(ROWS, filters('all'), claimantsOf)))
      .toEqual(['Sodium', 'Better Combat', 'JourneyMap']);
  });

  it('shows only the rows no pack claims on Yours', () => {
    expect(names(filterInstalledContent(ROWS, filters('yours'), claimantsOf))).toEqual(['JourneyMap']);
  });

  it('shows a row whose claimants include the chosen member', () => {
    expect(names(filterInstalledContent(ROWS, filters('fabulously-optimized'), claimantsOf))).toEqual(['Sodium']);
    expect(names(filterInstalledContent(ROWS, filters('kit-1'), claimantsOf))).toEqual(['Better Combat']);
  });

  it('shows a file two packs claim under each of them', () => {
    const shared = (entry: InstalledContentRow) => entry.filename === 'sodium.jar'
      ? ['fabulously-optimized', 'kit-1']
      : claimantsOf(entry);
    expect(names(filterInstalledContent([SODIUM], filters('fabulously-optimized'), shared))).toEqual(['Sodium']);
    expect(names(filterInstalledContent([SODIUM], filters('kit-1'), shared))).toEqual(['Sodium']);
  });

  it('does not treat a pack titled Yours as the player’s own rows', () => {
    const cozy = row('cozy.jar', 'Cozy');
    const claimedByYours = () => ['yours-pack'];
    expect(filterInstalledContent([cozy], filters('yours'), claimedByYours)).toEqual([]);
    expect(names(filterInstalledContent([cozy], filters('yours-pack'), claimedByYours))).toEqual(['Cozy']);
  });

  it('combines with the text filter', () => {
    const searched = searchInstalledContent(ROWS, 'combat');
    expect(names(filterInstalledContent(searched, filters('all'), claimantsOf))).toEqual(['Better Combat']);
    expect(filterInstalledContent(searched, filters('fabulously-optimized'), claimantsOf)).toEqual([]);
    expect(names(filterInstalledContent(searched, filters('kit-1'), claimantsOf))).toEqual(['Better Combat']);
  });

  it('combines with the other filters', () => {
    const disabled = { ...SODIUM, key: 'mod:sodium.jar:off', enabled: false };
    const rows = [disabled, COMBAT];
    expect(names(filterInstalledContent(rows, filters('fabulously-optimized', { enabled: 'enabled' }), claimantsOf)))
      .toEqual([]);
    expect(names(filterInstalledContent(rows, filters('fabulously-optimized', { enabled: 'disabled' }), claimantsOf)))
      .toEqual(['Sodium']);
  });
});
