/**
 * The shared vote box: no GitHub call when a card appears, one session cache for every box, the
 * mod page's toggle-off and first-vote rules, and a plain answer for every press that cannot vote.
 */
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));
const toasts = vi.hoisted(() => [] as Array<{ message: string; type?: string }>);
vi.mock('@/components/Toast', () => ({
  showToast: (message: string, type?: string) => toasts.push({ message, type }),
}));

import { ConfirmProvider } from '@/components/ui/confirm';
import { VoteBox } from './VoteBox';
import { forgetVotes, rememberVote } from './voteStore';
import { voteNoticeText, type VoteSubject } from './useItemVote';

const SUBJECT: VoteSubject = {
  itemId: 'skyui',
  name: 'SkyUI',
  upvotes: 12,
  downvotes: 3,
  immune: false,
  voteIssueNumber: 7,
};

interface Backend {
  authed?: boolean;
  vote?: { vote: 'upvote' | 'downvote' | null; conflicted: boolean };
  readFails?: string;
  writeFails?: string;
  summary?: { vote_issue_number: number | null } | null;
}

function backend({ authed = true, vote = { vote: null, conflicted: false }, readFails, writeFails, summary = null }: Backend = {}) {
  let current = vote;
  invokeMock.mockImplementation(async (command: string, args: Record<string, unknown>) => {
    switch (command) {
      case 'get_auth_status':
        return authed;
      case 'get_governance_summary':
        return summary;
      case 'get_github_profile':
        return { login: 'octocat' };
      case 'get_item_vote':
        if (readFails) throw { code: 'ERR_GITHUB', message: readFails };
        return current;
      case 'set_item_vote':
        if (writeFails) throw { code: 'ERR_GOVERNANCE_VOTE', message: writeFails };
        current = { vote: (args.vote as 'upvote' | 'downvote' | null) ?? null, conflicted: false };
        return current;
      default:
        return null;
    }
  });
}

const lastToast = () => toasts[toasts.length - 1];
const calls = (command: string) => invokeMock.mock.calls.filter(([name]) => name === command);
const up = (name = 'SkyUI', count = 12) => screen.getAllByRole('button', { name: `Upvote ${name}. ${count} upvotes.` });
const down = () => screen.getAllByRole('button', { name: 'Downvote SkyUI. 3 downvotes.' });

beforeEach(() => {
  invokeMock.mockReset();
  toasts.length = 0;
  forgetVotes();
  localStorage.setItem('agora-vote-explainer-acknowledged', '1');
});

afterEach(() => {
  localStorage.clear();
});

describe('the vote box on a card', () => {
  it('asks GitHub nothing when it appears, however many there are', () => {
    backend();
    render(
      <>
        {Array.from({ length: 20 }, (_, index) => (
          <VoteBox key={index} subject={{ ...SUBJECT, itemId: `mod-${index}`, name: `Mod ${index}` }} />
        ))}
      </>,
    );
    expect(invokeMock).not.toHaveBeenCalled();
    expect(up('Mod 0')[0]).toHaveAttribute('aria-pressed', 'false');
  });

  it('reads the vote on the first press, then votes', async () => {
    backend();
    render(<VoteBox subject={SUBJECT} />);
    fireEvent.click(up()[0]);
    await waitFor(() => expect(calls('set_item_vote')).toHaveLength(1));
    expect(calls('get_item_vote')).toHaveLength(1);
    expect(calls('set_item_vote')[0][1]).toEqual({ itemId: 'skyui', vote: 'upvote' });
    await waitFor(() => expect(up()[0]).toHaveAttribute('aria-pressed', 'true'));
    expect(lastToast()?.message).toMatch(/Upvote recorded/);
  });

  it('a first press on the arrow you already chose says so, instead of taking the vote back', async () => {
    backend({ vote: { vote: 'upvote', conflicted: false } });
    render(<VoteBox subject={SUBJECT} />);
    fireEvent.click(up()[0]);
    await waitFor(() => expect(up()[0]).toHaveAttribute('aria-pressed', 'true'));
    expect(calls('set_item_vote')).toHaveLength(0);
    expect(lastToast()?.message).toBe(voteNoticeText({ kind: 'already', direction: 'upvote' }));

    // Now the arrow shows it, so the next press takes it back, as on the mod page.
    fireEvent.click(up()[0]);
    await waitFor(() => expect(calls('set_item_vote')).toHaveLength(1));
    expect(calls('set_item_vote')[0][1]).toEqual({ itemId: 'skyui', vote: null });
    await waitFor(() => expect(up()[0]).toHaveAttribute('aria-pressed', 'false'));
  });

  it('pressing the chosen arrow takes the vote back; the other arrow switches it', async () => {
    backend({ vote: { vote: 'upvote', conflicted: false } });
    rememberVote('skyui', { vote: 'upvote', conflicted: false });
    render(<VoteBox subject={SUBJECT} />);
    expect(up()[0]).toHaveAttribute('aria-pressed', 'true');

    fireEvent.click(up()[0]);
    await waitFor(() => expect(up()[0]).toHaveAttribute('aria-pressed', 'false'));
    fireEvent.click(down()[0]);
    await waitFor(() => expect(down()[0]).toHaveAttribute('aria-pressed', 'true'));
    expect(calls('set_item_vote').map(([, args]) => args.vote)).toEqual([null, 'downvote']);
    // Known already: no second read.
    expect(calls('get_item_vote')).toHaveLength(0);
  });

  it('shares what it learns with every other box for the same mod', async () => {
    backend();
    render(
      <>
        <VoteBox subject={SUBJECT} />
        <VoteBox subject={SUBJECT} />
      </>,
    );
    fireEvent.click(up()[0]);
    await waitFor(() => expect(up()[1]).toHaveAttribute('aria-pressed', 'true'));
  });

  it('never selects the card it sits on', async () => {
    backend();
    const onCard = vi.fn();
    render(
      // eslint-disable-next-line jsx-a11y/click-events-have-key-events -- a stand-in for a selectable card
      <div onClick={onCard}>
        <VoteBox subject={SUBJECT} />
      </div>,
    );
    fireEvent.click(up()[0]);
    await waitFor(() => expect(calls('set_item_vote')).toHaveLength(1));
    expect(onCard).not.toHaveBeenCalled();
  });

  it('a press while a vote is on its way does nothing', async () => {
    backend();
    render(<VoteBox subject={SUBJECT} />);
    fireEvent.click(up()[0]);
    fireEvent.click(up()[0]);
    fireEvent.click(down()[0]);
    await waitFor(() => expect(calls('set_item_vote')).toHaveLength(1));
    await act(async () => {});
    expect(calls('set_item_vote')).toHaveLength(1);
  });

  describe('a press that cannot vote says why, and what to do', () => {
    it('signed out: asks for a sign-in and reads nothing from GitHub', async () => {
      backend({ authed: false });
      render(<VoteBox subject={SUBJECT} />);
      fireEvent.click(up()[0]);
      await waitFor(() => expect(lastToast()?.message).toBe('Sign in with GitHub in Settings to vote.'));
      expect(calls('get_item_vote')).toHaveLength(0);
      expect(screen.getByRole('status')).toHaveTextContent('Sign in with GitHub in Settings to vote.');
    });

    it('no vote thread yet', async () => {
      backend();
      render(<VoteBox subject={{ ...SUBJECT, voteIssueNumber: null }} />);
      fireEvent.click(up()[0]);
      await waitFor(() => expect(lastToast()?.message).toBe('Voting opens once this mod has a catalog vote thread.'));
      expect(calls('get_item_vote')).toHaveLength(0);
    });

    it('a thread the card did not know about is looked up on this device first', async () => {
      backend({ summary: { vote_issue_number: null } });
      render(<VoteBox subject={{ ...SUBJECT, voteIssueNumber: undefined }} />);
      fireEvent.click(up()[0]);
      await waitFor(() => expect(lastToast()?.message).toMatch(/Voting opens/));
      expect(calls('get_governance_summary')).toHaveLength(1);
      expect(calls('get_item_vote')).toHaveLength(0);
    });

    it('a protected mod', async () => {
      backend();
      render(<VoteBox subject={{ ...SUBJECT, immune: true }} />);
      fireEvent.click(down()[0]);
      await waitFor(() => expect(lastToast()?.message).toMatch(/protects this mod/));
      expect(invokeMock).not.toHaveBeenCalled();
    });

    it('the vote cannot be read', async () => {
      backend({ readFails: 'GitHub is not answering.' });
      render(<VoteBox subject={SUBJECT} />);
      fireEvent.click(up()[0]);
      await waitFor(() => expect(lastToast()?.message).toMatch(/couldn’t be loaded: GitHub is not answering\./));
      expect(lastToast()?.type).toBe('error');
      expect(calls('set_item_vote')).toHaveLength(0);
    });

    it('the vote fails: back to what GitHub says, and the reason', async () => {
      backend({ vote: { vote: 'upvote', conflicted: false }, writeFails: 'GitHub rejected the vote.' });
      rememberVote('skyui', { vote: 'upvote', conflicted: false });
      render(<VoteBox subject={SUBJECT} />);
      fireEvent.click(down()[0]);
      await waitFor(() => expect(lastToast()?.message).toMatch(/didn’t go through: GitHub rejected the vote\./));
      expect(up()[0]).toHaveAttribute('aria-pressed', 'true');
    });
  });

  it('the first vote ever asks first, as on the mod page', async () => {
    localStorage.removeItem('agora-vote-explainer-acknowledged');
    backend();
    render(
      <ConfirmProvider>
        <VoteBox subject={SUBJECT} />
      </ConfirmProvider>,
    );
    fireEvent.click(up()[0]);
    const dialog = await screen.findByRole('dialog');
    expect(dialog).toHaveTextContent('Votes are public');
    expect(dialog).toHaveTextContent('@octocat');
    expect(calls('set_item_vote')).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: 'Vote publicly' }));
    await waitFor(() => expect(calls('set_item_vote')).toHaveLength(1));
    expect(localStorage.getItem('agora-vote-explainer-acknowledged')).toBe('1');
  });
});
