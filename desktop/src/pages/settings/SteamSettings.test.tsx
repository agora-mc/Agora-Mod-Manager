import { invoke } from '@tauri-apps/api/core';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { expect, test, vi } from 'vitest';
import { parseSteamRoots, SteamSettings } from './SteamSettings';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

test('connects and disconnects the Steam folder picked by the player', async () => {
  const path = '/home/player/Steam';
  const mock = vi.mocked(invoke);
  mock.mockReset();
  mock.mockImplementation(async (command) => {
    switch (command) {
      case 'games_steam_status':
      case 'games_steam_disconnect':
        return [];
      case 'pick_directory':
        return path;
      case 'games_steam_connect':
        return [{ path, source: 'connected', valid: true }];
      default:
        throw new Error(`Unexpected command ${command}`);
    }
  });

  render(<SteamSettings />);
  await screen.findByText('Steam: not found');
  fireEvent.click(screen.getByRole('button', { name: 'Connect Steam…' }));
  await screen.findByText(`Steam: found at ${path}`);
  expect(mock).toHaveBeenCalledWith('games_steam_connect', { path });
  fireEvent.click(screen.getByRole('button', { name: /Disconnect/ }));
  await screen.findByText('Steam: not found');
  expect(mock).toHaveBeenCalledWith('games_steam_disconnect', { path });
});

test('keeps an unavailable connection visible when a new folder is refused', async () => {
  const mock = vi.mocked(invoke);
  mock.mockReset();
  mock.mockImplementation(async (command) => {
    switch (command) {
      case 'games_steam_status':
        return [{ path: '/gone', source: 'connected', valid: false }];
      case 'pick_directory':
        return '/wrong-folder';
      case 'games_steam_connect':
        throw new Error('Pick a Steam root.');
      default:
        throw new Error(`Unexpected command ${command}`);
    }
  });
  render(<SteamSettings />);
  await screen.findByText('Steam: not found');
  fireEvent.click(screen.getByRole('button', { name: 'Connect Steam…' }));
  await waitFor(() => expect(screen.getByRole('alert')).toHaveTextContent('Pick a Steam root.'));
  expect(screen.getByRole('button', { name: /Disconnect.*\/gone/ })).toBeVisible();
});

test('says so when the folder picker comes back without a folder', async () => {
  const mock = vi.mocked(invoke);
  mock.mockReset();
  mock.mockImplementation(async (command) => {
    switch (command) {
      case 'games_steam_status':
        return [];
      case 'pick_directory':
        return null;
      default:
        throw new Error(`Unexpected command ${command}`);
    }
  });
  render(<SteamSettings />);
  await screen.findByText('Steam: not found');
  fireEvent.click(screen.getByRole('button', { name: 'Connect Steam…' }));
  await screen.findByText(/No folder was chosen, so nothing changed/);
  expect(mock).not.toHaveBeenCalledWith('games_steam_connect', expect.anything());
});

test('parseSteamRoots refuses a reply that is not a list of Steam folders, rather than reading it as no Steam', () => {
    expect(() => parseSteamRoots(null)).toThrow(/not a list/);
    expect(() => parseSteamRoots([{ path: '/x', source: 'elsewhere', valid: true }])).toThrow(/entry 1/);
    expect(parseSteamRoots([{ path: '/home/u/snap/steam/common/.local/share/Steam', source: 'found', valid: true }]))
      .toEqual([{ path: '/home/u/snap/steam/common/.local/share/Steam', source: 'found', valid: true }]);
});
