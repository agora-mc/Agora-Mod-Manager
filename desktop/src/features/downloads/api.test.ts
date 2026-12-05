import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { addDownload, listNewDownloads } from './api';

function fixture(name: string): unknown {
  return JSON.parse(readFileSync(resolve(process.cwd(), 'src/features/downloads/fixtures', name), 'utf8'));
}

beforeEach(() => {
  invokeMock.mockReset();
});

describe('addDownload', () => {
  it('accepts the added reply the desktop command really sends (fixtures/download-add.json, pinned by a Rust test)', async () => {
    const reply = fixture('download-add.json');
    invokeMock.mockResolvedValueOnce(reply);
    await expect(addDownload('a'.repeat(64))).resolves.toEqual(reply);
  });

  it('accepts the needs-installer reply the desktop command really sends (fixtures/download-add-installer.json)', async () => {
    const reply = fixture('download-add-installer.json');
    invokeMock.mockResolvedValueOnce(reply);
    await expect(addDownload('a'.repeat(64))).resolves.toEqual(reply);
  });

  it('rejects an outcome it does not know rather than reporting an add', async () => {
    invokeMock.mockResolvedValueOnce({ status: 'stored', itemId: 'b'.repeat(64) });
    await expect(addDownload('a'.repeat(64))).rejects.toThrow('downloads_add returned an unknown outcome.');
  });

  it('rejects an outcome that names no item', async () => {
    invokeMock.mockResolvedValueOnce({ status: 'added' });
    await expect(addDownload('a'.repeat(64))).rejects.toThrow('downloads_add returned an unknown outcome.');
  });
});

describe('listNewDownloads', () => {
  it('rejects a reply that is not a list of rows', async () => {
    invokeMock.mockResolvedValueOnce([{ path: '/downloads/a.zip' }]);
    await expect(listNewDownloads()).rejects.toThrow('downloads_list did not return a list of new downloads.');
  });
});
