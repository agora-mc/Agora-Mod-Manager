/**
 * The Linux launch panel, top to bottom: the sandbox warning, the Steam launch-options setup
 * (collapsed once it is done), which instance Steam's Play button starts, the problems reading
 * Steam's files, and the other-launcher route folded away. Nothing is drawn on a platform the
 * backend says is unsupported.
 */
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { SteamLaunchPanel } from './SteamLaunchPanel';
import { getSteamLaunchInfo, isDefaultGameInstance, setDefaultGameInstance } from './api';
import { startGameLaunch } from './launchController';

vi.mock('./api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./api')>();
  return {
    ...actual,
    getSteamLaunchInfo: vi.fn(),
    isDefaultGameInstance: vi.fn(),
    setDefaultGameInstance: vi.fn(),
  };
});

vi.mock('./launchController', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./launchController')>();
  return { ...actual, startGameLaunch: vi.fn(async () => null) };
});

const steamInfo = vi.mocked(getSteamLaunchInfo);
const isDefault = vi.mocked(isDefaultGameInstance);
const setDefault = vi.mocked(setDefaultGameInstance);
const launch = vi.mocked(startGameLaunch);

const FILES = ['/home/player/.steam/steam/userdata/1/config/localconfig.vdf'];

function info(overrides: Partial<Awaited<ReturnType<typeof getSteamLaunchInfo>>> = {}) {
  return {
    supported: true,
    appId: '4242',
    expected: 'agora games wrap %command%',
    configured: null,
    wrapperPresent: false,
    files: FILES,
    problems: [],
    sandboxWarning: null,
    ...overrides,
  };
}

beforeEach(() => {
  steamInfo.mockReset();
  isDefault.mockReset();
  setDefault.mockReset();
  launch.mockReset();
  isDefault.mockResolvedValue(true);
  setDefault.mockResolvedValue(undefined);
  Object.assign(navigator, { clipboard: { writeText: vi.fn(async () => undefined) } });
});

describe('SteamLaunchPanel', () => {
  it('is headed "Playing on Linux"', async () => {
    steamInfo.mockResolvedValue(info());
    render(<SteamLaunchPanel instanceId="grounded-1" />);
    expect(await screen.findByRole('heading', { name: 'Playing on Linux' })).toBeInTheDocument();
  });

  it('shows a sandboxed Steam as an amber warning, with nothing Steam-related under it', async () => {
    steamInfo.mockResolvedValue(
      info({ sandboxWarning: 'Steam is a Flatpak, which Agora cannot reach.', appId: '4242' }),
    );
    render(<SteamLaunchPanel instanceId="grounded-1" />);

    const warning = await screen.findByTestId('steam-sandbox-warning');
    expect(warning).toHaveTextContent('Steam is a Flatpak, which Agora cannot reach.');
    expect(warning.className).toMatch(/border-amber-500/);
    // No setup text, no paste text, no default-instance line: the wrapper cannot run at all.
    expect(screen.queryByTestId('steam-launch-text')).toBeNull();
    expect(screen.queryByText(/One-time setup/)).toBeNull();
    expect(screen.queryByTestId('steam-default')).toBeNull();
    // The other-launcher route stays: it is the way out of a sandboxed Steam.
    expect(screen.getByText('Using Lutris, Heroic or Bottles?')).toBeInTheDocument();
  });

  it('says Steam is set up, and shows the setup only when asked', async () => {
    steamInfo.mockResolvedValue(
      info({ wrapperPresent: true, configured: 'agora games wrap %command% -novid' }),
    );
    render(<SteamLaunchPanel instanceId="grounded-1" />);

    expect(await screen.findByText('Steam is set up to start this game through Agora.')).toBeInTheDocument();
    // Collapsed to start with: the player has already pasted it.
    expect(screen.queryByTestId('steam-launch-text')).toBeNull();
    const show = screen.getByRole('button', { name: 'Show setup' });
    expect(show).toHaveAttribute('aria-expanded', 'false');

    await userEvent.click(show);
    expect(show).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByTestId('steam-launch-text')).toHaveTextContent('agora games wrap %command%');
    expect(screen.getByTestId('steam-launch-files')).toHaveTextContent(`Read from ${FILES[0]}.`);
    await userEvent.click(screen.getByRole('button', { name: /copy/i }));
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith('agora games wrap %command%');
  });

  it('gives the one-time setup, and what Steam has now, when the wrapper is not there', async () => {
    steamInfo.mockResolvedValue(
      info({ wrapperPresent: false, configured: 'gamemoderun %command%' }),
    );
    render(<SteamLaunchPanel instanceId="grounded-1" />);

    expect(
      await screen.findByText(/One-time setup: in Steam, open the game's Properties → Launch Options and paste this:/),
    ).toBeInTheDocument();
    // Not collapsed here: this is the step the player has to take.
    expect(screen.getByTestId('steam-launch-text')).toHaveTextContent('agora games wrap %command%');
    expect(screen.getByText('Its launch options are now: gamemoderun %command%')).toBeInTheDocument();
    expect(screen.getByTestId('steam-launch-files')).toHaveTextContent(`Read from ${FILES[0]}.`);
    expect(screen.queryByRole('button', { name: 'Show setup' })).toBeNull();
  });

  it('says Steam starts this instance when it is the default', async () => {
    steamInfo.mockResolvedValue(info());
    isDefault.mockResolvedValue(true);
    render(<SteamLaunchPanel instanceId="grounded-1" />);

    expect(await screen.findByText("Steam's Play button starts this instance.")).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Make Play in Steam start this one' })).toBeNull();
  });

  it('offers the button when it is not the default, and says what pressing it did', async () => {
    steamInfo.mockResolvedValue(info());
    isDefault.mockResolvedValue(false);
    render(<SteamLaunchPanel instanceId="grounded-1" />);

    expect(
      await screen.findByText("Steam's Play button starts this instance only when you press Launch here first."),
    ).toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: 'Make Play in Steam start this one' }));
    expect(setDefault).toHaveBeenCalledWith('grounded-1');
    expect(await screen.findByText("Steam's Play button starts this instance.")).toBeInTheDocument();
  });

  it('says why the default instance could not be read, and offers no button then', async () => {
    steamInfo.mockResolvedValue(info());
    isDefault.mockRejectedValue({ code: 'core_failed', message: 'The instance list could not be read.' });
    render(<SteamLaunchPanel instanceId="grounded-1" />);

    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('The instance list could not be read.');
    expect(screen.queryByRole('button', { name: 'Make Play in Steam start this one' })).toBeNull();
  });

  it('keeps the other-launcher route folded away until it is asked for', async () => {
    steamInfo.mockResolvedValue(info());
    render(<SteamLaunchPanel instanceId="grounded-1" />);

    const summary = await screen.findByText('Using Lutris, Heroic or Bottles?');
    const button = screen.getByRole('button', { name: 'Launch with another launcher' });
    // A closed <details> hides its contents: the button is there, and not shown.
    expect(button).not.toBeVisible();

    await userEvent.click(summary);
    expect(button).toBeVisible();
    expect(screen.getByText(/within two minutes/)).toBeInTheDocument();
    await userEvent.click(button);
    expect(launch).toHaveBeenCalledWith('grounded-1', { viaLauncher: true });
  });

  it('names a launch-options file it could not read, instead of hiding it', async () => {
    steamInfo.mockResolvedValue(
      info({ problems: [`${FILES[0]}: line 2: unexpected end`] }),
    );
    render(<SteamLaunchPanel instanceId="grounded-1" />);
    expect(await screen.findByRole('alert')).toHaveTextContent('Could not read');
  });

  it('draws nothing when the command says the platform is unsupported', async () => {
    steamInfo.mockResolvedValue(info({ supported: false, appId: null, expected: '', files: [] }));
    const { container } = render(<SteamLaunchPanel instanceId="grounded-1" />);
    await waitFor(() => expect(steamInfo).toHaveBeenCalled());
    expect(container).toBeEmptyDOMElement();
  });
});
