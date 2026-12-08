import { theme as antdTheme } from 'antd';
import type { MappingAlgorithm, ThemeConfig } from 'antd';
import { TOKENS, type ThemeName } from '@/lib/tokens';

/**
 * Primary hover and press fills. antd derives them from the seed (light hover #4b859c, dark
 * press #4f7b90), which leaves the on-accent label under 4.5:1; these keep it above 6.5:1.
 * Light press is antd's own value, pinned so hover and press stay apart. They are the global
 * colorPrimaryHover / colorPrimaryActive, so default-button hover text and borders, the input
 * hover border and the checked-checkbox hover fill follow them too.
 */
const PRIMARY_STATES: Record<ThemeName, { hover: string; active: string }> = {
  light: { hover: '#285f7a', active: '#1c4e69' },
  dark: { hover: '#8cc4de', active: '#5d9fbf' },
};

/**
 * The antd theme for one colour scheme. Kept out of providers.tsx so antdTheme.test.tsx can
 * resolve the tokens antd actually draws with.
 */
export function antdThemeConfig(name: ThemeName): ThemeConfig {
  const t = TOKENS[name];
  // antd's algorithms shift the seed colour (dark turns #6FB3D2 into #619bb6). Pin the
  // primary to the §8.2 accent afterwards so the contrast test covers what is drawn.
  const pin: MappingAlgorithm = (_seed, map) => ({
    ...map!,
    colorPrimary: t.accent,
    colorPrimaryHover: PRIMARY_STATES[name].hover,
    colorPrimaryActive: PRIMARY_STATES[name].active,
    // Link buttons (Clear, back) read in the accent text colour, not antd's blue.
    colorLink: t.accentText,
    colorLinkHover: t.accent,
    colorLinkActive: t.accent,
  });
  return {
    algorithm: [name === 'dark' ? antdTheme.darkAlgorithm : antdTheme.defaultAlgorithm, pin],
    token: {
      colorPrimary: t.accent,
      colorBgLayout: t.bgApp,
      colorBgContainer: t.bgPanel,
      colorText: t.text,
      colorTextSecondary: t.textMuted,
      colorError: '#d4493a',
      colorSuccess: '#1f9d55',
      fontFamily: 'var(--font-ui)',
      fontFamilyCode: 'var(--font-mono)',
      fontSize: 13,
      borderRadius: 6,
    },
    components: {
      // Primary button label. antd derives it from colorTextLightSolid, which it always
      // resets to colorWhite (an algorithm cannot set it), and white on the dark accent is
      // about 2.3:1. Tooltips also use colorTextLightSolid, so it stays white globally.
      Button: { primaryColor: t.onAccent },
    },
  };
}
