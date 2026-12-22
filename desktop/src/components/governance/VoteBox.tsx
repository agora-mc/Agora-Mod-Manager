/**
 * The vote box: an up arrow and a down arrow, each with its published count, in one small box.
 * The arrow you chose is filled in (green up, red down). Used on Browse cards (`compact`) and on a
 * mod's page (`full`), with the same rules (`useItemVote`).
 *
 * On a card the arrows sit inside a card that selects itself when clicked, so each press stops
 * there: voting never selects or opens the card. They stay pressable when signed out, so a press
 * can say what to do instead of a dead button.
 */

import type { KeyboardEvent, MouseEvent } from 'react';
import { ArrowDown, ArrowUp } from 'lucide-react';
import type { ItemVote } from '@/lib/tauri';
import { useItemVote, voteNoticeText, type ItemVoteControls, type VoteSubject } from './useItemVote';
import './vote-box.css';

/**
 * A held key sends repeated keydown events, and each one presses the focused arrow again. Only
 * the first press of a hold counts.
 */
function ignoreKeyRepeat(event: KeyboardEvent<HTMLButtonElement>) {
  if (event.repeat) event.preventDefault();
}

interface VoteArrowsProps {
  subject: VoteSubject;
  controls: ItemVoteControls;
  size: 'compact' | 'full';
  /** Arrows that cannot be pressed (the mod page while signed out or before the vote is read). */
  disabled?: boolean;
  /** `data-tour` for the up arrow (the mod page's guided tour points at it). */
  upTourId?: string;
}

/** The two arrows, driven by controls the caller owns (the mod page shows their status itself). */
export function VoteArrows({ subject, controls, size, disabled = false, upTourId }: VoteArrowsProps) {
  const { vote, pending, press } = controls;
  const chosen = (direction: ItemVote) => vote !== undefined && !vote.conflicted && vote.vote === direction;
  const onPress = (direction: ItemVote) => (event: MouseEvent<HTMLButtonElement>) => {
    // Inside a selectable card: a vote is not a click on the card.
    event.stopPropagation();
    void press(direction);
  };
  const net = subject.upvotes - subject.downvotes;
  return (
    <div
      role="group"
      aria-label={`Votes for ${subject.name}`}
      className={`vote-box vote-box--${size}`}
      title={size === 'compact' ? `Net score ${net}: upvotes minus downvotes.` : undefined}
      data-testid="vote-box"
    >
      <button
        type="button"
        aria-label={`Upvote ${subject.name}. ${subject.upvotes} upvotes.`}
        aria-pressed={chosen('upvote')}
        aria-disabled={pending}
        disabled={disabled}
        onClick={onPress('upvote')}
        onKeyDown={ignoreKeyRepeat}
        data-tour={upTourId}
        className="vote-box__arrow vote-box__arrow--up"
      >
        <ArrowUp aria-hidden size={size === 'compact' ? 14 : 16} strokeWidth={2.5} />
        <span>{subject.upvotes}</span>
      </button>
      <span className="vote-box__divider" aria-hidden />
      <button
        type="button"
        aria-label={`Downvote ${subject.name}. ${subject.downvotes} downvotes.`}
        aria-pressed={chosen('downvote')}
        aria-disabled={pending}
        disabled={disabled}
        onClick={onPress('downvote')}
        onKeyDown={ignoreKeyRepeat}
        className="vote-box__arrow vote-box__arrow--down"
      >
        <ArrowDown aria-hidden size={size === 'compact' ? 14 : 16} strokeWidth={2.5} />
        <span>{subject.downvotes}</span>
      </button>
    </div>
  );
}

/** A card's vote box: owns its controls, reads the vote on the first press, and says what a press could not do. */
export function VoteBox({ subject }: { subject: VoteSubject }) {
  const controls = useItemVote(subject, { toastNotices: true });
  return (
    <div className="vote-box-slot">
      <VoteArrows subject={subject} controls={controls} size="compact" />
      {/* The toast says it too; this keeps it for screen readers after the toast is gone. */}
      <span className="sr-only" role="status">
        {controls.pending ? 'Updating your vote…' : controls.notice ? voteNoticeText(controls.notice) : ''}
      </span>
    </div>
  );
}
