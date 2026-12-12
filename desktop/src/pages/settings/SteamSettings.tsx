import { invoke } from '@tauri-apps/api/core';
import { useEffect, useId, useState } from 'react';
import { Button } from '../../components/ui/button';
import { formatError, getSetting, pickDirectory, setSetting } from '../../lib/tauri';

const toolScaleKey = 'linux_windows_tool_scale';
const toolScales = ['auto', '100', '125', '150', '175', '200'];

function WindowsToolScale() {
  const [scale, setScale] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    getSetting(toolScaleKey).then((value) => {
      if (!active) return;
      if (typeof value !== 'string' || !toolScales.includes(value)) {
        throw new Error('Agora could not read the Windows tool scale.');
      }
      setScale(value);
    }).catch((error: unknown) => { if (active) setError(formatError(error)); });
    return () => { active = false; };
  }, []);

  async function save(value: string) {
    setSaving(true);
    setError(null);
    try {
      await setSetting(toolScaleKey, value);
      setScale(value);
    } catch (error) {
      setError(formatError(error));
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className="space-y-1">
      <label className="flex flex-wrap items-center justify-between gap-2 text-sm">
        Windows tool scale on Linux
        <select className="rounded-md border border-border bg-background px-2 py-1"
          value={scale ?? ''} disabled={scale === null || saving}
          onChange={(event) => void save(event.target.value)}>
          {scale === null && <option value="">{error ? 'Unavailable' : 'Loading…'}</option>}
          {toolScales.map((value) => (
            <option key={value} value={value}>{value === 'auto' ? 'Auto (follow the screen)' : `${value}%`}</option>
          ))}
        </select>
      </label>
      {error && <p role="alert" className="text-xs text-destructive">{error}</p>}
    </div>
  );
}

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
  // Said when the folder picker came back without a folder, so the button is
  // never silent: a cancelled picker and one that could not open look the same here.
  const [notice, setNotice] = useState<string | null>(null);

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
    setNotice(null);
    try {
      const path = connection?.path ?? await pickDirectory('Choose your Steam folder');
      if (!path) {
        setNotice('No folder was chosen, so nothing changed. Connect Steam opens a folder picker: choose the folder Steam is installed in.');
        return;
      }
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
        {notice && <p>{notice}</p>}
      </div>
      {error && <p role="alert" className="text-xs text-destructive">{error}</p>}
      <Button type="button" variant="outline" size="sm" disabled={busy} onClick={() => void change()}>
        Connect Steam…
      </Button>
      {navigator.platform.startsWith('Linux') && <WindowsToolScale />}
    </section>
  );
}
