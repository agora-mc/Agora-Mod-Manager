import { describe, expect, it } from 'vitest';
import { versionText } from './catalogText';

describe('versionText', () => {
  it('shows a wildcard the way players write it', () => {
    expect(versionText('1.6.*')).toBe('1.6.x');
    expect(versionText('*')).toBe('any version');
    expect(versionText('1.6.1170')).toBe('1.6.1170');
  });
});
