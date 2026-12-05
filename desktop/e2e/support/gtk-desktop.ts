import type { LaunchOptions, Locator, Page } from '@playwright/test';

/**
 * A plain GTK desktop, as the Tauri window sees it on a full Ubuntu install.
 *
 * Two differences from the default CI browser matter to layout, and both are real rather than an
 * invented scenario:
 *
 * - The GTK theme in use draws *classic* scrollbars: a bar next to the content, taking width from
 *   the box that scrolls, instead of the overlay bars WebView2 draws on Windows. Playwright's
 *   headless Chromium starts with `--hide-scrollbars`, which makes every bar zero-width and hides
 *   exactly this class of bug, so the tests drop that flag and get the browser's ordinary 15px
 *   classic bars back.
 * - Ubuntu's default UI font (Ubuntu Sans / DejaVu Sans) is wider than Segoe UI. The app ships
 *   Verdana as its "Readable" UI font, so a wide font is a configuration the product supports;
 *   using it here keeps the simulation to something the app itself can be in.
 */
export const CLASSIC_SCROLLBARS: LaunchOptions = {
  ignoreDefaultArgs: ['--hide-scrollbars'],
};

const WIDE_FONT_CSS = `
  :root { --font-ui: Verdana, Tahoma, Arial, sans-serif; }
`;

/** The wider UI font Ubuntu gives the app. Call it after `goto`, before opening a dialog. */
export async function useWideUbuntuFont(page: Page): Promise<void> {
  await page.addStyleTag({ content: WIDE_FONT_CSS });
}

/** The width a classic scrollbar takes from the box that scrolls, as measured in this browser. */
export async function classicScrollbarWidth(page: Page): Promise<number> {
  return page.evaluate(() => {
    const host = document.createElement('div');
    host.style.cssText = 'position:fixed;left:0;top:0;width:100px;height:60px;overflow:auto';
    const inner = document.createElement('div');
    inner.style.cssText = 'width:300px;height:200px';
    host.appendChild(inner);
    document.body.appendChild(host);
    const width = host.offsetWidth - host.clientWidth;
    host.remove();
    return width;
  });
}

export interface HorizontalOverflow {
  /** A short way to name the element in a failure: `<tag>[data-testid].classes`. */
  element: string;
  overflowX: string;
  scrollWidth: number;
  clientWidth: number;
  /** How many pixels wider the content is than the box: what a horizontal scrollbar appears for. */
  by: number;
}

/**
 * Every box inside `root` (the root included) whose content is wider than the box where a
 * horizontal scrollbar could appear: `overflow-x` is `auto` or `scroll`, or the box is the root.
 * `overflow-y: auto` on its own makes the browser compute `overflow-x: auto` too, which is what
 * turns a few pixels of overflow into a visible bar.
 */
export async function horizontalOverflow(root: Locator): Promise<HorizontalOverflow[]> {
  return root.evaluate((rootElement) => {
    const describeElement = (element: Element): string => {
      const tag = element.tagName.toLowerCase();
      const testId = element.getAttribute('data-testid');
      const rawClassName = (element as HTMLElement).className;
      const className = typeof rawClassName === 'string'
        ? rawClassName.trim().split(/\s+/).slice(0, 4).join('.')
        : '';
      const parts = [tag];
      if (testId) parts.push(`[data-testid="${testId}"]`);
      if (className) parts.push(`.${className}`);
      return parts.join('');
    };
    const found: HorizontalOverflow[] = [];
    const all = [rootElement, ...rootElement.querySelectorAll('*')];
    for (const element of all) {
      const style = getComputedStyle(element);
      const scrolls = style.overflowX === 'auto' || style.overflowX === 'scroll';
      const isRoot = element === rootElement;
      if (!scrolls && !isRoot) continue;
      const by = element.scrollWidth - element.clientWidth;
      // A box with nothing laid out in it reports 0 for both; one pixel is rounding, not a bar.
      if (by > 1) {
        found.push({
          element: describeElement(element),
          overflowX: style.overflowX,
          scrollWidth: element.scrollWidth,
          clientWidth: element.clientWidth,
          by,
        });
      }
    }
    return found;
  }) as Promise<HorizontalOverflow[]>;
}
