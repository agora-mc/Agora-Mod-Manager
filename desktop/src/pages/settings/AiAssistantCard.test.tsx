import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));
vi.mock('@tauri-apps/api/app', () => ({ getVersion: () => invokeMock('plugin:app|version') }));

import { AiAssistantCard, assistantMessage, releasePageFor } from './AiAssistantCard';

describe('AiAssistantCard', () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it('copies a message naming the bundled CLI by full path', async () => {
    invokeMock.mockResolvedValue({ path: 'C:\\Program Files\\Agora\\agora.exe', temporary: false });
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });

    render(<AiAssistantCard />);
    expect(await screen.findByTestId('ai-assistant-cli-path')).toHaveTextContent('C:\\Program Files\\Agora\\agora.exe');
    expect(screen.queryByText(/only works while Agora is open/)).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Copy message' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(assistantMessage('C:\\Program Files\\Agora\\agora.exe')));
    expect(invokeMock).toHaveBeenCalledWith('bundled_cli_path');
  });

  it('warns that an AppImage path is temporary', async () => {
    invokeMock.mockResolvedValue({ path: '/tmp/.mount_x/usr/bin/agora', temporary: true });
    render(<AiAssistantCard />);
    expect(await screen.findByText(/only works while Agora is open/)).toBeInTheDocument();
  });

  it("points at this version's release when this build has no CLI", async () => {
    invokeMock.mockImplementation(async (command: string) => (command === 'plugin:app|version' ? '0.9.9' : null));
    render(<AiAssistantCard />);
    await waitFor(() => expect(screen.getByRole('link', { name: "this version's release page" })).toHaveAttribute(
      'href',
      expect.stringMatching(/\/releases\/tag\/v0\.9\.9$/),
    ));
    expect(screen.queryByRole('button', { name: 'Copy message' })).not.toBeInTheDocument();
  });

  it('on Windows, says the setup offers the tool', async () => {
    const platform = vi.spyOn(navigator, 'platform', 'get').mockReturnValue('Win32');
    try {
      invokeMock.mockResolvedValue(null);
      render(<AiAssistantCard />);
      expect(await screen.findByTestId('ai-assistant-no-cli')).toHaveTextContent(
        'run Agora\'s setup again and tick “Also install the command-line tool”',
      );
    } finally {
      platform.mockRestore();
    }
  });

  it('falls back to the release list when the version is unknown', () => {
    expect(releasePageFor(null)).toMatch(/\/releases$/);
    expect(releasePageFor('1.2.3')).toMatch(/\/releases\/tag\/v1\.2\.3$/);
  });
});

describe('assistantMessage', () => {
  it('quotes the path and asks for the skill guide', () => {
    expect(assistantMessage('/usr/bin/agora')).toBe(
      'Agora\'s command-line tool is installed at "/usr/bin/agora". Run it with the argument "skill" '
      + 'and follow the guide it prints. Then help me with: ',
    );
  });
});
