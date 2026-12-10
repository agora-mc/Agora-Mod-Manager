/**
 * Linux launch setup for a Steam game or shortcut and for an external Wine or Proton launcher.
 *
 * Top to bottom: the sandbox warning when Steam runs games where the wrapper cannot reach them
 * (nothing Steam-specific below it then), the launch-options setup, which instance Steam's Play
 * button starts, the problems reading Steam's files, and the other-launcher route folded away
 * because only a player using Lutris, Heroic or Bottles needs it.
 */

import { useEffect, useState } from 'react';
import { Check, Copy, Loader2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import {
  gamesErrorMessage,
  getSteamLaunchInfo,
  isDefaultGameInstance,
  setDefaultGameInstance,
  type SteamLaunchInfo,
} from './api';
import { startGameLaunch, useGameLaunch } from './launchController';

function hasSteamStoreApp(info: SteamLaunchInfo): boolean {
  // Shortcut app IDs have the high bit set, and use a pending launch to select an instance.
  return !info.sandboxWarning && info.appId !== null && Number(info.appId) < 0x80000000;
}

export function SteamLaunchPanel({ instanceId }: { instanceId: string }) {
  const [info, setInfo] = useState<SteamLaunchInfo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  // The setup is collapsed once Steam already runs the wrapper: the player has done it.
  const [setupOpen, setSetupOpen] = useState(false);
  // Whether Steam starts this instance when it launches the game with nothing pending.
  const [isDefault, setIsDefault] = useState<boolean | null>(null);
  const [defaultError, setDefaultError] = useState<string | null>(null);
  const { busy } = useGameLaunch(instanceId);

  useEffect(() => {
    let live = true;
    setInfo(null);
    setError(null);
    setCopied(false);
    setSetupOpen(false);
    setIsDefault(null);
    setDefaultError(null);
    getSteamLaunchInfo(instanceId)
      .then((value) => {
        if (live) setInfo(value);
        if (live && value.supported && hasSteamStoreApp(value)) {
          isDefaultGameInstance(instanceId)
            .then((answer) => {
              if (live) setIsDefault(answer);
            })
            .catch((failure: unknown) => {
              if (live) setDefaultError(gamesErrorMessage(failure));
            });
        }
      })
      .catch((failure: unknown) => {
        if (live) setError(gamesErrorMessage(failure));
      });
    return () => {
      live = false;
    };
  }, [instanceId]);

  if (error !== null) {
    return (
      <p role="alert" className="text-sm text-destructive">
        The Steam launch options could not be read. {error}
      </p>
    );
  }
  if (info === null) {
    return (
      <p role="status" className="flex items-center gap-2 text-sm text-muted-foreground">
        <Loader2 className="size-4 animate-spin" aria-hidden="true" />
        Reading Steam's launch options…
      </p>
    );
  }
  if (!info.supported) return null;

  const makeDefault = async () => {
    setDefaultError(null);
    try {
      await setDefaultGameInstance(instanceId);
      setIsDefault(true);
    } catch (failure) {
      setDefaultError(gamesErrorMessage(failure));
    }
  };

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(info.expected);
      setCopied(true);
    } catch {
      setError('This window could not write to the clipboard. Select the text and copy it.');
    }
  };

  const launchOptions = (
    <div className="flex flex-wrap items-center gap-2">
      <code className="rounded bg-muted px-2 py-1 text-sm wrap-anywhere" data-testid="steam-launch-text">
        {info.expected}
      </code>
      <Button type="button" variant="outline" size="sm" onClick={() => void copy()}>
        {copied ? <Check aria-hidden="true" /> : <Copy aria-hidden="true" />}
        {copied ? 'Copied' : 'Copy'}
      </Button>
    </div>
  );

  const readFrom = info.files.length > 0 && (
    <p className="text-xs text-muted-foreground wrap-anywhere" data-testid="steam-launch-files">
      Read from {info.files.join(', ')}.
    </p>
  );

  return (
    <section
      aria-labelledby="steam-launch-heading"
      className="space-y-3 rounded-xl border border-border bg-card p-5"
      data-testid="steam-launch-panel"
    >
      <h3 id="steam-launch-heading" className="text-lg font-semibold">Playing on Linux</h3>

      {info.sandboxWarning != null && (
        <p
          role="note"
          className="rounded-lg border border-amber-500/50 bg-amber-500/10 p-3 text-sm text-amber-700 wrap-anywhere dark:text-amber-300"
          data-testid="steam-sandbox-warning"
        >
          {info.sandboxWarning}
        </p>
      )}

      {info.sandboxWarning == null && info.appId !== null && (
        <div className="space-y-1.5">
          {info.wrapperPresent ? (
            <>
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                <p className="flex items-center gap-1.5 text-sm text-green-700 dark:text-green-400">
                  <Check className="size-4 shrink-0" aria-hidden="true" />
                  Steam is set up to start this game through Agora.
                </p>
                <button
                  type="button"
                  aria-expanded={setupOpen}
                  onClick={() => setSetupOpen((open) => !open)}
                  className="text-xs font-medium text-muted-foreground underline-offset-4 hover:underline"
                >
                  Show setup
                </button>
              </div>
              {setupOpen && (
                <div className="space-y-1.5" data-testid="steam-setup">
                  <p className="text-sm text-muted-foreground">Launch options in Steam:</p>
                  {launchOptions}
                  {readFrom}
                </div>
              )}
            </>
          ) : (
            <>
              <p className="text-sm">
                One-time setup: in Steam, open the game's Properties → Launch Options and paste
                this:
              </p>
              {launchOptions}
              {info.configured !== null && (
                <p className="text-xs text-muted-foreground wrap-anywhere">
                  Its launch options are now: {info.configured}
                </p>
              )}
              {readFrom}
            </>
          )}
        </div>
      )}

      {hasSteamStoreApp(info) && (isDefault !== null || defaultError !== null) && (
        <div className="space-y-1.5" data-testid="steam-default">
          {isDefault === true && (
            <p className="flex items-center gap-1.5 text-sm text-green-700 dark:text-green-400">
              <Check className="size-4 shrink-0" aria-hidden="true" />
              Steam's Play button starts this instance.
            </p>
          )}
          {isDefault === false && (
            <>
              <p className="text-sm text-muted-foreground">
                Steam's Play button starts this instance only when you press Launch here first.
              </p>
              <Button type="button" variant="outline" size="sm" onClick={() => void makeDefault()}>
                Make Play in Steam start this one
              </Button>
            </>
          )}
          {defaultError !== null && (
            <p role="alert" className="text-xs text-destructive">{defaultError}</p>
          )}
        </div>
      )}

      {info.problems.length > 0 && (
        <ul role="alert" className="space-y-1 text-xs text-destructive wrap-anywhere">
          {info.problems.map((problem) => (
            <li key={problem}>{info.appId === null ? problem : `Could not read ${problem}`}</li>
          ))}
        </ul>
      )}

      <details className="space-y-1.5">
        <summary className="cursor-pointer text-sm font-medium text-muted-foreground underline-offset-4 hover:underline">
          Using Lutris, Heroic or Bottles?
        </summary>
        <div className="space-y-1.5 pt-1.5">
          <p className="text-sm text-muted-foreground">
            Set the launcher's command prefix (or wrapper) to <code>agora games wrap</code>, press
            the button, then start the game from that launcher within two minutes.
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={busy}
            onClick={() => void startGameLaunch(instanceId, { viaLauncher: true })}
          >
            Launch with another launcher
          </Button>
        </div>
      </details>
    </section>
  );
}
