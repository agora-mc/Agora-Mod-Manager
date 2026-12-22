import { act, renderHook, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { CatalogEntry } from './api';
import { downloadsItself, useBulkInstallQueue } from './useBulkInstallQueue';

function entry(id: string, downloadStrategy: string): CatalogEntry {
  return {
    id,
    name: id,
    author: null,
    description: null,
    downloadStrategy,
    status: 'ok',
    pageUrl: downloadStrategy === 'manual_link' ? `https://www.nexusmods.com/skyrimspecialedition/mods/${id}` : null,
    compatibility: [],
    contentType: 'mod',
    upvotes: 0,
    downvotes: 0,
    netScore: 0,
    isImmune: false,
    voteIssueNumber: null,
    curatorNote: null,
    categories: [],
    dateAdded: null,
  };
}

/** An install that settles when the test says so, recording the order it was asked in. */
function controlledInstall() {
  const started: string[] = [];
  const pending = new Map<string, { resolve: () => void; reject: (error: unknown) => void }>();
  const install = vi.fn((target: CatalogEntry) => {
    started.push(target.id);
    return new Promise<void>((resolve, reject) => pending.set(target.id, { resolve, reject }));
  });
  return { install, started, pending };
}

describe('useBulkInstallQueue', () => {
  it('knows which entries Agora downloads itself', () => {
    expect(downloadsItself(entry('a', 'github_release'))).toBe(true);
    expect(downloadsItself(entry('b', 'direct_hash'))).toBe(true);
    expect(downloadsItself(entry('c', 'manual_link'))).toBe(false);
  });

  it('an empty selection does nothing', () => {
    const { install } = controlledInstall();
    const { result } = renderHook(() => useBulkInstallQueue(install));
    let started = true;
    act(() => {
      started = result.current.start([]);
    });
    expect(started).toBe(false);
    expect(install).not.toHaveBeenCalled();
    expect(result.current.running).toBe(false);
    expect(result.current.manual).toBeNull();
  });

  it('installs the direct ones one after another, in order', async () => {
    const { install, started, pending } = controlledInstall();
    const { result } = renderHook(() => useBulkInstallQueue(install));
    act(() => {
      result.current.start([entry('one', 'github_release'), entry('two', 'direct_hash'), entry('three', 'github_release')]);
    });
    await waitFor(() => expect(started).toEqual(['one']));
    expect(result.current.direct).toMatchObject({ position: 1, total: 3 });

    await act(async () => pending.get('one')!.resolve());
    await waitFor(() => expect(started).toEqual(['one', 'two']));
    expect(result.current.direct).toMatchObject({ position: 2, total: 3 });
    await act(async () => pending.get('two')!.resolve());
    await act(async () => pending.get('three')!.resolve());
    await waitFor(() => expect(result.current.running).toBe(false));
    expect(started).toEqual(['one', 'two', 'three']);
  });

  it('a failure does not stop the rest', async () => {
    const { install, started, pending } = controlledInstall();
    const { result } = renderHook(() => useBulkInstallQueue(install));
    act(() => {
      result.current.start([entry('one', 'github_release'), entry('two', 'github_release')]);
    });
    await waitFor(() => expect(started).toEqual(['one']));
    await act(async () => pending.get('one')!.reject(new Error('hash mismatch')));
    await waitFor(() => expect(started).toEqual(['one', 'two']));
    await act(async () => pending.get('two')!.resolve());
    await waitFor(() => expect(result.current.running).toBe(false));
  });

  it('opens the manual ones one at a time; closing one opens the next', async () => {
    const { install } = controlledInstall();
    const { result } = renderHook(() => useBulkInstallQueue(install));
    act(() => {
      result.current.start([entry('skyui', 'manual_link'), entry('skse', 'github_release'), entry('ussep', 'manual_link')]);
    });
    expect(result.current.manual?.id).toBe('skyui');
    expect(result.current.manualPosition).toEqual({ index: 1, total: 2 });
    // The direct one starts at the same time, without waiting for the dialogs.
    await waitFor(() => expect(install).toHaveBeenCalledWith(expect.objectContaining({ id: 'skse' })));
    expect(install).toHaveBeenCalledTimes(1);

    act(() => result.current.closeManual());
    expect(result.current.manual?.id).toBe('ussep');
    expect(result.current.manualPosition).toEqual({ index: 2, total: 2 });
    act(() => result.current.closeManual());
    expect(result.current.manual).toBeNull();
    expect(result.current.manualPosition).toBeNull();
  });

  it('starts no second run while one is going', async () => {
    const { install, started, pending } = controlledInstall();
    const { result } = renderHook(() => useBulkInstallQueue(install));
    act(() => {
      result.current.start([entry('one', 'github_release')]);
    });
    let second = true;
    act(() => {
      second = result.current.start([entry('two', 'github_release')]);
    });
    expect(second).toBe(false);
    await act(async () => pending.get('one')!.resolve());
    await waitFor(() => expect(result.current.running).toBe(false));
    expect(started).toEqual(['one']);
  });
});
