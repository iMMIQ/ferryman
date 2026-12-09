import { computed, reactive, onMounted } from "vue";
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

  const models = computed(() => state.data?.models ?? []);
  const discoveryEnabled = computed(
    () => state.data?.discovery_enabled === true,
  );

  async function load() {
    try {
      state.data = await api<ModelsResponse>("/api/models");
      state.connected = true;
      state.loadError = "";
    } catch (e) {
      state.connected = false;
      state.loadError = errorText(e);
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
      await load();
    } catch (e) {
      state.error = errorText(e);
    } finally {
      state.pending = false;
    }
  }

  onMounted(async () => {
    await load();
    if (state.connected && discoveryEnabled.value) void discover();
  });

  return {
    state,
    models,
    discoveryEnabled,
    discover,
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
