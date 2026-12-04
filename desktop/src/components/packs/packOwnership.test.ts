import { describe, expect, it } from 'vitest';
import type { PackMember } from '../../lib/tauri';
import { packNames, packOwnerByFile, packOwnerOf } from './packOwnership';

function member(id: string, name: string, paths: string[]): PackMember {
  return {
    member_id: id,
    role: 'merged',
    kit: false,
    source: { provider: 'modrinth', project: id, display_name: name },
    revision: { version_id: 'v1', version_number: '1.0.0', archive_sha256: null },
    pins: { minecraft: '1.21.1', loader: 'fabric', loader_version: '0.16.9' },
    adapted_to: null,
    installed_at: '2026-10-01T10:00:00Z',
    baseline: paths.map((path) => ({ path, sha256: 'a'.repeat(64), size: 10 })),
  };
}

const BASE = member('fabulously-optimized', 'Fabulously Optimized', [
  'mods/sodium.jar',
  'config/sodium.json',
  'saves/World/datapacks/veinminer.zip',
]);

describe('packOwnership', () => {
  const owners = packOwnerByFile([BASE]);

  it('finds the pack that installed a mod from the row it owns', () => {
    expect(packOwnerOf(owners, 'mod', 'sodium.jar')).toBe('Fabulously Optimized');
  });

  it('treats a disabled file as the same file, in any case', () => {
    expect(packOwnerOf(owners, 'mod', 'sodium.jar.disabled')).toBe('Fabulously Optimized');
    expect(packOwnerOf(owners, 'mod', 'SODIUM.JAR')).toBe('Fabulously Optimized');
  });

  it('never matches a file that lives in another folder', () => {
    // The pack ships a config of that name, not a mod of that name.
    expect(packOwnerOf(owners, 'mod', 'sodium.json')).toBeNull();
    expect(packOwnerOf(owners, 'resourcepack', 'sodium.jar')).toBeNull();
  });

  it('knows a data pack inside a world folder', () => {
    expect(packOwnerOf(owners, 'datapack', 'veinminer.zip')).toBe('Fabulously Optimized');
  });

  it('leaves a mod the player installed with no pack', () => {
    expect(packOwnerOf(owners, 'mod', 'journeymap.jar')).toBeNull();
  });

  it('gives a file two packs claim to the one that claimed it last', () => {
    const kit = member('kit', 'Better Combat Kit', ['mods/sodium.jar']);
    const merged = packOwnerByFile([BASE, kit]);
    expect(packOwnerOf(merged, 'mod', 'sodium.jar')).toBe('Better Combat Kit');
  });

  it('names each pack once, in the order they were added', () => {
    const kit = member('kit', 'Better Combat Kit', ['mods/combat.jar']);
    expect(packNames([BASE, kit])).toEqual(['Fabulously Optimized', 'Better Combat Kit']);
    expect(packNames([BASE, BASE])).toEqual(['Fabulously Optimized']);
  });
});
