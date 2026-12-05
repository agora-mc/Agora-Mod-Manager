import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { addGameFolder, discoverGames, GAMES_CHANGED_EVENT, removeGameFolder } from './api';

describe('discoverGames', () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it('returns the folders and warnings the backend reports', async () => {
    const scan = {
      folders: [{ path: 'D:\\Games\\Skyrim', present: true }],
      warnings: [{ store: 'steam', message: 'appmanifest_489830.acf could not be read' }],
    };
    invokeMock.mockResolvedValueOnce(scan);
    await expect(discoverGames()).resolves.toEqual(scan);
    expect(invokeMock).toHaveBeenCalledWith('games_discover');
  });

  it.each([
    ['null (an unmocked command answers this)', null],
    ['a folder without a present flag', { folders: [{ path: 'D:\\Games' }], warnings: [] }],
    ['warnings that are not a list', { folders: [], warnings: 'steam' }],
    ['a warning without a message', { folders: [], warnings: [{ store: 'steam' }] }],
  ])('rejects %s rather than reading it as nothing found', async (_label, reply) => {
    invokeMock.mockResolvedValueOnce(reply);
    await expect(discoverGames()).rejects.toThrow('games_discover did not return the folders and warnings.');
  });

  it('announces the scan on success, so a game found since launch is offered', async () => {
    invokeMock.mockResolvedValueOnce({ folders: [], warnings: [] });
    const heard = vi.fn();
    window.addEventListener(GAMES_CHANGED_EVENT, heard);
    try {
      await discoverGames();
      expect(heard).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener(GAMES_CHANGED_EVENT, heard);
    }
  });

  it('announces nothing when the scan failed', async () => {
    invokeMock.mockResolvedValueOnce(null);
    const heard = vi.fn();
    window.addEventListener(GAMES_CHANGED_EVENT, heard);
    try {
      await expect(discoverGames()).rejects.toThrow('did not return the folders and warnings');
      expect(heard).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener(GAMES_CHANGED_EVENT, heard);
    }
  });
});

describe('addGameFolder', () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it('sends the picked path and returns the folder core accepted', async () => {
    const added = { path: 'D:\\Games\\Skyrim', gameId: 'skyrim-se', gameName: 'Skyrim Special Edition' };
    invokeMock.mockResolvedValueOnce(added);
    await expect(addGameFolder('D:\\Games\\Skyrim')).resolves.toEqual(added);
    expect(invokeMock).toHaveBeenCalledWith('games_add_folder', { path: 'D:\\Games\\Skyrim' });
  });

  it('rejects a reply that does not confirm the folder', async () => {
    invokeMock.mockResolvedValueOnce({ path: 'D:\\Games\\Skyrim' });
    await expect(addGameFolder('D:\\Games\\Skyrim')).rejects.toThrow('did not confirm');
  });

  it('passes a refusal from core through unchanged', async () => {
    const refusal = { code: 'core_failed', message: 'No game Agora knows is in D:\\Docs.', coreCode: 'ERR_GAME_FOLDER_NOT_A_GAME' };
    invokeMock.mockRejectedValueOnce(refusal);
    await expect(addGameFolder('D:\\Docs')).rejects.toMatchObject({ coreCode: 'ERR_GAME_FOLDER_NOT_A_GAME' });
  });

  it('announces the new folder on success, so the game switcher follows it', async () => {
    invokeMock.mockResolvedValueOnce({ path: 'D:\\Games\\Skyrim', gameId: 'skyrim-se', gameName: 'Skyrim Special Edition' });
    const heard = vi.fn();
    window.addEventListener(GAMES_CHANGED_EVENT, heard);
    try {
      await addGameFolder('D:\\Games\\Skyrim');
      expect(heard).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener(GAMES_CHANGED_EVENT, heard);
    }
  });

  it('announces nothing when the folder was refused', async () => {
    invokeMock.mockResolvedValueOnce({ path: 'D:\\Games\\Skyrim' });
    const heard = vi.fn();
    window.addEventListener(GAMES_CHANGED_EVENT, heard);
    try {
      await expect(addGameFolder('D:\\Games\\Skyrim')).rejects.toThrow('did not confirm');
      expect(heard).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener(GAMES_CHANGED_EVENT, heard);
    }
  });
});

describe('removeGameFolder', () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it('resolves with the path that was removed', async () => {
    invokeMock.mockResolvedValueOnce('D:\\Games\\Skyrim');
    await expect(removeGameFolder('d:\\games\\skyrim\\')).resolves.toBe('D:\\Games\\Skyrim');
    expect(invokeMock).toHaveBeenCalledWith('games_remove_folder', { path: 'd:\\games\\skyrim\\' });
  });

  it.each([
    ['null', null],
    ['an object', { removed: 'D:\\Games' }],
  ])('rejects %s rather than reading it as removed', async (_label, reply) => {
    invokeMock.mockResolvedValueOnce(reply);
    await expect(removeGameFolder('D:\\Games')).rejects.toThrow('did not confirm the folder was removed');
  });

  it('announces the removal on success, so the game switcher drops the game', async () => {
    invokeMock.mockResolvedValueOnce('D:\\Games\\Skyrim');
    const heard = vi.fn();
    window.addEventListener(GAMES_CHANGED_EVENT, heard);
    try {
      await removeGameFolder('D:\\Games\\Skyrim');
      expect(heard).toHaveBeenCalledTimes(1);
    } finally {
      window.removeEventListener(GAMES_CHANGED_EVENT, heard);
    }
  });
});
