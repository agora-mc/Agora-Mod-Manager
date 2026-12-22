import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { BrowseStats, BrowseVotes } from './BrowseContextLabels';
import type { BrowseItem } from './types';

function curated(overrides: Partial<BrowseItem> = {}): BrowseItem {
  return {
    id: 'xaeros-minimap',
    source: 'curated',
    registryItem: null,
    modrinthResult: null,
    name: "Xaero's Minimap",
    iconUrl: null,
    description: null,
    contentType: 'mod',
    heroImageUrl: null,
    author: null,
    categories: [],
    downloads: null,
    follows: null,
    upvotes: 7,
    downvotes: 2,
    netScore: 5,
    supportedVersions: [],
    sourcePageUrl: null,
    ...overrides,
  };
}

// The owner's decision (2026-12): the card's "7 up · 2 down" text became a small vote box with
// real arrows, the same as the mod page's. These replace the tests of the read-only text.
describe('a curated card\'s vote box', () => {
  it('shows arrows with the counts in one box, and no "up · down" text', () => {
    const { container } = render(<><BrowseStats item={curated()} /><BrowseVotes item={curated()} /></>);

    const box = screen.getByRole('group', { name: "Votes for Xaero's Minimap" });
    expect(screen.getByRole('button', { name: "Upvote Xaero's Minimap. 7 upvotes." })).toHaveTextContent('7');
    expect(screen.getByRole('button', { name: "Downvote Xaero's Minimap. 2 downvotes." })).toHaveTextContent('2');
    expect(box).toHaveAttribute('title', expect.stringContaining('Net score 5'));
    expect(box.querySelectorAll('svg')).toHaveLength(2);
    expect(screen.queryByText(/ up$/)).toBeNull();
    // The stats line steps aside for it.
    expect(container.querySelector('.browse-stats')).toBeNull();
  });

  it('falls back to zero when a vote count is missing', () => {
    render(<BrowseVotes item={curated({ upvotes: null, downvotes: null, netScore: 0 })} />);
    expect(screen.getByRole('button', { name: "Upvote Xaero's Minimap. 0 upvotes." })).toBeInTheDocument();
  });

  it('keeps the download and follower line for other sources, written short, with no vote box', () => {
    const item = curated({ source: 'modrinth', netScore: null, downloads: 1200, follows: 30 });
    render(<><BrowseStats item={item} /><BrowseVotes item={item} /></>);
    // A raw 1,200 pushed the rest of the card out of the row; the card face is for reading.
    expect(screen.getByText('1.2K downloads · 30 followers')).toBeInTheDocument();
    expect(screen.queryByRole('group', { name: /Votes for/ })).toBeNull();
  });
});
