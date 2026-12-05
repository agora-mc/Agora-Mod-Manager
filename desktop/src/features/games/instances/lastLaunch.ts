/**
 * The one line the Instances page shows for the last launch through `agora games wrap`.
 *
 * The wrapper's own account of a launch goes to its log, because Steam throws a game's standard
 * error away; this is the same outcome, said in one sentence. It never claims the mods were shown
 * when they were not: the view, a step down to linked or copied files, and a launch the wrapper
 * left untouched are three different lines.
 */

import type { LastWrapInfo } from './api';

/** The line for a wrapper launch, or null when there is nothing to say. */
export function lastLaunchLine(info: LastWrapInfo): string | null {
  if (!info.supported || info.at === null) return null;
  if (!info.modsApplied) {
    return info.note === null
      ? 'Last launch: without your mods.'
      : `Last launch: without your mods: ${info.note}.`;
  }
  if (info.note === null) return 'Last launch: with your mods (Linux view).';
  // A step down still shows the instance's content, but from the deployment folder instead of the
  // overlay, so the line says which and why.
  const from = info.mechanism === '' ? 'from the instance folder' : `from ${info.mechanism}`;
  return `Last launch: with your mods, ${from}: ${info.note}.`;
}
