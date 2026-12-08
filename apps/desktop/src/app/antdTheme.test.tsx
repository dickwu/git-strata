import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createCache, extractStyle, StyleProvider } from '@ant-design/cssinjs';
import { Button, ConfigProvider, theme } from 'antd';
import { renderToStaticMarkup } from 'react-dom/server';
import { antdThemeConfig } from './antdTheme';
import { contrast } from '@/lib/contrast';
import { MODAL_BG, TOKENS, type ThemeName } from '@/lib/tokens';

/** The CSS antd generates for one primary button under the app theme. */
function primaryButtonCss(name: ThemeName): string {
  const cache = createCache();
  renderToStaticMarkup(
    <StyleProvider cache={cache}>
      <ConfigProvider theme={antdThemeConfig(name)}>
        <Button type="primary">Save</Button>
      </ConfigProvider>
    </StyleProvider>
  );
  return extractStyle(cache, true).toLowerCase();
}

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
      // The solid primary variant takes its label from that variable.
      expect(css).toContain('--ant-btn-text-color:var(--ant-button-primary-color)');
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
    const css = readFileSync(join(import.meta.dir, 'globals.css'), 'utf8');
    expect(css).toMatch(
      /\.ant-checkbox-checked:not\(\.ant-checkbox-disabled\) \.ant-checkbox-inner::after \{\s*border-color: var\(--on-accent\);/
    );
  });
});
