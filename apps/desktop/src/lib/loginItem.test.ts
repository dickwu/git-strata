import { expect, test } from 'bun:test';
import { createLoginItemStore } from './loginItem';

test('Open at login reads the OS state on connect and saves it back', async () => {
  let saved = false;
  const store = createLoginItemStore({
    status: async () => ({ enabled: saved }),
    set: async (enabled) => {
      saved = enabled;
      return { enabled };
    },
  });

  const disconnect = store.getState().connect();
  await Promise.resolve();
  expect(store.getState().enabled).toBe(false);
  expect(store.getState().saving).toBe(false);

  const pending = store.getState().setEnabled(true);
  expect(store.getState().saving).toBe(true);
  expect(store.getState().enabled).toBe(false);
  await pending;
  expect(store.getState().enabled).toBe(true);
  expect(store.getState().saving).toBe(false);
  disconnect();

  const reopened = createLoginItemStore({
    status: async () => ({ enabled: saved }),
    set: async (enabled) => {
      saved = enabled;
      return { enabled };
    },
  });
  const close = reopened.getState().connect();
  await Promise.resolve();
  expect(reopened.getState().enabled).toBe(true);
  await reopened.getState().setEnabled(true);
  expect(reopened.getState().saving).toBe(false);
  close();
});

test('a failed write keeps the previous OS state and shows the error', async () => {
  const store = createLoginItemStore({
    status: async () => ({ enabled: false }),
    set: async () => {
      throw {
        code: 'InvalidInput',
        message: 'not an app bundle',
        detail: { reason: 'not_app_bundle' },
      };
    },
  });
  store.getState().connect();
  await Promise.resolve();
  await store.getState().setEnabled(true);
  expect(store.getState().enabled).toBe(false);
  expect(store.getState().saving).toBe(false);
  expect(store.getState().error).toBe('not an app bundle');
});
