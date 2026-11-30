/**
 * The way out of an interrupted change (MASTER_SPEC §32.11): the banner appears only while the
 * instance holds one, "Try again" settles without moving anything, and keeping files aside asks
 * first, naming the risk, and only then moves them.
 */
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ConfirmProvider } from '@/components/ui/confirm';
import { instanceRecoveryResolve, instanceRecoveryStatus } from '../lib/tauri';
import { InstanceRecoveryBanner } from './InstanceRecoveryBanner';

vi.mock('../lib/tauri', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../lib/tauri')>();
  return { ...actual, instanceRecoveryStatus: vi.fn(), instanceRecoveryResolve: vi.fn() };
});

const stuck = [{ kind: 'staged-apply' as const, path: '/data/instances/pack/.agora_stage' }];
const stillStuck = {
  settled: [],
  unresolved: [{ kind: 'staged-apply' as const, reason: 'it holds files but no journal' }],
  keptAt: [],
  busy: null,
};

beforeEach(() => {
  vi.mocked(instanceRecoveryStatus).mockReset();
  vi.mocked(instanceRecoveryResolve).mockReset();
});

function show(onResolved = vi.fn()) {
  render(
    <ConfirmProvider>
      <InstanceRecoveryBanner instanceId="pack" onResolved={onResolved} />
    </ConfirmProvider>,
  );
  return onResolved;
}

describe('InstanceRecoveryBanner', () => {
  it('shows nothing for an ordinary instance, or when the status cannot be read', async () => {
    vi.mocked(instanceRecoveryStatus).mockResolvedValueOnce([]);
    show();
    await waitFor(() => expect(instanceRecoveryStatus).toHaveBeenCalledWith('pack'));
    expect(screen.queryByTestId('instance-recovery-banner')).toBeNull();
  });

  it('survives a status of null (an unmocked command in the browser tests)', async () => {
    vi.mocked(instanceRecoveryStatus).mockResolvedValueOnce(null as never);
    show();
    await waitFor(() => expect(instanceRecoveryStatus).toHaveBeenCalled());
    expect(screen.queryByTestId('instance-recovery-banner')).toBeNull();
  });

  it('tries again without keeping anything aside, and says why it still cannot decide', async () => {
    vi.mocked(instanceRecoveryStatus).mockResolvedValue(stuck);
    vi.mocked(instanceRecoveryResolve).mockResolvedValue(stillStuck);
    const onResolved = show();

    fireEvent.click(await screen.findByRole('button', { name: 'Try again' }));

    await waitFor(() => expect(instanceRecoveryResolve).toHaveBeenCalledWith('pack', false));
    expect(await screen.findByText('it holds files but no journal')).toBeTruthy();
    expect(onResolved).not.toHaveBeenCalled();
  });

  it('says when it cannot tell whether the game runs, not that someone is busy', async () => {
    vi.mocked(instanceRecoveryStatus).mockResolvedValue(stuck);
    vi.mocked(instanceRecoveryResolve).mockResolvedValue({
      settled: [],
      unresolved: [],
      keptAt: [],
      busy: null,
      cantTell: 'The runtime record for pack could not be read. Nothing was settled or moved.',
    });
    const onResolved = show();

    fireEvent.click(await screen.findByRole('button', { name: 'Try again' }));

    expect(await screen.findByText(/Agora can’t tell whether this instance’s game is running/)).toBeTruthy();
    expect(screen.getByText(/The runtime record for pack could not be read/)).toBeTruthy();
    expect(onResolved).not.toHaveBeenCalled();
  });

  it('asks before keeping files aside, and does nothing when cancelled', async () => {
    vi.mocked(instanceRecoveryStatus).mockResolvedValue(stuck);
    show();

    fireEvent.click(await screen.findByRole('button', { name: 'Keep files aside…' }));
    expect(await screen.findByText(/Nothing is deleted/)).toBeTruthy();
    expect(screen.getByText(/some of the new files and\s+some of the old/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));

    await waitFor(() => expect(screen.queryByText(/Nothing is deleted/)).toBeNull());
    expect(instanceRecoveryResolve).not.toHaveBeenCalled();
  });

  it('keeps files aside once confirmed, then says where they are', async () => {
    vi.mocked(instanceRecoveryStatus).mockResolvedValueOnce(stuck).mockResolvedValue([]);
    vi.mocked(instanceRecoveryResolve).mockResolvedValue({
      settled: [],
      unresolved: [],
      keptAt: ['/data/instances/pack/.agora/moved-aside/stage-20261128T000000Z'],
      busy: null,
    });
    const onResolved = show();

    fireEvent.click(await screen.findByRole('button', { name: 'Keep files aside…' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Keep aside and continue' }));

    await waitFor(() => expect(instanceRecoveryResolve).toHaveBeenCalledWith('pack', true));
    expect(await screen.findByText('Files kept aside')).toBeTruthy();
    expect(screen.getByText(/moved-aside\/stage-20261128T000000Z/)).toBeTruthy();
    expect(onResolved).toHaveBeenCalled();
  });
});
