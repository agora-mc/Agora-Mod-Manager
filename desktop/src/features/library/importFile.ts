/**
 * Importing an archive or a folder into the library, including the one refusal a person can
 * answer. An entry whose name a disk cannot hold refuses the whole import and the core names every
 * one of them; everything else in the archive can still be stored.
 *
 * The Library page and an instance's Content tab both import through here, so the question, its
 * wording and the retry are one implementation rather than two that drift apart.
 */

import type { ConfirmOptions } from '@/components/ui/confirm';
import { addToStore, type StoreAdded } from '@/features/games/content/api';
import { isGamesError } from '@/features/games/shared/types';

/** What an import did, or why it stored nothing. */
export interface ImportAttempt {
  /** The store's reply, or `null` when the person chose to store none of it. */
  added: StoreAdded | null;
  /** The core's own sentence for a refusal the person did not override. */
  declined: string | null;
}

/**
 * Ask the person for a file and import it. `ask` is the app's confirm dialog (`useConfirm()`), so
 * the question is the same dialog the rest of the app uses. A refusal that is not about file names
 * is thrown: only the one refusal a person can answer is answered here.
 */
export async function importIntoLibrary(
  sourcePath: string,
  gameId: string | null,
  what: 'archive' | 'folder',
  ask: (options: ConfirmOptions) => Promise<boolean>,
): Promise<ImportAttempt> {
  try {
    return { added: await addToStore(sourcePath, null, gameId), declined: null };
  } catch (error) {
    if (!(isGamesError(error) && error.code === 'UNWRITABLE_NAMES')) throw error;
    const importAnyway = await ask({
      title: `Add this ${what} without the files Windows cannot name?`,
      body: `${error.message}\n\nEverything else in it will be stored.`,
      confirmLabel: 'Add without them',
    });
    if (!importAnyway) return { added: null, declined: error.message };
    return { added: await addToStore(sourcePath, null, gameId, true), declined: null };
  }
}
