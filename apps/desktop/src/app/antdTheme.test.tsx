import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createCache, extractStyle, StyleProvider } from '@ant-design/cssinjs';
import { Button, Checkbox, ConfigProvider, theme } from 'antd';
import type { ReactElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { antdThemeConfig } from './antdTheme';
import { rule } from '@/components/testHelpers';
import { contrast } from '@/lib/contrast';
import { MODAL_BG, TOKENS, type ThemeName } from '@/lib/tokens';

/** The markup and the CSS antd generates for `node` under the app theme. */
function rendered(name: ThemeName, node: ReactElement): { html: string; css: string } {
  const cache = createCache();
  const html = renderToStaticMarkup(
    <StyleProvider cache={cache}>
      <ConfigProvider theme={antdThemeConfig(name)}>{node}</ConfigProvider>
    </StyleProvider>
  );
  return { html, css: extractStyle(cache, true).toLowerCase() };
}

const primaryButtonCss = (name: ThemeName) =>
  rendered(name, <Button type="primary">Save</Button>).css;

describe('antd theme', () => {
  for (const name of ['light', 'dark'] as ThemeName[]) {
    const t = TOKENS[name];
    const token = theme.getDesignToken(antdThemeConfig(name));

    test(`${name}: primary is the §8.2 accent; modal surface is MODAL_BG`, () => {
      expect(token.colorPrimary.toLowerCase()).toBe(t.accent.toLowerCase());
      expect(token.colorBgElevated.toLowerCase()).toBe(MODAL_BG[name]);
      // Why the button needs its own token: antd resets this to white after the algorithms.
      expect(token.colorTextLightSolid.toLowerCase()).toBe('#fff');
    });

    test(`${name}: primary button label is on-accent, >= 4.5:1 on rest, hover and press`, () => {
      const css = primaryButtonCss(name);
      expect(css).toContain(`--ant-button-primary-color:${t.onAccent.toLowerCase()}`);
      // The solid primary variant takes its label and its hover and press fills from these.
      expect(css).toContain('--ant-btn-text-color:var(--ant-button-primary-color)');
      expect(css).toContain('--ant-btn-color-hover:var(--ant-color-primary-hover)');
      expect(css).toContain('--ant-btn-color-active:var(--ant-color-primary-active)');
      // Fills as emitted, not as getDesignToken reports them.
      const fill = (v: string) => new RegExp(`--ant-${v}:(#[0-9a-f]{6})`).exec(css)?.[1];
      const fills = ['color-primary', 'color-primary-hover', 'color-primary-active'].map(fill);
      expect(fills).toEqual(
        [token.colorPrimary, token.colorPrimaryHover, token.colorPrimaryActive].map((c) =>
          c.toLowerCase()
        )
      );
      for (const bg of fills)
        expect(contrast(t.onAccent, bg!), `${name} on ${bg}`).toBeGreaterThanOrEqual(4.5);
    });
  }

  test('the checkbox tick uses on-accent (antd draws it in colorWhite)', () => {
    // antd 6: the tick is the .ant-checkbox span's own ::after, and checked / disabled are
    // classes on that same span. If antd moves the tick again, this fails.
    const { html, css } = rendered('dark', <Checkbox checked>x</Checkbox>);
    expect(html).toMatch(/<span class="ant-checkbox [^"]*ant-checkbox-checked"/);
    expect(
      rendered(
        'dark',
        <Checkbox checked disabled>
          x
        </Checkbox>
      ).html
    ).toMatch(/<span class="ant-checkbox [^"]*ant-checkbox-disabled"/);
    expect(css).toMatch(/\.ant-checkbox:after\{[^}]*solid var\(--ant-color-white\)/);
    const sheet = readFileSync(join(import.meta.dir, 'globals.css'), 'utf8');
    expect(rule(sheet, '.ant-checkbox-checked:not(.ant-checkbox-disabled)::after')).toMatch(
      /border-color:\s*var\(--on-accent\)/
    );
  });
});
