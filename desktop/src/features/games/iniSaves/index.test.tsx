import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { ConfirmProvider } from '@/components/ui/confirm';
import { InstanceIniSavesTab } from './index';

const SAVES = {
  instanceId: 'inst-1',
  choice: 'shared',
  inUse: { path: 'C:/Shared', exists: true, saves: 0, newest: null },
  other: { path: 'C:/Own', exists: false, saves: 0, newest: null },
  settingFile: 'Skyrim.ini',
  setting: 'General/sSaveFolder',
  settingValue: null,
  settingSource: 'nothing',
};

const MOD_INI = {
  path: 'SKSE/Plugins/SSEDisplayTweaks.ini',
  modId: 'aaaa1111',
  modName: 'SSE Display Tweaks',
  overridden: false,
  shadowedBy: null,
  gameChanged: false,
  modEnabled: true,
};

const CONTENTS = {
  instancePath: MOD_INI.path,
  source: 'mod',
  entries: [{ section: 'Display', key: 'fGamma', value: '1.0' }],
};

let replies: Record<string, (args: Record<string, unknown>) => unknown>;

function route() {
  invokeMock.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
    const reply = replies[command];
    if (!reply) throw new Error(`unmocked command in an INI test: ${command}`);
    return reply(args);
  });
}

function mountTab() {
  return render(
    <ConfirmProvider>
      <InstanceIniSavesTab gameId="skyrim-se" instanceId="inst-1" />
    </ConfirmProvider>,
  );
}

describe('the mod INI section', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    replies = {
      games_saves_get: () => SAVES,
      games_ini_get: () => ({ files: [], contents: null }),
      games_mod_inis_list: () => [MOD_INI],
      games_mod_ini_get: () => CONTENTS,
    };
    route();
  });

  it('opens a mod INI in the same per-key editor as the game INI files', async () => {
    mountTab();
    expect(await screen.findByText('From your mods')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /SKSE\/Plugins\/SSEDisplayTweaks\.ini/ })).toHaveTextContent(
      'SSE Display Tweaks',
    );
    expect(await screen.findByText('[Display]')).toBeInTheDocument();
    expect(screen.getByRole('textbox', { name: 'Value of fGamma in [Display]' })).toHaveValue('1.0');
    expect(screen.getByRole('button', { name: 'Save key' })).toBeInTheDocument();
    expect(screen.queryByTestId('mod-ini-game-changed')).toBeNull();
  });

  it('says quietly that no enabled mod ships an INI, rather than failing', async () => {
    replies.games_mod_inis_list = () => [];
    mountTab();
    expect(await screen.findByText("None of this instance's enabled mods ships an INI file.")).toBeInTheDocument();
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('saves one key into the instance copy, leaving the mod file alone', async () => {
    replies.games_mod_ini_set = (args) => ({
      ...CONTENTS,
      source: 'override',
      entries: [{ section: 'Display', key: 'fGamma', value: args.value }],
    });
    mountTab();
    const value = await screen.findByRole('textbox', { name: 'Value of fGamma in [Display]' });
    fireEvent.change(value, { target: { value: '2.2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('games_mod_ini_set', {
        instanceId: 'inst-1',
        path: MOD_INI.path,
        section: 'Display',
        key: 'fGamma',
        value: '2.2',
        whileRunning: false,
      }),
    );
    expect(await screen.findByRole('status')).toHaveTextContent("The mod's own file was not changed.");
    expect(screen.getByText('Edited for this instance')).toBeInTheDocument();
    expect(value).toHaveValue('2.2');
  });

  it('adds a key and removes one through the same editor', async () => {
    replies.games_mod_ini_set = (args) => ({
      ...CONTENTS,
      source: 'override',
      entries: [{ section: args.section as string, key: args.key as string, value: (args.value as string) ?? '' }],
    });
    mountTab();
    await screen.findByRole('textbox', { name: 'Value of fGamma in [Display]' });

    fireEvent.change(screen.getByPlaceholderText('General'), { target: { value: 'Video' } });
    fireEvent.change(screen.getByPlaceholderText('sLanguage'), { target: { value: 'bDoGodRays' } });
    const valueInputs = screen.getAllByRole('textbox');
    fireEvent.change(valueInputs[valueInputs.length - 1], { target: { value: '1' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        'games_mod_ini_set',
        expect.objectContaining({ section: 'Video', key: 'bDoGodRays', value: '1' }),
      ),
    );

    fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Remove key' }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        'games_mod_ini_set',
        expect.objectContaining({ section: 'Video', key: 'bDoGodRays', value: null }),
      ),
    );
  });

  it('lets a turned-off mod be reset but not edited', async () => {
    replies.games_mod_inis_list = () => [{ ...MOD_INI, overridden: true, modEnabled: false }];
    replies.games_mod_ini_get = () => ({ ...CONTENTS, source: 'override' });
    replies.games_mod_ini_reset = () => [];
    mountTab();
    const value = await screen.findByRole('textbox', { name: 'Value of fGamma in [Display]' });
    expect(value).toBeDisabled();
    expect(screen.getByText(/Its mod is turned off/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Save key' })).toBeDisabled();

    fireEvent.click(screen.getByRole('button', { name: "Reset to the mod's version" }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: "Reset to the mod's version" }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('games_mod_ini_reset', {
        instanceId: 'inst-1',
        path: MOD_INI.path,
      }),
    );
    expect(await screen.findByRole('status')).toHaveTextContent('is back to the version its mod ships');
    expect(await screen.findByText("None of this instance's enabled mods ships an INI file.")).toBeInTheDocument();
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('shows the game-changed banner and adopts the game version', async () => {
    replies.games_mod_inis_list = () => [{ ...MOD_INI, gameChanged: true, overridden: true }];
    replies.games_mod_ini_keep_game_version = () => [{ ...MOD_INI, gameChanged: false, overridden: true }];
    mountTab();
    expect(await screen.findByTestId('mod-ini-game-changed')).toHaveTextContent(
      'The game changed this file after your last edit',
    );
    fireEvent.click(screen.getByRole('button', { name: "Keep the game's version" }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('games_mod_ini_keep_game_version', {
        instanceId: 'inst-1',
        path: MOD_INI.path,
      }),
    );
    await waitFor(() => expect(screen.queryByTestId('mod-ini-game-changed')).toBeNull());
  });

  it('goes back to my version only after a confirmation', async () => {
    replies.games_mod_inis_list = () => [{ ...MOD_INI, gameChanged: true, overridden: true }];
    replies.games_mod_ini_restore_mine = () => [{ ...MOD_INI, gameChanged: false, overridden: true }];
    mountTab();
    fireEvent.click(await screen.findByRole('button', { name: 'Go back to my version' }));
    const dialog = await screen.findByRole('dialog');
    expect(invokeMock).not.toHaveBeenCalledWith('games_mod_ini_restore_mine', expect.anything());
    fireEvent.click(within(dialog).getByRole('button', { name: 'Go back to my version' }));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith('games_mod_ini_restore_mine', {
        instanceId: 'inst-1',
        path: MOD_INI.path,
      }),
    );
    expect(await screen.findByRole('status')).toHaveTextContent("The game's copy was kept aside.");
  });

  it('shows a clear message and no editor for a file that is not text', async () => {
    replies.games_mod_ini_get = () =>
      Promise.reject({ code: 'core_failed', message: "'binary.ini' is not a text INI file, so it cannot be edited here" });
    mountTab();
    expect(
      await screen.findByText("'binary.ini' is not a text INI file, so it cannot be edited here"),
    ).toBeInTheDocument();
    expect(screen.queryByRole('textbox', { name: /Value of/ })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Save key' })).toBeNull();
  });

  it('shows a failed list as an error, never as no files', async () => {
    replies.games_mod_inis_list = () =>
      Promise.reject({ code: 'core_failed', message: 'The overrides folder cannot be read.' });
    mountTab();
    expect(await screen.findByText('The overrides folder cannot be read.')).toBeInTheDocument();
    expect(screen.queryByText("None of this instance's enabled mods ships an INI file.")).toBeNull();
  });
});

describe('changing files while the game runs', () => {
  beforeEach(() => {
    invokeMock.mockReset();
    replies = {
      games_saves_get: () => SAVES,
      games_ini_get: () => ({
        files: [{ instancePath: 'Skyrim.ini', copyExists: true, gameFile: 'C:/Skyrim.ini', gameFileExists: true }],
        contents: { instancePath: 'Skyrim.ini', source: 'copy', entries: [{ section: 'Display', key: 'fGamma', value: '1.0' }] },
      }),
      games_mod_inis_list: () => [],
    };
    route();
  });

  it('asks before saving an INI key under a running game, then saves with the answer', async () => {
    replies.games_ini_set = (args) => {
      if (args.whileRunning === true) {
        return {
          changed: true,
          view: {
            files: [{ instancePath: 'Skyrim.ini', copyExists: true, gameFile: 'C:/Skyrim.ini', gameFileExists: true }],
            contents: { instancePath: 'Skyrim.ini', source: 'copy', entries: [{ section: 'Display', key: 'fGamma', value: '2.2' }] },
          },
        };
      }
      return Promise.reject({
        code: 'session_running',
        message: 'The Elder Scrolls V is running as instance inst-1; close it before changing an instance\u2019s INI files',
      });
    };
    mountTab();
    const value = await screen.findByRole('textbox', { name: 'Value of fGamma in [Display]' });
    fireEvent.change(value, { target: { value: '2.2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    expect(await screen.findByText('The game is running')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Change anyway' }));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenLastCalledWith(
        'games_ini_set',
        expect.objectContaining({ instanceId: 'inst-1', file: 'Skyrim.ini', key: 'fGamma', value: '2.2', whileRunning: true }),
      ),
    );
    expect(await screen.findByRole('status')).toHaveTextContent('Saved fGamma in [Display].');
  });

  it('asks before changing the save choice under a running game, then changes it with the answer', async () => {
    replies.games_saves_set = (args) => {
      if (args.whileRunning === true) {
        return {
          previous: 'shared',
          setting: { action: 'set', value: 'Saves\\Agora\\inst-1\\' },
          saves: { ...SAVES, choice: 'own' },
        };
      }
      return Promise.reject({
        code: 'session_running',
        message: 'The Elder Scrolls V is running as instance inst-1; close it before changing an instance\u2019s INI files',
      });
    };
    mountTab();
    fireEvent.click(await screen.findByRole('button', { name: 'Use own saves' }));

    expect(await screen.findByText('The game is running')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Change anyway' }));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenLastCalledWith(
        'games_saves_set',
        expect.objectContaining({ instanceId: 'inst-1', choice: 'own', whileRunning: true }),
      ),
    );
    expect(await screen.findByRole('status')).toHaveTextContent('This instance now keeps own saves.');
  });

  it('asks before saving a mod INI key under a running game, then saves with the answer', async () => {
    replies.games_mod_inis_list = () => [MOD_INI];
    replies.games_mod_ini_get = () => CONTENTS;
    replies.games_mod_ini_set = (args) => {
      if (args.whileRunning === true) {
        return { ...CONTENTS, source: 'override', entries: [{ section: 'Display', key: 'fGamma', value: '2.2' }] };
      }
      return Promise.reject({
        code: 'session_running',
        message: 'The Elder Scrolls V is running as instance inst-1; close it before changing an instance\u2019s INI files',
      });
    };
    mountTab();
    const panel = await screen.findByTestId('mod-ini-panel');
    const value = await within(panel).findByRole('textbox', { name: 'Value of fGamma in [Display]' });
    fireEvent.change(value, { target: { value: '2.2' } });
    fireEvent.click(within(panel).getByRole('button', { name: 'Save' }));

    expect(await screen.findByText('The game is running')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Change anyway' }));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenLastCalledWith(
        'games_mod_ini_set',
        expect.objectContaining({ path: MOD_INI.path, key: 'fGamma', value: '2.2', whileRunning: true }),
      ),
    );
    expect(await screen.findByRole('status')).toHaveTextContent("The mod's own file was not changed.");
  });

  it('leaves the change alone when the user says no', async () => {    replies.games_saves_set = () =>
      Promise.reject({ code: 'session_running', message: 'The Elder Scrolls V is running as instance inst-1' });
    mountTab();
    fireEvent.click(await screen.findByRole('button', { name: 'Use own saves' }));

    expect(await screen.findByText('The game is running')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenLastCalledWith('games_saves_set', {
        instanceId: 'inst-1',
        choice: 'own',
        whileRunning: false,
      }),
    );
    expect(screen.queryByRole('status')).toBeNull();
  });
});
