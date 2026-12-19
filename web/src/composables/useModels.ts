import { computed, reactive, onMounted, onUnmounted } from "vue";
import { api, json } from "../lib/api";
import { errorText } from "../lib/format";
import type { ModelsResponse } from "../lib/generated/ModelsResponse";
import type { CustomModelRequest } from "../lib/generated/CustomModelRequest";
import type { ProbeRequest } from "../lib/generated/ProbeRequest";
import type { ProbeResponse } from "../lib/generated/ProbeResponse";

export function useModels() {
  const state = reactive({
    data: null as ModelsResponse | null,
    loaded: false,
    connected: false,
    loadError: "",
    error: "",
    warnings: [] as string[],
    partial: false,
    pending: false,
  });

  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let disposed = false;

  const models = computed(() => state.data?.models ?? []);
  const discoveryEnabled = computed(
    () => state.data?.discovery_enabled === true,
  );

  function scheduleRetry() {
    if (disposed || state.connected) return;
    if (retryTimer) clearTimeout(retryTimer);
    retryTimer = setTimeout(() => {
      retryTimer = null;
      if (!disposed && !state.connected && !document.hidden) {
        void load().then((ok) => {
          if (ok && discoveryEnabled.value) void discover();
        });
      }
    }, 5000);
  }

  async function load(): Promise<boolean> {
    try {
      state.data = await api<ModelsResponse>("/api/models");
      state.connected = true;
      state.loadError = "";
      if (retryTimer) {
        clearTimeout(retryTimer);
        retryTimer = null;
      }
      return true;
    } catch (e) {
      state.connected = false;
      state.loadError = errorText(e);
      scheduleRetry();
      return false;
    } finally {
      state.loaded = true;
    }
  }

  async function discover() {
    if (!discoveryEnabled.value || state.pending) return;
    state.pending = true;
    state.error = "";
    try {
      const res = await api<ModelsResponse>(
        "/api/models/discover",
        json({}),
        240000,
      );
      state.warnings = res.warnings;
      state.partial = res.partial;
      const ok = await load();
      if (!ok) {
        state.error = state.loadError;
      }
    } catch (e) {
      state.error = errorText(e);
    } finally {
      state.pending = false;
    }
  }

  const onVis = () => {
    if (!document.hidden && !state.connected) {
      void load().then((ok) => {
        if (ok && discoveryEnabled.value) void discover();
      });
    }
  };

  onMounted(async () => {
    document.addEventListener("visibilitychange", onVis);
    await load();
    if (state.connected && discoveryEnabled.value) void discover();
  });

  onUnmounted(() => {
    disposed = true;
    if (retryTimer) clearTimeout(retryTimer);
    document.removeEventListener("visibilitychange", onVis);
  });

  return {
    state,
    models,
    discoveryEnabled,
    discover,
    reload: load,
    save: async (r: CustomModelRequest) => {
      await api("/api/models", json(r));
      await load();
    },
    remove: async (id: string) => {
      await api(`/api/models/${encodeURIComponent(id)}`, { method: "DELETE" });
      await load();
    },
    probe: (r: ProbeRequest) =>
      api<ProbeResponse>("/api/models/probe", json(r), 45000),
    connected: computed(() => state.connected),
    loaded: computed(() => state.loaded),
    error: computed(() => state.loadError),
  };
}
export type ModelsStore = ReturnType<typeof useModels>;
