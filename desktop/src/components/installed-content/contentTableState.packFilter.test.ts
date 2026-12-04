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

const OWNER: Record<string, string> = {
  'sodium.jar': 'Fabulously Optimized',
  'combat.jar': 'Better Combat Kit',
};
const ownerOf = (entry: InstalledContentRow) => OWNER[entry.filename] ?? null;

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
    expect(names(filterInstalledContent(ROWS, filters('all'), ownerOf)))
      .toEqual(['Sodium', 'Better Combat', 'JourneyMap']);
  });

  it('shows only the rows no pack owns on Yours', () => {
    expect(names(filterInstalledContent(ROWS, filters('yours'), ownerOf))).toEqual(['JourneyMap']);
  });

  it('shows only one pack’s rows when a pack is chosen', () => {
    expect(names(filterInstalledContent(ROWS, filters('Fabulously Optimized'), ownerOf))).toEqual(['Sodium']);
  });

  it('combines with the text filter', () => {
    const searched = searchInstalledContent(ROWS, 'combat');
    expect(names(filterInstalledContent(searched, filters('all'), ownerOf))).toEqual(['Better Combat']);
    expect(filterInstalledContent(searched, filters('Fabulously Optimized'), ownerOf)).toEqual([]);
    expect(names(filterInstalledContent(searched, filters('Better Combat Kit'), ownerOf))).toEqual(['Better Combat']);
  });

  it('combines with the other filters', () => {
    const disabled = { ...SODIUM, key: 'mod:sodium.jar:off', enabled: false };
    const rows = [disabled, COMBAT];
    expect(names(filterInstalledContent(rows, filters('Fabulously Optimized', { enabled: 'enabled' }), ownerOf)))
      .toEqual([]);
    expect(names(filterInstalledContent(rows, filters('Fabulously Optimized', { enabled: 'disabled' }), ownerOf)))
      .toEqual(['Sodium']);
  });
});
