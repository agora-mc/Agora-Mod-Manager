/**
 * Which packs installed each file of an instance (MASTER_SPEC §34.7, design §4).
 *
 * A member's baseline path is a whole path (`mods/sodium.jar`), and a row in the
 * content list knows its own type and its file name. The index keeps the path a
 * row is listed under, so only the exact file a pack ships counts: a config of
 * the same name, or a copy nested in the pack's own folder, never claims a row.
 * A data pack still matches whether the pack ships it at the top of the instance
 * or inside one world's folder: the content list shows it either way.
 */

import type { PackMember } from '@/lib/tauri';
import { memberTitle, memberVersion } from './packReview';

/** A pack that ships a file. */
export interface PackClaimant {
  memberId: string;
  name: string;
}

/** The content folder each list shows, as the game spells it. */
const FOLDER_OF_CONTENT_TYPE: Record<string, string> = {
  mod: 'mods',
  resourcepack: 'resourcepacks',
  shader: 'shaderpacks',
  datapack: 'datapacks',
};

/** The folders of the instance a content list shows a row for. */
const CONTENT_FOLDERS = new Set(Object.values(FOLDER_OF_CONTENT_TYPE));

/** A disabled file is the same file: `sodium.jar.disabled` is `sodium.jar`, in any case. */
function fileNameKey(filename: string): string {
  return filename.replace(/\.disabled$/i, '').toLowerCase();
}

/**
 * The key a baseline path is indexed under, or null when it is not a file a
 * content list shows: `mods/<file>`, `resourcepacks/<file>`, `shaderpacks/<file>`,
 * `datapacks/<file>` or `saves/<world>/datapacks/<file>`.
 *
 * The world's name is dropped: a data pack inside a world is the same data pack
 * as one at the top, and the data pack list shows a single row for it.
 */
function pathKey(path: string): string | null {
  const parts = path.split('/').filter((part) => part !== '');
  if (parts.length < 2) return null;
  const file = fileNameKey(parts[parts.length - 1]);
  const folders = parts.slice(0, -1).map((part) => part.toLowerCase());
  if (folders.length === 1 && CONTENT_FOLDERS.has(folders[0])) {
    return `${folders[0]}/${file}`;
  }
  if (folders.length === 3 && folders[0] === 'saves' && folders[2] === 'datapacks') {
    return `datapacks/${file}`;
  }
  return null;
}

/**
 * `<folder>/<file>` to every pack that ships it, in the order the packs were
 * added.
 *
 * A file two packs ship is theirs together: removing one leaves it, because the
 * other still wants it there.
 */
export function packClaimsByFile(members: readonly PackMember[]): Map<string, PackClaimant[]> {
  const claims = new Map<string, PackClaimant[]>();
  for (const member of members) {
    const claimant: PackClaimant = { memberId: member.member_id, name: memberTitle(member) };
    for (const file of member.baseline) {
      const key = pathKey(file.path);
      if (!key) continue;
      const claiming = claims.get(key) ?? [];
      // One pack can ship the same data pack at the top and inside a world.
      if (!claiming.some((known) => known.memberId === claimant.memberId)) claiming.push(claimant);
      claims.set(key, claiming);
    }
  }
  return claims;
}

/** The packs claiming a row's file, or none when the row is the player's own. */
export function packClaimantsOf(
  claims: Map<string, PackClaimant[]>,
  contentType: string,
  filename: string,
): PackClaimant[] {
  const folder = FOLDER_OF_CONTENT_TYPE[contentType];
  if (!folder) return [];
  return claims.get(`${folder}/${fileNameKey(filename)}`) ?? [];
}

/** `A`, `A and B`, `A, B and C`. */
function joinNames(names: readonly string[]): string {
  if (names.length <= 1) return names[0] ?? '';
  return `${names.slice(0, -1).join(', ')} and ${names[names.length - 1]}`;
}

/** The chip over a row: the first pack's name, then how many others claim it too. */
export function ownerChip(claimants: readonly PackClaimant[]): string | null {
  const [first] = claimants;
  if (!first) return null;
  return claimants.length === 1 ? first.name : `${first.name} +${claimants.length - 1}`;
}

/** What the chip says in full: who ships the file, and what removing them does. */
export function ownerChipTitle(claimants: readonly PackClaimant[]): string | null {
  const [first] = claimants;
  if (!first) return null;
  if (claimants.length === 1) {
    return `Installed by ${first.name}. Removing that pack removes this unless you keep it.`;
  }
  return `Installed by ${joinNames(claimants.map((claimant) => claimant.name))}. This file stays until you remove every one of them.`;
}

/**
 * The Pack filter's options, in the order the packs were added.
 *
 * The value is the member's id, not its title: two packs can share a title, and
 * a pack titled "Yours" would otherwise be the option for the player's own mods.
 * Two packs of one title are told apart by version.
 */
export function packFilterOptions(members: readonly PackMember[]): { value: string; label: string }[] {
  const titles = new Map<string, number>();
  for (const member of members) {
    const title = memberTitle(member);
    titles.set(title, (titles.get(title) ?? 0) + 1);
  }
  return members.map((member) => {
    const title = memberTitle(member);
    if ((titles.get(title) ?? 0) === 1) return { value: member.member_id, label: title };
    return { value: member.member_id, label: `${title} (${memberVersion(member) ?? member.member_id})` };
  });
}
