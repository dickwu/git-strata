import { expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';
import { createUpdateStore, type UpdateClient } from '@/lib/update';
import type { UpdateState } from '@/lib/types';
import { setupActions } from '../Shell';

function client(states: UpdateState[]): UpdateClient {
  return {
    state: async () => states.shift() ?? { phase: 'idle' },
    check: async () => ({ phase: 'idle' }),
    install: async () => {},
    restart: async () => {},
    cancel: async () => {},
  };
}

function panel(update: UpdateState): string {
  return renderToStaticMarkup(
    <div>
      {setupActions(
        update,
        () => {},
        () => {}
      )}
    </div>
  );
}

// Codex l2r2 #9: a failed Versions/launchd probe drops `version_details`; the
// saved Move's recovery button stays visible across the failed poll and after
// the panel closes and reopens.
test('the Move recovery button survives a failed Versions probe', async () => {
  const store = createUpdateStore(
    client([
      { phase: 'idle', move_pending: true, version_details: { move_mode: 'resume' } },
      // The probe failed: no version_details, the saved Move is still published.
      { phase: 'idle', move_pending: true },
      { phase: 'idle', move_pending: true },
    ])
  );
  await store.getState().refresh();
  expect(panel(store.getState().snapshot)).toContain('Resume daemon move');
  await store.getState().refresh();
  expect(panel(store.getState().snapshot)).toContain('Resume daemon move');
  // Closed and reopened: a fresh mount from the next poll.
  await store.getState().refresh();
  expect(panel(store.getState().snapshot)).toContain('Resume daemon move');
});

test('a native Setup stays mounted (and pending) without version_details', () => {
  const html = panel({ phase: 'idle', setup_active: true, setup_pending: true });
  expect(html).not.toContain('Set up daemon<');
  expect(panel({ phase: 'idle', setup_active: true })).toContain('Set up daemon');
  expect(
    panel({ phase: 'idle', setup_active: true }).startsWith('<div><div class="setup-actions">')
  ).toBe(true);
  expect(panel({ phase: 'idle' })).toBe('<div></div>');
});
