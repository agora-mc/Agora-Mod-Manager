import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import { fixForErrorCode } from '@/lib/fixAction';
import { SETTINGS_SECTION_EVENT } from '@/lib/settingsSection';
import { LaunchFailureNotice } from './LaunchFailureNotice';

describe('a launch failure shown where Play was pressed', () => {
  it('says what happened and offers the Settings section that fixes a missing launcher', () => {
    const onOpenSettings = vi.fn();
    window.addEventListener(SETTINGS_SECTION_EVENT, onOpenSettings);
    render(
      <LaunchFailureNotice
        message="Minecraft Launcher not found. Please install it or set its path in Settings."
        code="ERR_MOJANG_NOT_FOUND"
      />,
    );

    expect(screen.getByText('The game did not start')).toBeTruthy();
    const button = screen.getByRole('button', { name: 'Set the launcher path in Settings' });
    fireEvent.click(button);
    expect(onOpenSettings).toHaveBeenCalledTimes(1);
    window.removeEventListener(SETTINGS_SECTION_EVENT, onOpenSettings);
  });

  it('offers nothing to press when the desktop has no fix for the code', () => {
    render(<LaunchFailureNotice message="Something else went wrong." code="ERR_SOMETHING" />);
    expect(screen.queryAllByRole('button')).toHaveLength(0);
    expect(screen.getByText('Something else went wrong.')).toBeTruthy();
  });
});

describe('which codes the desktop can act on', () => {
  it('names the control that fixes each one, in the words its own screen uses', () => {
    // The labels are buttons, so they say what pressing them does rather than naming a setting.
    expect(fixForErrorCode('ERR_MOJANG_NOT_FOUND')?.label).toBe('Set the launcher path in Settings');
    expect(fixForErrorCode('ERR_MSA_AUTH_REQUIRED')?.label).toBe('Sign in with Microsoft');
    // Anything else is only reported: a button that cannot help is worse than none.
    expect(fixForErrorCode('ERR_INSTANCE_LAUNCH_INDETERMINATE')).toBeNull();
    expect(fixForErrorCode(null)).toBeNull();
  });
});
