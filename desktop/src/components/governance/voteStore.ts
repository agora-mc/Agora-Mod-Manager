/**
 * The user's own votes, as far as this session has learned them, shared by every vote box.
 *
 * Reading a vote is a GitHub call (`get_item_vote` reads the reactions on the item's vote issue),
 * so a Browse page must not ask once per card. A card learns its vote on the first press, the mod
 * page learns it when it opens, and both write it here: a card and the mod page then show the
 * same arrow pressed for the rest of the session. Nothing here is persisted; a restart asks again.
 */

import { useSyncExternalStore } from 'react';
import type { ItemVoteState } from '@/lib/tauri';

const votes = new Map<string, ItemVoteState>();
const listeners = new Set<() => void>();

function emit() {
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** The vote this session last saw for an item, or `undefined` when it has not asked yet. */
export function cachedVote(itemId: string): ItemVoteState | undefined {
  return votes.get(itemId);
}

/** Record what GitHub said the user's vote on an item is. */
export function rememberVote(itemId: string, state: ItemVoteState): void {
  const current = votes.get(itemId);
  if (current && current.vote === state.vote && current.conflicted === state.conflicted) return;
  votes.set(itemId, state);
  emit();
}

/** Forget every vote (tests, and a GitHub sign-out). */
export function forgetVotes(): void {
  if (votes.size === 0) return;
  votes.clear();
  emit();
}

/** The cached vote for one item, re-rendering when any box learns a new one. */
export function useCachedVote(itemId: string): ItemVoteState | undefined {
  return useSyncExternalStore(subscribe, () => votes.get(itemId), () => undefined);
}

const VOTE_EXPLAINER_KEY = 'agora-vote-explainer-acknowledged';

/** Whether the user has seen "Votes are public" (asked once, before the first vote ever). */
export function voteExplainerAcknowledged(): boolean {
  try {
    return window.localStorage.getItem(VOTE_EXPLAINER_KEY) === '1';
  } catch {
    return false;
  }
}

export function acknowledgeVoteExplainer(): void {
  try {
    window.localStorage.setItem(VOTE_EXPLAINER_KEY, '1');
  } catch {
    // Storage unavailable: the explainer simply shows again next time.
  }
}
