/**
 * Opening one item's card in the Library from elsewhere: a picker row's "View in library" button,
 * today.
 *
 * The Library page belongs to a game's tab, so it mounts after the request is made. The request is
 * held here until it does, and is taken once, so the next visit to the Library does not scroll and
 * ring the same card again. It is not part of the destination: this app keeps destinations in
 * `history.state` and has no query string, and a highlight is a passing answer to a click, not a
 * place to come back to.
 */

let pending: { gameId: string; itemId: string } | null = null;

/** Ask `gameId`'s Library page to show `itemId`. An empty id asks for nothing. */
export function requestLibraryItem(gameId: string, itemId: string): void {
  if (gameId === '' || itemId === '') return;
  pending = { gameId, itemId };
}

/** The item `gameId`'s Library page was asked for, without taking it (a mount's first render). */
export function peekLibraryItemRequest(gameId: string): string | null {
  return pending !== null && pending.gameId === gameId ? pending.itemId : null;
}

/** Take the request for `gameId`, if there is one. A request for another game is left alone. */
export function takeLibraryItemRequest(gameId: string): string | null {
  if (pending === null || pending.gameId !== gameId) return null;
  const itemId = pending.itemId;
  pending = null;
  return itemId;
}
