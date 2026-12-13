import { useLayoutEffect, useRef } from 'react';
import { OfflineBanner } from './offline-banner';
import { SandboxBanner } from './sandbox-banner';

/** CSS variable the app shell reads to start below the banners. */
export const TOP_BANNERS_HEIGHT_VAR = '--top-banners-height';

/**
 * The app-wide banners (offline, sandbox), stacked at the top of the window.
 * They are fixed, so they would cover the top of the sidebar and the page; their
 * combined height is published as `--top-banners-height` for the shell to pad
 * itself by. The height is measured rather than assumed because the text wraps
 * in a narrow window.
 */
export function TopBanners() {
  const ref = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const root = document.documentElement;
    const publish = () => root.style.setProperty(TOP_BANNERS_HEIGHT_VAR, `${el.offsetHeight}px`);
    publish();
    if (typeof ResizeObserver === 'undefined') {
      return () => { root.style.removeProperty(TOP_BANNERS_HEIGHT_VAR); };
    }
    const observer = new ResizeObserver(publish);
    observer.observe(el);
    return () => {
      observer.disconnect();
      root.style.removeProperty(TOP_BANNERS_HEIGHT_VAR);
    };
  }, []);

  return (
    <div ref={ref} className="fixed inset-x-0 top-0 z-30 flex flex-col">
      <OfflineBanner />
      <SandboxBanner />
    </div>
  );
}
