/**
 * Deploy and take down by hand. The one interesting case is a folder inside the instance that
 * points somewhere else: the deploy refuses, the screen offers the answer that leaves those files
 * alone, and that answer carries on and says what it left behind.
 */
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { DeploymentActions, REDIRECTED_SENTENCE } from './DeploymentActions';
import { deployGameInstance, undeployGameInstance } from './api';

vi.mock('./api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./api')>();
  return {
    ...actual,
    deployGameInstance: vi.fn(),
    undeployGameInstance: vi.fn(),
  };
});

vi.mock('@/components/ui/confirm', () => ({
  useConfirm: () => ({ confirm: async () => true }),
}));

const deploy = vi.mocked(deployGameInstance);
const undeploy = vi.mocked(undeployGameInstance);

/** The envelope the backend sends for a folder that points somewhere else. */
function redirectedFailure() {
  return Object.assign(new Error('Agora will not use this folder.'), {
    code: 'redirected_folder',
    message: "Agora will not use 'writable/nested': 'nested' is a link that points somewhere else.",
  });
}

beforeEach(() => {
  deploy.mockReset();
  undeploy.mockReset();
});

describe('DeploymentActions', () => {
  it('says a deploy worked', async () => {
    deploy.mockResolvedValue({ mode: 'links', outcome: { status: 'built', linked: 3, copied: 0 } });
    render(<DeploymentActions instanceId="skyrim-1" running={false} />);
    await userEvent.click(screen.getByRole('button', { name: 'Deploy now' }));
    await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent('Deployed as links.'));
    expect(deploy).toHaveBeenCalledWith('skyrim-1', undefined, false);
  });

  it('offers to skip a folder that points somewhere else, and then carries on', async () => {
    deploy.mockRejectedValueOnce(redirectedFailure());
    deploy.mockResolvedValueOnce({
      mode: 'links',
      outcome: {
        status: 'built',
        linked: 2,
        copied: 0,
        harvest: { skipped_redirected: ['nested/settings.txt'], skipped_farm_entries: [] },
      },
    });
    render(<DeploymentActions instanceId="skyrim-1" running={false} />);
    await userEvent.click(screen.getByRole('button', { name: 'Deploy now' }));

    expect(await screen.findByRole('alert')).toHaveTextContent('nested');
    expect(screen.getByText(REDIRECTED_SENTENCE)).toBeInTheDocument();

    await userEvent.click(screen.getByRole('button', { name: 'Skip those files' }));
    await waitFor(() =>
      expect(screen.getByRole('status')).toHaveTextContent('Left 1 file alone, under a folder that points somewhere else.'),
    );
    expect(deploy).toHaveBeenLastCalledWith('skyrim-1', undefined, true);
  });

  it('offers no skip when the failure is something else', async () => {
    deploy.mockRejectedValueOnce(Object.assign(new Error('nope'), { code: 'core_failed', message: 'The disk is full.' }));
    render(<DeploymentActions instanceId="skyrim-1" running={false} />);
    await userEvent.click(screen.getByRole('button', { name: 'Deploy now' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('The disk is full.');
    expect(screen.queryByRole('button', { name: 'Skip those files' })).not.toBeInTheDocument();
  });

  it('takes the deployment down and offers the same answer for a folder that points somewhere else', async () => {
    undeploy.mockRejectedValueOnce(redirectedFailure());
    undeploy.mockResolvedValueOnce({
      copied_to_writable: [],
      base_files_changed: [],
      whiteouts_added: [],
      writable_files_removed: [],
      skipped_redirected: [],
      skipped_farm_entries: ['game'],
    });
    render(<DeploymentActions instanceId="skyrim-1" running={false} />);
    await userEvent.click(screen.getByRole('button', { name: 'Take it down' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('nested');

    await userEvent.click(screen.getByRole('button', { name: 'Skip those files' }));
    await waitFor(() =>
      expect(screen.getByRole('status')).toHaveTextContent('Left 1 file alone, under a folder that points somewhere else.'),
    );
    expect(undeploy).toHaveBeenLastCalledWith('skyrim-1', true);
  });
});
