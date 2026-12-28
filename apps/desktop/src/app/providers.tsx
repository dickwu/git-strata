'use client';

import { useEffect, useState, type ReactNode } from 'react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { App, ConfigProvider } from 'antd';
import { initTheme, useTheme } from '@/stores/theme';
import { bindSelectionGuards } from '@/lib/selection';
import { antdThemeConfig } from './antdTheme';

export function Providers({ children }: { children: ReactNode }) {
  const [client] = useState(() => new QueryClient());
  const theme = useTheme((s) => s.theme);

  useEffect(() => initTheme(), []);
  useEffect(() => bindSelectionGuards(document), []);
  useEffect(() => {
    document.documentElement.dataset.theme = theme;
  }, [theme]);

  return (
    <QueryClientProvider client={client}>
      <ConfigProvider theme={antdThemeConfig(theme)}>
        <App>{children}</App>
      </ConfigProvider>
    </QueryClientProvider>
  );
}
