import { computed, reactive, watch, onUnmounted } from "vue";
import { useQuery, useQueryClient } from "@tanstack/vue-query";
import { api, json } from "../lib/api";
import { errorText } from "../lib/format";
import type { ModelsResponse } from "../lib/generated/ModelsResponse";
import type { CustomModelRequest } from "../lib/generated/CustomModelRequest";
import type { ProbeRequest } from "../lib/generated/ProbeRequest";
import type { ProbeResponse } from "../lib/generated/ProbeResponse";

export const MODELS_QUERY_KEY = ["models"] as const;

export function useModels() {
  const queryClient = useQueryClient();
  let disposed = false;
  let autoDiscoverNeeded = true;

  const query = useQuery<ModelsResponse>({
    queryKey: MODELS_QUERY_KEY,
    queryFn: ({ signal }) => api<ModelsResponse>("/api/models", { signal }),
    refetchInterval: (q) => (q.state.status === "error" ? 5000 : false),
    refetchIntervalInBackground: false,
  });

  const state = reactive({
    get data() {
      return query.data.value ?? null;
    },
    get loaded() {
      return query.isFetched.value;
    },
    get connected() {
      return query.isSuccess.value && !query.isError.value;
    },
    get loadError() {
      return query.isError.value ? errorText(query.error.value) : "";
    },
    error: "",
    warnings: [] as string[],
    partial: false,
    pending: false,
  });

  const models = computed(() => query.data.value?.models ?? []);
  const discoveryEnabled = computed(
    () => query.data.value?.discovery_enabled === true,
  );

  async function load(): Promise<boolean> {
    const res = await query.refetch();
    return !res.isError;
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

  watch(
    () => [state.connected, discoveryEnabled.value] as const,
    ([connected, enabled]) => {
      if (!connected) {
        autoDiscoverNeeded = true;
      } else if (enabled && autoDiscoverNeeded) {
        autoDiscoverNeeded = false;
        void discover();
      }
    },
    { immediate: true },
  );

  onUnmounted(() => {
    disposed = true;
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
      await queryClient.invalidateQueries({ queryKey: MODELS_QUERY_KEY });
      await load();
    },
    remove: async (id: string) => {
      await api(`/api/models/${encodeURIComponent(id)}`, { method: "DELETE" });
      state.error = "";
      await queryClient.invalidateQueries({ queryKey: MODELS_QUERY_KEY });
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
