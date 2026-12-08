'use client';

import { useMemo, useState } from 'react';
import { Input, Modal } from 'antd';
import { copy } from '@/lib/copy';
import { buildEntries, filterEntries, type Entry } from '@/lib/palette';
import type { StatusReply } from '@/lib/types';
import { useNav } from '@/stores/nav';
import type { ThemeChoice } from '@/stores/theme';

/** The matching entries as a listbox; the active row is the one Enter runs. */
export function PaletteList({
  entries,
  active,
  onActive,
  onRun,
}: {
  entries: readonly Entry[];
  active: number;
  onActive: (index: number) => void;
  onRun: (entry: Entry) => void;
}) {
  return (
    <div id="palette-list" role="listbox" className="palette-list">
      {entries.length === 0 && <div className="muted palette-empty">{copy.palette.empty}</div>}
      {entries.map((e, i) => (
        <div
          key={e.key}
          id={`palette-${e.key}`}
          role="option"
          aria-selected={i === active}
          className="nav-item"
          data-active={i === active}
          onMouseEnter={() => onActive(i)}
          onClick={() => onRun(e)}
        >
          <span className="palette-label" title={e.label}>
            {e.label}
          </span>
          {e.hint && e.hint !== e.label && (
            <span className="mono muted palette-hint">{e.hint}</span>
          )}
        </div>
      ))}
    </div>
  );
}

export function CommandPalette({
  sessions,
  onRefresh,
  onTheme,
  onCheckUpdates,
}: {
  sessions: StatusReply | undefined;
  onRefresh: () => void;
  onCheckUpdates: () => void;
  onTheme: (choice: ThemeChoice) => void;
}) {
  const {
    paletteOpen,
    setPalette,
    go,
    openSession,
    addRepoFilter,
    agentFilter,
    toggleAgentFilter,
  } = useNav();
  const [query, setQuery] = useState('');
  const [active, setActive] = useState(0);
  const entries = useMemo(() => filterEntries(buildEntries(sessions), query), [sessions, query]);

  const close = () => {
    setPalette(false);
    setQuery('');
    setActive(0);
  };
  const run = (e: Entry | undefined) => {
    if (!e) return;
    const a = e.action;
    if (a.kind === 'screen') go(a.screen);
    else if (a.kind === 'session') openSession(a.id);
    else if (a.kind === 'repo') {
      go('sessions');
      addRepoFilter(a.repo);
    } else if (a.kind === 'agent') {
      go('sessions');
      if (!agentFilter.includes(a.agent)) toggleAgentFilter(a.agent);
    } else if (a.kind === 'theme') onTheme(a.choice);
    else if (a.kind === 'check_updates') onCheckUpdates();
    else onRefresh();
    close();
  };

  return (
    <Modal
      open={paletteOpen}
      onCancel={close}
      footer={null}
      closable={false}
      width={560}
      destroyOnHidden
    >
      <Input
        autoFocus
        size="large"
        placeholder={copy.palette.placeholder}
        value={query}
        onChange={(e) => {
          setQuery(e.target.value);
          setActive(0);
        }}
        onKeyDown={(e) => {
          if (e.key === 'ArrowDown') {
            e.preventDefault();
            setActive((i) => Math.min(i + 1, entries.length - 1));
          } else if (e.key === 'ArrowUp') {
            e.preventDefault();
            setActive((i) => Math.max(i - 1, 0));
          } else if (e.key === 'Enter') {
            run(entries[active]);
          }
        }}
        aria-controls="palette-list"
        aria-activedescendant={entries[active] ? `palette-${entries[active].key}` : undefined}
      />
      <PaletteList entries={entries} active={active} onActive={setActive} onRun={run} />
    </Modal>
  );
}
