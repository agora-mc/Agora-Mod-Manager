/**
 * The Recovery section's restore result: what was put back, and what the restore kept in place
 * rather than deleting, in plain words.
 */
import { fireEvent, render, screen } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ConfirmProvider } from '@/components/ui/confirm';
import type { SectionFrameParts } from '../shared/sectionFrame';
import { RecoverySection } from './index';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

const frame = ({ title, children, testId }: SectionFrameParts) => (
  <section data-testid={testId}>
    <h2>{title}</h2>
    {children}
  </section>
);

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (command: string) => {
    if (command === 'games_user_files_status') {
      return {
        sessions: [
          {
            gameId: 'skyrim-se',
            store: 'steam',
            instanceId: 'inst',
            running: false,
            files: [{ realPath: 'C:/Users/p/AppData/Local/Skyrim/Plugins.txt', swapped: true }],
          },
        ],
      };
    }
    if (command === 'games_user_files_restore') {
      return {
        gameId: 'skyrim-se',
        store: 'steam',
        instanceId: 'inst',
        files: [
          {
            realPath: 'C:/Users/p/AppData/Local/Skyrim/Plugins.txt',
            changed: false,
            originalSha256: null,
            finalSha256: null,
          },
        ],
        kept: ["'C:/agora/user-files/skyrim-se_steam/backup' holds files the journal does not list; they were left in place"],
      };
    }
    throw new Error(`unexpected command ${command}`);
  });
});

describe('RecoverySection', () => {
  it('shows what a restore kept, not deleted', async () => {
    render(
      <ConfirmProvider>
        <RecoverySection gameId="skyrim-se" frame={frame} />
      </ConfirmProvider>,
    );

    fireEvent.click(await screen.findByRole('button', { name: 'Put the files back' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Restore files' }));

    const kept = await screen.findByTestId('recovery-kept');
    expect(kept.textContent).toContain('Kept, not deleted:');
    expect(kept.textContent).toContain('skyrim-se_steam/backup');
  });
});
