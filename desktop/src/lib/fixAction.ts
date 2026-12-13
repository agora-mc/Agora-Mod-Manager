import { openSettingsSection, type SettingsSectionTarget } from './settingsSection';

/**
 * What the desktop can offer for an error it was handed.
 *
 * Core says what happened; how to fix it is each frontend's business. The error's code is the
 * typed channel between them: the CLI turns the same code into the command its users can run, and
 * the desktop into a button, because only the frontend knows what it can actually do. A message
 * that told the desktop to run a command, or to change a setting by its internal key, was the two
 * of them mixed up (A3/L9).
 */
export interface FixSuggestion {
  /** The button's words: what pressing it does, not what the setting is called internally. */
  label: string;
  /** The Settings section that holds the control. */
  target: SettingsSectionTarget;
}

/** The fix the desktop can offer for `code`, or `null` when it can only report the failure. */
export function fixForErrorCode(code: string | null | undefined): FixSuggestion | null {
  switch (code) {
    // The official launcher could not be found, so there is nothing to hand the launch to.
    case 'ERR_MOJANG_NOT_FOUND':
      return {
        label: 'Set the launcher path in Settings',
        target: { tab: 'launching', page: 'mode' },
      };
    // Direct launch needs a Microsoft sign-in.
    case 'ERR_MSA_AUTH_REQUIRED':
      return {
        label: 'Sign in with Microsoft',
        target: { tab: 'accounts', page: 'sign-in' },
      };
    default:
      return null;
  }
}

/** Open the Settings section a fix names. */
export function applyFix(fix: FixSuggestion): void {
  openSettingsSection(fix.target);
}
