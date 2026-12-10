/**
 * The last launch through `agora games wrap`: the line for each outcome, and the run's own log
 * entry behind "Show details". Off Linux, and before the wrapper has run the instance, nothing is
 * drawn — the same platform flag the Linux launch panel uses.
 */
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { LastWrapLaunch } from './LastWrapLaunch';
import { getLastWrap, type LastWrapInfo } from './api';

vi.mock('./api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./api')>();
  return { ...actual, getLastWrap: vi.fn() };
});

const mocked = vi.mocked(getLastWrap);

const MOUNTED_ENTRY =
  '2026-12-03T19:20:00Z agora games wrap\n  instance: \'skyrim-se-1\', a pending launch from 2s ago\n  result: view mounted (kernel overlayfs with userxattr)\n  exit: 0\n';

function mounted(): LastWrapInfo {
  return {
    supported: true,
    at: '2026-12-03T19:20:00Z',
    startedOnly: false,
    modsApplied: true,
    mechanism: 'kernel overlayfs with userxattr',
    note: null,
    entry: MOUNTED_ENTRY,
  };
}

function withoutMods(): LastWrapInfo {
  return {
    supported: true,
    at: '2026-12-03T19:40:00Z',
    startedOnly: false,
    modsApplied: false,
    mechanism: 'untouched',
    note: 'no pending launch and no default instance for this game',
    entry:
      '2026-12-03T19:40:00Z agora games wrap\n  result: ran untouched: no pending launch and no default instance for this game\n',
  };
}

beforeEach(() => {
  mocked.mockReset();
});

describe('LastWrapLaunch', () => {
  it('retries a redirected wrapper launch through the same launcher with the answers intact', async () => {
    const retry = {
      reason: 'redirectedFolder' as const,
      viaLauncher: true,
      alongside: true,
      skipRedirected: true,
    };
    mocked.mockResolvedValue({ ...withoutMods(), note: 'Refusing a redirected folder.', retry });
    const onRetry = vi.fn();
    render(<LastWrapLaunch instanceId="skyrim-se-1" onRetry={onRetry} />);
    await userEvent.click(await screen.findByRole('button', { name: 'Skip those files' }));
    expect(onRetry).toHaveBeenCalledWith(retry);
  });

  it('says the last launch ran with the mods, and shows the entry when asked', async () => {
    mocked.mockResolvedValue(mounted());
    render(<LastWrapLaunch instanceId="skyrim-se-1" />);

    expect(await screen.findByText('Last launch: with your mods (Linux view).')).toBeInTheDocument();
    expect(screen.queryByTestId('last-wrap-entry')).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole('button', { name: 'Show details' }));
    // The entry keeps its own lines: it is the text the wrapper wrote, not a sentence of the page.
    expect(screen.getByTestId('last-wrap-entry').textContent).toBe(MOUNTED_ENTRY);
    expect(screen.getByRole('button', { name: 'Hide details' })).toBeInTheDocument();
  });

  it('says why the last launch ran without the mods', async () => {
    mocked.mockResolvedValue(withoutMods());
    render(<LastWrapLaunch instanceId="skyrim-se-1" />);

    expect(
      await screen.findByText(
        'Last launch: without your mods: no pending launch and no default instance for this game.',
      ),
    ).toBeInTheDocument();
  });

  it('says a step down still showed the mods, and from what', async () => {
    mocked.mockResolvedValue({
      ...mounted(),
      mechanism: 'linked files',
      note: 'unprivileged user namespaces are unavailable: errno 1',
    });
    render(<LastWrapLaunch instanceId="skyrim-se-1" />);

    expect(
      await screen.findByText(
        'Last launch: with your mods, from linked files: unprivileged user namespaces are unavailable: errno 1.',
      ),
    ).toBeInTheDocument();
  });

  it('says a run that has not ended has not ended, with its details', async () => {
    mocked.mockResolvedValue({
      supported: true,
      at: '2026-12-03T19:50:00Z',
      startedOnly: true,
      modsApplied: false,
      mechanism: '',
      note: null,
      entry: '2026-12-03T19:50:00Z agora games wrap\n  instance: \'skyrim-se-1\', a pending launch from 2s ago\n',
    });
    render(<LastWrapLaunch instanceId="skyrim-se-1" />);

    const line = await screen.findByText(/^Last launch: started .+, still running/);
    expect(line).toHaveTextContent('See the wrap log.');
    expect(line).not.toHaveTextContent('with your mods');

    await userEvent.click(screen.getByRole('button', { name: 'Show details' }));
    expect(screen.getByTestId('last-wrap-entry').textContent).toContain(
      "instance: 'skyrim-se-1', a pending launch from 2s ago",
    );
  });

  it('draws nothing off Linux', async () => {
    mocked.mockResolvedValue({ ...mounted(), supported: false });
    const { container } = render(<LastWrapLaunch instanceId="skyrim-se-1" />);
    await waitFor(() => expect(mocked).toHaveBeenCalled());
    expect(container).toBeEmptyDOMElement();
  });

  it('draws nothing before the wrapper has run this instance', async () => {
    mocked.mockResolvedValue({ ...mounted(), at: null, entry: null });
    const { container } = render(<LastWrapLaunch instanceId="skyrim-se-1" />);
    await waitFor(() => expect(mocked).toHaveBeenCalled());
    expect(container).toBeEmptyDOMElement();
  });
});
