/**
 * Voting on one catalog item: the rules the mod page always had, shared by every vote box.
 *
 * - Pressing the arrow you already chose takes the vote back; the other arrow switches it.
 * - The first vote ever asks first: a vote is a public GitHub reaction, posted as you.
 * - A press while a vote is on its way does nothing (a held key, a double click).
 * - A failed vote goes back to what GitHub says the vote is, and says why.
 *
 * Reading a vote is a GitHub call, so a vote box does not read it when it appears. The mod page
 * reads it when it opens (`load`); a Browse card reads it on its first press, and then votes only
 * if that changes something: a first press on the arrow you already chose says so instead of
 * taking the vote back, because the card could not show it until then. What either learns goes
 * into one session cache (`voteStore`), so the card and the mod page agree.
 *
 * Signed out, no vote thread, a protected item, or a failed call: the box says what happened and
 * what to do (`voteNoticeText`), never nothing.
 */

import { useCallback, useEffect, useRef, useState } from 'react';
import { showToast } from '@/components/Toast';
import { useConfirm } from '@/components/ui/confirm';
import {
  formatError,
  getAuthStatus,
  getGithubProfile,
  getGovernanceSummary,
  getItemVote,
  setItemVote,
  type ItemVote,
  type ItemVoteState,
} from '@/lib/tauri';
import {
  acknowledgeVoteExplainer,
  cachedVote,
  rememberVote,
  useCachedVote,
  voteExplainerAcknowledged,
} from './voteStore';

export interface VoteSubject {
  /** The id votes are cast on (a catalog item id, Minecraft's or another game's). */
  itemId: string;
  name: string;
  /** The published counts from the signed catalog. A vote changes them at the next catalog build. */
  upvotes: number;
  downvotes: number;
  /** Protected by the Agora team: takes no votes. */
  immune: boolean;
  /**
   * The vote thread (GitHub issue) number: a number when there is one, `null` when there is none,
   * `undefined` when the caller does not know, and the first press looks it up in the catalog on
   * this device.
   */
  voteIssueNumber?: number | null;
}

export type VoteNotice =
  | { kind: 'signed-out' }
  | { kind: 'no-thread' }
  | { kind: 'immune' }
  | { kind: 'already'; direction: ItemVote }
  | { kind: 'load-failed'; message: string }
  | { kind: 'vote-failed'; message: string };

/** What a notice tells the user: what happened, and what to do about it. */
export function voteNoticeText(notice: VoteNotice): string {
  switch (notice.kind) {
    case 'signed-out':
      return 'Sign in with GitHub in Settings to vote.';
    case 'no-thread':
      return 'Voting opens once this mod has a catalog vote thread.';
    case 'immune':
      return 'The Agora team protects this mod, so it doesn’t take votes.';
    case 'already':
      return `You already ${notice.direction === 'upvote' ? 'upvoted' : 'downvoted'} this. Press it again to take your vote back.`;
    case 'load-failed':
      return `Your vote couldn’t be loaded: ${notice.message} Try again in a moment.`;
    case 'vote-failed':
      return `Your vote didn’t go through: ${notice.message}`;
  }
}

export interface UseItemVoteOptions {
  /** Also show refusals (signed out, no thread, ...) as a toast. Cards have no room for a status line. */
  toastNotices?: boolean;
}

export interface ItemVoteControls {
  /** The user's vote as this session knows it, or `undefined` before anyone asked GitHub. */
  vote: ItemVoteState | undefined;
  /** A vote (or the read before it) is on its way. */
  pending: boolean;
  /** The last thing a press could not do, until the next press. */
  notice: VoteNotice | null;
  /** Read the vote from GitHub now (the mod page, on open). Resolves to the error text, if any. */
  load: () => Promise<string | null>;
  /** The press of one arrow. */
  press: (direction: ItemVote) => Promise<void>;
}

function selected(state: ItemVoteState | undefined, direction: ItemVote): boolean {
  return state !== undefined && !state.conflicted && state.vote === direction;
}

export function useItemVote(subject: VoteSubject, { toastNotices = false }: UseItemVoteOptions = {}): ItemVoteControls {
  const { confirm } = useConfirm();
  const vote = useCachedVote(subject.itemId);
  const [pending, setPending] = useState(false);
  const [notice, setNotice] = useState<VoteNotice | null>(null);
  // State lags a render behind, so a second press can arrive before `pending` does.
  const inFlight = useRef(false);
  // The item this hook is for now: a reply for the previous one must not land on this one.
  const current = useRef(subject.itemId);
  current.current = subject.itemId;
  useEffect(() => {
    setNotice(null);
  }, [subject.itemId]);

  const refuse = useCallback((next: VoteNotice) => {
    setNotice(next);
    if (toastNotices || next.kind === 'vote-failed') {
      showToast(voteNoticeText(next), next.kind === 'already' ? 'success' : 'error');
    }
  }, [toastNotices]);

  const load = useCallback(async (): Promise<string | null> => {
    const itemId = subject.itemId;
    try {
      const state = await getItemVote(itemId);
      rememberVote(itemId, state);
      return null;
    } catch (error) {
      return formatError(error);
    }
  }, [subject.itemId]);

  const castVote = async (direction: ItemVote) => {
    const itemId = subject.itemId;
    setNotice(null);
    if (subject.immune) {
      refuse({ kind: 'immune' });
      return;
    }
    let state = cachedVote(itemId);
    // Not read yet: this is a card's first press. Ask in order, cheapest first: whether there is a
    // GitHub sign-in at all, whether the item has a thread to vote on, then the vote itself.
    if (state === undefined) {
      setPending(true);
      try {
        if (!(await getAuthStatus().catch(() => false))) {
          refuse({ kind: 'signed-out' });
          return;
        }
        const thread = subject.voteIssueNumber !== undefined
          ? subject.voteIssueNumber
          : (await getGovernanceSummary(itemId).catch(() => null))?.vote_issue_number ?? null;
        if (thread === null) {
          refuse({ kind: 'no-thread' });
          return;
        }
        try {
          state = await getItemVote(itemId);
        } catch (error) {
          refuse({ kind: 'load-failed', message: formatError(error) });
          return;
        }
        rememberVote(itemId, state);
        if (current.current !== itemId) return;
        if (selected(state, direction)) {
          refuse({ kind: 'already', direction });
          return;
        }
      } finally {
        setPending(false);
      }
    }
    const previous = state;
    const desired = selected(previous, direction) ? null : direction;
    // The first vote ever explains that it is public; removing a vote does not need it.
    if (desired !== null && !voteExplainerAcknowledged()) {
      setPending(true);
      let login: string | null = null;
      try {
        login = (await getGithubProfile())?.login ?? null;
      } catch {
        login = null;
      }
      const proceed = await confirm({
        title: 'Votes are public',
        body: (
          <>
            Your vote is a public GitHub reaction, posted as{' '}
            <strong>{login ? `@${login}` : 'your GitHub account'}</strong>. Anyone can see it on GitHub.
            You will not be asked again.
          </>
        ),
        confirmLabel: 'Vote publicly',
        cancelLabel: 'Cancel',
      });
      setPending(false);
      if (!proceed) return;
      acknowledgeVoteExplainer();
    }
    setPending(true);
    try {
      const next = await setItemVote(itemId, desired);
      rememberVote(itemId, next);
      showToast(
        desired
          ? `${desired === 'upvote' ? 'Upvote' : 'Downvote'} recorded. Scores update after the next catalog build.`
          : 'Vote removed. Scores update after the next catalog build.',
      );
    } catch (voteError) {
      try {
        rememberVote(itemId, await getItemVote(itemId));
      } catch {
        rememberVote(itemId, previous);
      }
      refuse({ kind: 'vote-failed', message: formatError(voteError) });
    } finally {
      setPending(false);
    }
  };

  const press = async (direction: ItemVote) => {
    if (inFlight.current) return;
    inFlight.current = true;
    try {
      await castVote(direction);
    } finally {
      inFlight.current = false;
    }
  };

  return { vote, pending, notice, load, press };
}
