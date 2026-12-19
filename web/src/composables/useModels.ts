import { computed, reactive, onMounted, onUnmounted } from "vue";
import { api, isCancelled, json } from "../lib/api";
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
  let loadCtrl: AbortController | null = null;
  let loadSeq = 0;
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
          if (!disposed && ok && discoveryEnabled.value) void discover();
        });
      }
    }, 5000);
  }

  async function load(): Promise<boolean> {
    const seq = ++loadSeq;
    loadCtrl?.abort();
    const ctrl = (loadCtrl = new AbortController());
    try {
      const data = await api<ModelsResponse>("/api/models", {
        signal: ctrl.signal,
      });
      if (disposed || seq !== loadSeq) return false;
      state.data = data;
      state.connected = true;
      state.loadError = "";
      state.error = "";
      if (retryTimer) {
        clearTimeout(retryTimer);
        retryTimer = null;
      }
      return true;
    } catch (e) {
      if (disposed || seq !== loadSeq || isCancelled(e)) return false;
      state.connected = false;
      state.loadError = errorText(e);
      scheduleRetry();
      return false;
    } finally {
      if (!disposed && seq === loadSeq) {
        state.loaded = true;
      }
    }
  }

  async function discover() {
    if (disposed || !discoveryEnabled.value || state.pending) return;
    state.pending = true;
    state.error = "";
    try {
      const res = await api<ModelsResponse>(
        "/api/models/discover",
        json({}),
        240000,
      );
      if (disposed) return;
      state.warnings = res.warnings;
      state.partial = res.partial;
      const ok = await load();
      if (!disposed && !ok) {
        state.error = state.loadError;
      }
    } catch (e) {
      if (!disposed) state.error = errorText(e);
    } finally {
      if (!disposed) state.pending = false;
    }
  }

  const onVis = () => {
    if (!document.hidden && !state.connected) {
      void load().then((ok) => {
        if (!disposed && ok && discoveryEnabled.value) void discover();
      });
    }
  };

  onMounted(async () => {
    document.addEventListener("visibilitychange", onVis);
    await load();
    if (!disposed && state.connected && discoveryEnabled.value) void discover();
  });

  onUnmounted(() => {
    disposed = true;
    loadCtrl?.abort();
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
      state.error = "";
      await load();
    },
    remove: async (id: string) => {
      await api(`/api/models/${encodeURIComponent(id)}`, { method: "DELETE" });
      state.error = "";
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
