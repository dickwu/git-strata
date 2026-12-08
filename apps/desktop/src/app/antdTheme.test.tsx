import { describe, expect, test } from 'bun:test';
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
      for (const bg of [token.colorPrimary, token.colorPrimaryHover, token.colorPrimaryActive])
        expect(contrast(t.onAccent, bg), `${name} on ${bg}`).toBeGreaterThanOrEqual(4.5);
    });
  }
});
