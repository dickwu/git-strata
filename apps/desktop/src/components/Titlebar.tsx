'use client';

import { SearchOutlined } from '@ant-design/icons';
import { copy } from '@/lib/copy';
import { useNav } from '@/stores/nav';

/** 36 px; the whole bar drags the window (needs core:window:allow-start-dragging). */
export function Titlebar() {
  const setPalette = useNav((s) => s.setPalette);
  return (
    <header className="titlebar" data-tauri-drag-region>
      <span data-tauri-drag-region className="wordmark">
        {copy.app}
      </span>
      <span data-tauri-drag-region className="titlebar-spacer" />
      <button
        type="button"
        className="nav-item titlebar-search"
        onClick={() => setPalette(true)}
        aria-label={copy.palette.open}
      >
        <SearchOutlined />
        <span className="muted">⌘K</span>
      </button>
    </header>
  );
}
