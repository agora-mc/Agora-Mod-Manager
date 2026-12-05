import { invoke } from '@tauri-apps/api/core';
import { useEffect, useId, useState } from 'react';
import { Button } from '../../components/ui/button';
import { formatError, pickDirectory } from '../../lib/tauri';

interface SteamRoot {
  path: string;
  source: 'found' | 'connected';
  valid: boolean;
  sandbox_warning?: string | null;
}

/** The Steam roots from the backend, or an error naming what was wrong: a reply of another shape
 * is shown as an error, never read as "no Steam". */
export function parseSteamRoots(value: unknown): SteamRoot[] {
  if (!Array.isArray(value)) throw new Error('Agora could not read where Steam is: the reply was not a list.');
  return value.map((entry, index) => {
    const root = entry as Partial<SteamRoot> | null;
    if (!root || typeof root.path !== 'string' || typeof root.valid !== 'boolean'
      || (root.source !== 'found' && root.source !== 'connected')
      || (root.sandbox_warning != null && typeof root.sandbox_warning !== 'string')) {
      throw new Error(`Agora could not read where Steam is: entry ${index + 1} is not a Steam folder.`);
    }
    return root.sandbox_warning
      ? { path: root.path, source: root.source, valid: root.valid, sandbox_warning: root.sandbox_warning }
      : { path: root.path, source: root.source, valid: root.valid };
  });
}

export function SteamSettings({ onChange }: { onChange?: () => void }) {
  const heading = useId();
  const [roots, setRoots] = useState<SteamRoot[]>([]);
  const [busy, setBusy] = useState(true);
  const [checked, setChecked] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    invoke<unknown>('games_steam_status')
      .then((status) => {
        if (active) {
          setRoots(parseSteamRoots(status));
          setChecked(true);
        }
      })
      .catch((error: unknown) => { if (active) setError(formatError(error)); })
      .finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, []);

  async function change(connection?: SteamRoot) {
    setBusy(true);
    setError(null);
    try {
      const path = connection?.path ?? await pickDirectory('Choose your Steam folder');
      if (!path) return;
      const status = connection
        ? await invoke<unknown>('games_steam_disconnect', { path })
        : await invoke<unknown>('games_steam_connect', { path });
      setRoots(parseSteamRoots(status));
      setChecked(true);
      onChange?.();
    } catch (error) {
      setError(formatError(error));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section aria-labelledby={heading} className="space-y-2 rounded-lg border border-border p-3">
      <h3 id={heading} className="text-sm font-medium">Steam</h3>
      <div aria-live="polite" className="space-y-2 text-xs text-muted-foreground">
        {!checked && busy && <p>Checking Steam…</p>}
        {checked && !roots.some((root) => root.valid) && <p>Steam: not found</p>}
        {roots.map((root) => (
          <div key={root.path} className="flex flex-wrap items-center justify-between gap-2">
            <p className="min-w-0 break-all">
              {root.valid ? `Steam: found at ${root.path}` : `Steam: unavailable at ${root.path}`}
            </p>
            {root.source === 'connected' && (
              <Button type="button" variant="outline" size="sm" disabled={busy}
                aria-label={`Disconnect ${root.path}`} onClick={() => void change(root)}>
                Disconnect
              </Button>
            )}
            {root.sandbox_warning && <p className="basis-full text-foreground">{root.sandbox_warning}</p>}
          </div>
        ))}
      </div>
      {error && <p role="alert" className="text-xs text-destructive">{error}</p>}
      <Button type="button" variant="outline" size="sm" disabled={busy} onClick={() => void change()}>
        Connect Steam…
      </Button>
    </section>
  );
}
