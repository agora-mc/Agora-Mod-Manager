import { describe, expect, it } from 'vitest';
import type { PackMember } from '../../lib/tauri';
import {
  ownerChip,
  ownerChipTitle,
  packClaimantsOf,
  packClaimsByFile,
  packFilterOptions,
} from './packOwnership';

function member(id: string, name: string, paths: string[], version = '1.0.0'): PackMember {
  return {
    member_id: id,
    role: 'merged',
    kit: false,
    source: { provider: 'modrinth', project: id, display_name: name },
    revision: { version_id: `v-${version}`, version_number: version, archive_sha256: null },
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

const names = (claimants: { name: string }[]) => claimants.map((claimant) => claimant.name);
const ids = (claimants: { memberId: string }[]) => claimants.map((claimant) => claimant.memberId);

describe('packOwnership', () => {
  const claims = packClaimsByFile([BASE]);

  it('finds the pack that installed a mod from the whole path of the row', () => {
    expect(names(packClaimantsOf(claims, 'mod', 'sodium.jar'))).toEqual(['Fabulously Optimized']);
  });

  it('treats a disabled file as the same file, in any case', () => {
    expect(names(packClaimantsOf(claims, 'mod', 'sodium.jar.disabled'))).toEqual(['Fabulously Optimized']);
    expect(names(packClaimantsOf(claims, 'mod', 'SODIUM.JAR'))).toEqual(['Fabulously Optimized']);
  });

  it('never matches a file that lives in another folder', () => {
    // The pack ships a config of that name, not a mod of that name.
    expect(packClaimantsOf(claims, 'mod', 'sodium.json')).toEqual([]);
    expect(packClaimantsOf(claims, 'resourcepack', 'sodium.jar')).toEqual([]);
  });

  it('never matches a file nested somewhere else that happens to sit under that folder name', () => {
    // A pack's own folder named `mods` is not the instance's `mods` folder.
    const nested = member('nested', 'Nested Pack', [
      'config/example/mods/shared.jar',
      'config/mods/shared.jar',
      'mods/shared.jar',
    ]);
    expect(names(packClaimantsOf(packClaimsByFile([nested]), 'mod', 'shared.jar'))).toEqual(['Nested Pack']);
    const elsewhere = member('elsewhere', 'Elsewhere Pack', ['config/example/mods/other.jar']);
    expect(packClaimantsOf(packClaimsByFile([elsewhere]), 'mod', 'other.jar')).toEqual([]);
  });

  it('knows a data pack inside a world folder', () => {
    expect(names(packClaimantsOf(claims, 'datapack', 'veinminer.zip'))).toEqual(['Fabulously Optimized']);
  });

  it('leaves a mod the player installed with no pack', () => {
    expect(packClaimantsOf(claims, 'mod', 'journeymap.jar')).toEqual([]);
  });

  it('returns every pack claiming one file, in the order the packs were added', () => {
    const kit = member('kit', 'Better Combat Kit', ['mods/sodium.jar']);
    const shared = packClaimsByFile([BASE, kit]);
    expect(ids(packClaimantsOf(shared, 'mod', 'sodium.jar'))).toEqual(['fabulously-optimized', 'kit']);
  });

  it('lists a claimant once however many of its files claim the row', () => {
    const both = member('both', 'Two Ways', ['datapacks/x.zip', 'saves/World/datapacks/x.zip']);
    expect(ids(packClaimantsOf(packClaimsByFile([both]), 'datapack', 'x.zip'))).toEqual(['both']);
  });
});

describe('the owner chip', () => {
  const kit = member('kit', 'Better Combat Kit', ['mods/sodium.jar']);
  const shared = packClaimsByFile([BASE, kit]);

  it('names the first pack and counts the rest', () => {
    expect(ownerChip(packClaimantsOf(shared, 'mod', 'sodium.jar'))).toBe('Fabulously Optimized +1');
    const third = member('third', 'Third Pack', ['mods/sodium.jar']);
    expect(ownerChip(packClaimantsOf(packClaimsByFile([BASE, kit, third]), 'mod', 'sodium.jar')))
      .toBe('Fabulously Optimized +2');
  });

  it('keeps the one-pack wording about removing it', () => {
    expect(ownerChipTitle(packClaimantsOf(packClaimsByFile([BASE]), 'mod', 'sodium.jar')))
      .toBe('Installed by Fabulously Optimized. Removing that pack removes this unless you keep it.');
  });

  it('says a shared file stays until every pack claiming it is removed', () => {
    expect(ownerChipTitle(packClaimantsOf(shared, 'mod', 'sodium.jar')))
      .toBe('Installed by Fabulously Optimized and Better Combat Kit. This file stays until you remove every one of them.');
  });

  it('has no chip for a row no pack claims', () => {
    expect(ownerChip([])).toBeNull();
    expect(ownerChipTitle([])).toBeNull();
  });
});

describe('the Pack filter options', () => {
  it('uses the member id as the value, never the pack title', () => {
    expect(packFilterOptions([BASE])).toEqual([
      { value: 'fabulously-optimized', label: 'Fabulously Optimized' },
    ]);
  });

  it('gives a pack titled Yours its own id rather than the Yours option', () => {
    expect(packFilterOptions([member('yours-pack', 'Yours', ['mods/cozy.jar'])])).toEqual([
      { value: 'yours-pack', label: 'Yours' },
    ]);
  });

  it('tells two packs of one title apart by version', () => {
    const options = packFilterOptions([
      member('kit-1', 'Cozy Kit', ['mods/a.jar'], '1.0.0'),
      member('kit-2', 'Cozy Kit', ['mods/b.jar'], '2.0.0'),
    ]);
    expect(options).toEqual([
      { value: 'kit-1', label: 'Cozy Kit (1.0.0)' },
      { value: 'kit-2', label: 'Cozy Kit (2.0.0)' },
    ]);
  });
});
