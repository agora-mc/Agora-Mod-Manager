import { useEffect, useState } from 'react';
import { getGovernanceConfig, type GovernanceConfig } from '../lib/tauri';

export function SandboxBanner() {
  const [config, setConfig] = useState<GovernanceConfig | null>(null);

  useEffect(() => {
    let cancelled = false;
    getGovernanceConfig()
      .then((c) => {
        if (!cancelled) setConfig(c);
      })
      .catch(() => {});
    return () => { cancelled = true; };
  }, []);

  if (!config) return null;

  const isSandbox = config.environment === 'sandbox';
  const isDevReg = config.development_registry;

  if (!isSandbox && !isDevReg) return null;

  let bannerText = '';
  if (isSandbox) {
    bannerText = 'Sandbox governance active - ' + config.repository;
  }
  if (isDevReg) {
    if (isSandbox) {
      bannerText += ' | Development catalog';
    } else {
      bannerText = 'Development catalog - ' + config.repository;
    }
  }

  return (
    <div
      className="flex items-center border-b px-4 py-2 text-sm shadow-lg"
      style={{
        backgroundColor: 'hsl(var(--amber-900))',
        borderColor: 'hsl(var(--amber-700))',
        color: 'hsl(var(--amber-100))',
      }}
      role="status"
      aria-live="polite"
    >
      <span className="text-xs leading-snug truncate">{bannerText}</span>
    </div>
  );
}
