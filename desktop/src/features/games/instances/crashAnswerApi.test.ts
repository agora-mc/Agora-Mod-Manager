import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { listCrashAnswers } from './crashAnswerApi';

function fixture(name: string): unknown {
  return JSON.parse(readFileSync(resolve(process.cwd(), 'src/features/games/instances/fixtures', name), 'utf8'));
}

beforeEach(() => {
  invokeMock.mockReset();
});

describe('listCrashAnswers', () => {
  it('accepts the list the desktop command really sends (fixtures/crash-answer-list.json, pinned by a Rust test)', async () => {
    const reply = fixture('crash-answer-list.json');
    invokeMock.mockResolvedValueOnce(reply);
    await expect(listCrashAnswers('inst')).resolves.toEqual(reply);
  });

  it('rejects a list whose verdict it does not know rather than showing no crash', async () => {
    invokeMock.mockResolvedValueOnce({ answers: [], latestVerdict: { kind: 'melted' }, retainedCrashes: 20 });
    await expect(listCrashAnswers('inst')).rejects.toThrow('list_crash_answers did not return what the crash screen expects.');
  });

  it('rejects a reply that is not a list at all', async () => {
    invokeMock.mockResolvedValueOnce(null);
    await expect(listCrashAnswers('inst')).rejects.toThrow('list_crash_answers did not return what the crash screen expects.');
  });
});
