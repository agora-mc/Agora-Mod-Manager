import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));

import { getCrashAnswer, listCrashAnswers } from './crashAnswerApi';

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

describe('getCrashAnswer', () => {
  it('accepts the answer the desktop command really sends (fixtures/crash-answer-detail.json, pinned by a Rust test)', async () => {
    const reply = fixture('crash-answer-detail.json');
    invokeMock.mockResolvedValueOnce(reply);
    await expect(getCrashAnswer('session-1')).resolves.toEqual(reply);
  });

  it('rejects an answer whose next step it does not know', async () => {
    const reply = fixture('crash-answer-detail.json') as { answer: { next: { kind: string } } };
    reply.answer.next.kind = 'reinstall_windows';
    invokeMock.mockResolvedValueOnce(reply);
    await expect(getCrashAnswer('session-1')).rejects.toThrow('get_crash_answer did not return what the crash screen expects.');
  });

  it('rejects an answer whose headline has no English text', async () => {
    const reply = fixture('crash-answer-detail.json') as { answer: { headline: Record<string, string> } };
    reply.answer.headline = { de: 'Das Spiel ist abgestürzt.' };
    invokeMock.mockResolvedValueOnce(reply);
    await expect(getCrashAnswer('session-1')).rejects.toThrow('get_crash_answer did not return what the crash screen expects.');
  });
});
