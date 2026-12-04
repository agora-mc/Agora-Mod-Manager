/**
 * Which pack installed each file of an instance (MASTER_SPEC §34.7, design §4).
 *
 * A member's baseline path is like `mods/sodium.jar`, and a row in the content
 * list knows its own type and its file name. The index keys on the folder
 * directly above the file name, so a config file never answers for a mod that
 * happens to share its name, and a data pack inside a world folder still
 * matches: `saves/World/datapacks/x.zip` is under `datapacks`.
 */

import type { PackMember } from '@/lib/tauri';
import { memberTitle } from './packReview';

/** The content folder each list shows, as the game spells it. */
const FOLDER_OF_CONTENT_TYPE: Record<string, string> = {
  mod: 'mods',
  resourcepack: 'resourcepacks',
  shader: 'shaderpacks',
  datapack: 'datapacks',
};

/** A disabled file is the same file: `sodium.jar.disabled` is `sodium.jar`, in any case. */
function fileNameKey(filename: string): string {
  return filename.replace(/\.disabled$/i, '').toLocaleLowerCase();
}

function folderKey(path: string): string | null {
  const parts = path.split('/').filter((part) => part !== '');
  if (parts.length < 2) return null;
  return `${parts[parts.length - 2].toLocaleLowerCase()}/${fileNameKey(parts[parts.length - 1])}`;
}

/**
 * `<folder>/<file>` (lowercased) to the name of the pack that installed it.
 *
 * When two packs claim one file the later one owns it: that is the pack whose
 * change put the file there.
 */
export function packOwnerByFile(members: readonly PackMember[]): Map<string, string> {
  const owners = new Map<string, string>();
  for (const member of members) {
    const name = memberTitle(member);
    for (const file of member.baseline) {
      const key = folderKey(file.path);
      if (key) owners.set(key, name);
    }
  }
  return owners;
}

/** The pack that installed a row's file, or null when the player owns the row. */
export function packOwnerOf(owners: Map<string, string>, contentType: string, filename: string): string | null {
  const folder = FOLDER_OF_CONTENT_TYPE[contentType];
  if (!folder) return null;
  return owners.get(`${folder}/${fileNameKey(filename)}`) ?? null;
}

/** Each pack's name once, in the order the packs were added. */
export function packNames(members: readonly PackMember[]): string[] {
  return [...new Set(members.map((member) => memberTitle(member)))];
}
