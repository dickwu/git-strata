'use client';

import { useStore } from 'zustand';
import { createStore } from 'zustand/vanilla';
import { asGuiError, inTauri } from './tauri';

export interface LoginItemStatus {
  enabled: boolean;
}

type LoginItemApi = {
  status: () => Promise<LoginItemStatus>;
  set: (enabled: boolean) => Promise<LoginItemStatus>;
};

const nativeApi: LoginItemApi = {
  status: async () => {
    const { invoke } = await import('@tauri-apps/api/core');
    return invoke<LoginItemStatus>('login_item_status');
  },
  set: async (enabled) => {
    const { invoke } = await import('@tauri-apps/api/core');
    return invoke<LoginItemStatus>('login_item_set', { enabled });
  },
};

interface LoginItemState {
  enabled?: boolean;
  saving: boolean;
  error?: string;
  connect: () => () => void;
  setEnabled: (enabled: boolean) => Promise<void>;
}

export function createLoginItemStore(api: LoginItemApi = nativeApi) {
  return createStore<LoginItemState>((set, get) => {
    let connection: object | undefined;

    function fail(error: unknown) {
      set({ saving: false, error: asGuiError(error).message });
    }

    return {
      saving: false,
      connect: () => {
        const current = {};
        connection = current;
        set({ enabled: undefined, saving: false, error: undefined });
        if (!inTauri() && api === nativeApi) {
          return () => {
            if (connection === current) connection = undefined;
          };
        }
        void api
          .status()
          .then((status) => {
            if (connection !== current) return;
            set({ enabled: status.enabled, saving: false, error: undefined });
          })
          .catch((error) => {
            if (connection === current) fail(error);
          });
        return () => {
          if (connection === current) connection = undefined;
        };
      },
      setEnabled: async (enabled) => {
        const current = connection;
        const { enabled: currentEnabled, saving } = get();
        if (!current || currentEnabled === undefined || currentEnabled === enabled || saving) {
          return;
        }
        set({ saving: true, error: undefined });
        try {
          const status = await api.set(enabled);
          if (connection !== current) return;
          set({ enabled: status.enabled, saving: false, error: undefined });
        } catch (error) {
          if (connection === current) fail(error);
        }
      },
    };
  });
}

const store = createLoginItemStore();

export const useLoginItem = () => useStore(store);
