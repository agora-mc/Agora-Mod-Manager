import { afterEach, describe, expect, it } from 'vitest';
import type { CatalogEntry } from './api';
import {
  categoryChips,
  fitsInstance,
  frameworkEntry,
  inCategory,
  loadSort,
  saveSort,
  sortEntries,
  versionMatches,
} from './browseControls';

function entry(id: string, extra: Partial<CatalogEntry> = {}): CatalogEntry {
  return {
    id,
    name: id.toUpperCase(),
    author: null,
    description: null,
    downloadStrategy: 'github_release',
    status: 'ok',
    pageUrl: null,
    compatibility: [{ stores: ['steam'], gameVersions: ['1.6.1170'], requires: [], asset: null, downloadHint: null }],
    contentType: 'mod',
    upvotes: 0,
    downvotes: 0,
    netScore: 0,
    isImmune: false,
    voteIssueNumber: null,
    curatorNote: null,
    categories: [],
    dateAdded: null,
    ...extra,
  };
}

const withVersions = (stores: string[], gameVersions: string[]) =>
  entry('x', { compatibility: [{ stores, gameVersions, requires: [], asset: null, downloadHint: null }] });

describe('versionMatches (the core rule in catalog_install.rs)', () => {
  it('matches an exact version and nothing longer or shorter', () => {
    expect(versionMatches('1.6.1170', '1.6.1170')).toBe(true);
    expect(versionMatches('1.6.1170', '1.6.1170.0')).toBe(false);
    expect(versionMatches('1.6.1170', '1.6')).toBe(false);
    expect(versionMatches('1.6.1170', '1.6.1179')).toBe(false);
  });

  it('a trailing * covers the remaining components', () => {
    expect(versionMatches('1.7.*', '1.7.104.0')).toBe(true);
    expect(versionMatches('1.7.*', '1.7.104')).toBe(true);
    expect(versionMatches('1.7.*', '1.7')).toBe(false);
    expect(versionMatches('1.7.*', '1.8.0')).toBe(false);
    expect(versionMatches('*', '1.6.1170')).toBe(true);
  });

  it('a * that does not end the pattern matches exactly one component', () => {
    expect(versionMatches('1.*.1170', '1.6.1170')).toBe(true);
    expect(versionMatches('1.*.1170', '1.6.1179')).toBe(false);
    expect(versionMatches('1.*.1170', '1.6.0.1170')).toBe(false);
  });
});

describe('fitsInstance', () => {
  it('fits on the same store and a matching version', () => {
    expect(fitsInstance(withVersions(['steam'], ['1.6.1170']), { store: 'steam', version: '1.6.1170' })).toBe(true);
    expect(fitsInstance(withVersions(['steam', 'gog'], ['1.7.*']), { store: 'gog', version: '1.7.104.0' })).toBe(true);
  });

  it('does not fit another store, even with the right version', () => {
    expect(fitsInstance(withVersions(['steam'], ['1.6.1170']), { store: 'gog', version: '1.6.1170' })).toBe(false);
  });

  it('a wildcard not at the end still has to match the rest', () => {
    expect(fitsInstance(withVersions(['steam'], ['1.*.1170']), { store: 'steam', version: '1.6.1179' })).toBe(false);
  });

  it('an entry that lists no versions fits nothing (the install would refuse it too)', () => {
    expect(fitsInstance(withVersions(['steam'], []), { store: 'steam', version: '1.6.1170' })).toBe(false);
    expect(fitsInstance(entry('y', { compatibility: [] }), { store: 'steam', version: '1.6.1170' })).toBe(false);
  });

  it('an instance whose store or version is unknown fits nothing', () => {
    expect(fitsInstance(withVersions(['steam'], ['*']), { store: null, version: '1.6.1170' })).toBe(false);
    expect(fitsInstance(withVersions(['steam'], ['*']), { store: 'steam', version: null })).toBe(false);
  });
});

describe('sortEntries', () => {
  const a = entry('alpha', { netScore: 3, dateAdded: '2026-01-10' });
  const b = entry('bravo', { netScore: 9, dateAdded: null });
  const c = entry('charlie', { netScore: 3, dateAdded: '2026-11-02' });
  const ids = (list: CatalogEntry[]) => list.map((each) => each.id);

  it('Best: net score, highest first, ties by name', () => {
    expect(ids(sortEntries([a, b, c], 'best'))).toEqual(['bravo', 'alpha', 'charlie']);
  });

  it('Newest: date added, newest first, undated last', () => {
    expect(ids(sortEntries([a, b, c], 'newest'))).toEqual(['charlie', 'alpha', 'bravo']);
  });

  it('Name: alphabetical', () => {
    expect(ids(sortEntries([c, b, a], 'name'))).toEqual(['alpha', 'bravo', 'charlie']);
  });

  it('does not reorder the list it was given', () => {
    const list = [c, b, a];
    sortEntries(list, 'name');
    expect(ids(list)).toEqual(['charlie', 'bravo', 'alpha']);
  });
});

describe('the sort is remembered per game', () => {
  afterEach(() => localStorage.clear());

  it('defaults to Best, and keeps each game its own', () => {
    expect(loadSort('skyrim-se')).toBe('best');
    saveSort('skyrim-se', 'newest');
    expect(loadSort('skyrim-se')).toBe('newest');
    expect(loadSort('fallout-4')).toBe('best');
    expect(localStorage.getItem('browse_sort')).toBeNull();
  });

  it('ignores a value it does not know', () => {
    localStorage.setItem('browse_sort:skyrim-se', 'velocity');
    expect(loadSort('skyrim-se')).toBe('best');
  });
});

describe('categories', () => {
  const ui = entry('skyui', { categories: [{ id: 'user-interface', community: false }, { id: 'menus', community: true }] });
  const fix = entry('ussep', { categories: [{ id: 'bug-fixes', community: false }, { id: 'user-interface', community: true }] });

  it('one chip each, the curators’ first, then the community’s', () => {
    expect(categoryChips([ui, fix]).map((chip) => chip.id)).toEqual(['bug-fixes', 'user-interface', 'menus']);
    expect(categoryChips([ui]).find((chip) => chip.id === 'user-interface')?.label).toBe('user interface');
  });

  it('filters by any of an entry’s categories', () => {
    expect(inCategory(ui, 'menus')).toBe(true);
    expect(inCategory(fix, 'menus')).toBe(false);
    expect(inCategory(fix, null)).toBe(true);
  });
});

describe('frameworkEntry (the core fallback rule)', () => {
  const skse = entry('skse64', { name: 'SKSE64' });
  const address = entry('address-library', { name: 'Address Library for SKSE Plugins' });

  it('finds the entry by id, or id plus a number', () => {
    expect(frameworkEntry([skse, address], { framework: 'skse', name: 'Skyrim Script Extender' })?.id).toBe('skse64');
  });

  it('finds the entry by name, ignoring case', () => {
    expect(frameworkEntry([skse, address], { framework: 'addr', name: 'address library for skse plugins' })?.id).toBe('address-library');
  });

  it('gives no link for two candidates, or for the entry itself', () => {
    const twin = entry('skse', { name: 'SKSE' });
    expect(frameworkEntry([skse, twin], { framework: 'skse', name: 'x' })).toBeNull();
    expect(frameworkEntry([skse], { framework: 'skse', name: 'x' }, 'skse64')).toBeNull();
  });
});
