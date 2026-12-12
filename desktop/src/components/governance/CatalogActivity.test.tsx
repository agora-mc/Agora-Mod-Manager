import { render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { CatalogActivity } from './CatalogActivity';

vi.mock('../../lib/tauri', () => ({
  formatError: (error: unknown) => String(error),
  registryAuditLog: vi.fn(async () => []),
  registryResolutions: vi.fn(async () => []),
  registryUnderReview: vi.fn(async () => [
    { id: 'sodium', name: 'Sodium', content_type: 'mod', icon_url: null, net_score: -12, game: null },
    { id: 'skyui', name: 'SkyUI', content_type: 'mod', icon_url: null, net_score: -15, game: 'skyrim-se' },
    { id: 'pgpatcher', name: 'PGPatcher', content_type: 'mod', icon_url: null, net_score: -11, game: 'fallout-4' },
  ]),
}));

describe('CatalogActivity under review', () => {
  it('names the game of an item from another game, and leaves Minecraft items as they were', async () => {
    render(<CatalogActivity gameNames={{ 'skyrim-se': 'Skyrim SE' }} />);
    expect(await screen.findByText('(Skyrim SE mod)')).toBeInTheDocument();
    expect(screen.getByText('(mod)')).toBeInTheDocument();
    // A game this device doesn't know falls back to its id rather than hiding the item.
    expect(screen.getByText('(fallout-4 mod)')).toBeInTheDocument();
  });
});
