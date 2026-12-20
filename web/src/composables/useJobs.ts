import { computed, reactive, ref, watch, onMounted, onUnmounted } from "vue";
import {
  keepPreviousData,
  useQuery,
  useQueryClient,
} from "@tanstack/vue-query";
import { api } from "../lib/api";
import { errorText, phase, terminal } from "../lib/format";
import { t } from "./useI18n";
import { useToast } from "./useToast";
import type { Job, JobPage, Phase, PhaseCounts } from "../lib/types";

const JOBS_KEY = ["jobs"] as const;
const ACTIVE_KEY = ["jobs", "active"] as const;

const isStaleActive = (cand: Job, known: Job | undefined) =>
  !!known &&
  terminal(known) &&
  !terminal(cand) &&
  cand.updated_at <= known.updated_at &&
  cand.created_at <= known.created_at;

const pickFresherActive = (cand: Job, known: Job | undefined): Job => {
  if (!known || terminal(known)) return cand;
  if (known.updated_at > cand.updated_at) return known;
  if (
    known.updated_at === cand.updated_at &&
    known.status === cand.status &&
    known.status === "translating" &&
    (known.completed > cand.completed || known.translated > cand.translated)
  ) {
    return known;
  }
  return cand;
};

export function useJobs() {
  const toast = useToast();
  const queryClient = useQueryClient();

  const phaseFilter = ref<Phase>("all");
  const searchInput = ref("");
  const debouncedSearch = ref("");
  const cursors = ref<(string | null)[]>([null]);
  const sseState = ref<"connecting" | "live" | "polling">("connecting");

  const byId = reactive<Record<string, Job>>({});
  const pending = reactive<Record<string, boolean>>({});
  const errors = reactive<Record<string, string>>({});
  const startedAt = reactive<Record<string, number>>({});

  let sse: EventSource | null = null;
  let hadSseDisconnect = false;
  let searchTimer: ReturnType<typeof setTimeout> | null = null;
  let sseReconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let disposed = false;

  const currentCursor = computed(() => cursors.value.at(-1) ?? null);
  const listKey = computed(
    () =>
      [
        "jobs",
        "list",
        phaseFilter.value,
        debouncedSearch.value,
        currentCursor.value,
      ] as const,
  );

  const pollInterval = (hasError: boolean, activeCount: number): number => {
    if (hasError) return 2500;
    if (sseState.value === "live") return activeCount > 0 ? 15000 : 30000;
    return activeCount > 0 ? 2500 : 10000;
  };

  const activeQuery = useQuery<{ jobs: Job[] }>({
    queryKey: ACTIVE_KEY,
    queryFn: ({ signal }) =>
      api<{ jobs: Job[] }>("/api/jobs/active", { signal }),
    refetchInterval: (q) =>
      pollInterval(q.state.status === "error", q.state.data?.jobs.length ?? 0),
    refetchIntervalInBackground: false,
  });

  const listQuery = useQuery<JobPage>({
    queryKey: listKey,
    placeholderData: keepPreviousData,
    queryFn: ({ signal }) => {
      const q = new URLSearchParams();
      if (phaseFilter.value !== "all") q.set("phase", phaseFilter.value);
      const trimmed = debouncedSearch.value.trim();
      if (trimmed) q.set("q", trimmed);
      if (currentCursor.value) q.set("cursor", currentCursor.value);
      return api<JobPage>(`/api/jobs?${q}`, { signal });
    },
    refetchInterval: (q) =>
      pollInterval(
        q.state.status === "error",
        activeQuery.data.value?.jobs.length ?? 0,
      ),
    refetchIntervalInBackground: false,
  });

  function trackStart(prev: Job | undefined, next: Job) {
    if (terminal(next)) {
      delete startedAt[next.id];
    } else if (prev?.status === "queued" && next.status !== "queued") {
      startedAt[next.id] = Math.floor(Date.now() / 1000);
    }
  }

  function remember(items: Job[], authoritative = false) {
    for (const j of items) {
      const prev = byId[j.id];
      if (!authoritative && isStaleActive(j, prev)) continue;
      if (
        prev &&
        !terminal(prev) &&
        !terminal(j) &&
        prev.status === j.status &&
        j.status === "translating" &&
        j.updated_at <= prev.updated_at &&
        (prev.completed > j.completed || prev.translated > j.translated)
      ) {
        continue;
      }
      trackStart(prev, j);
      byId[j.id] = j;
    }
  }

  function notifyTransition(prev: Job | undefined, next: Job) {
    if (!prev || terminal(prev) || !terminal(next)) return;
    const p = phase(next);
    let msg = "";
    if (p === "completed") {
      msg = t("jobs.toastCompleted", { name: next.filename });
      toast.success(msg);
    } else if (p === "partial") {
      msg = t("jobs.toastPartial", {
        name: next.filename,
        failed: next.failed_segments,
      });
      toast.info(msg);
    } else if (p === "failed") {
      msg = t("jobs.toastFailed", { name: next.filename });
      toast.error(msg);
    }
    if (
      msg &&
      typeof document !== "undefined" &&
      document.hidden &&
      typeof Notification !== "undefined" &&
      Notification.permission === "granted"
    ) {
      try {
        const notice = new Notification("Ferryman", { body: msg });
        notice.addEventListener("click", () => window.focus(), { once: true });
      } catch {}
    }
  }

  watch(
    () => listQuery.data.value,
    (page) => {
      if (!page) return;
      if (!page.jobs.length && cursors.value.length > 1) {
        cursors.value = cursors.value.slice(0, -1);
        return;
      }
      for (const j of page.jobs) notifyTransition(byId[j.id], j);
      remember(page.jobs, true);
      const terminalIds = new Set(
        page.jobs.filter((j) => terminal(j)).map((j) => j.id),
      );
      if (terminalIds.size) {
        queryClient.setQueryData<{ jobs: Job[] }>(ACTIVE_KEY, (cur) =>
          cur ? { jobs: cur.jobs.filter((j) => !terminalIds.has(j.id)) } : cur,
        );
      }
    },
  );

  watch(
    () => activeQuery.data.value,
    (res, prevRes) => {
      if (!res) return;
      const fresh = res.jobs.filter((j) => !isStaleActive(j, byId[j.id]));
      remember(fresh);
      const prev = prevRes?.jobs ?? [];
      const live = new Map(fresh.map((j) => [j.id, j]));
      const pageJobs = listQuery.data.value?.jobs ?? [];
      const changed =
        prev.some(
          (j) => !live.has(j.id) || phase(j) !== phase(live.get(j.id)!),
        ) ||
        fresh.some((j) => !prev.some((o) => o.id === j.id)) ||
        pageJobs.some((j) => !terminal(j) && !live.has(j.id));
      if (changed) {
        void queryClient.invalidateQueries({ queryKey: ["jobs", "list"] });
      }
    },
  );

  const activeJobs = computed(() =>
    (activeQuery.data.value?.jobs ?? [])
      .filter((j) => !isStaleActive(j, byId[j.id]))
      .map((j) => pickFresherActive(j, byId[j.id])),
  );

  const jobs = computed(() => {
    const items = listQuery.data.value?.jobs ?? [];
    const live = new Map(activeJobs.value.map((j) => [j.id, j]));
    return items.map((j) => {
      const l = live.get(j.id);
      if (!l || terminal(j)) return j;
      return pickFresherActive(j, l);
    });
  });

  const state = reactive({
    get jobs() {
      return jobs.value;
    },
    get activeJobs() {
      return activeJobs.value;
    },
    byId,
    get loaded() {
      return listQuery.data.value !== undefined;
    },
    get loading() {
      return listQuery.isFetching.value;
    },
    get error() {
      if (listQuery.isError.value) return errorText(listQuery.error.value);
      if (activeQuery.isError.value) return errorText(activeQuery.error.value);
      return "";
    },
    get total() {
      return listQuery.data.value?.total ?? 0;
    },
    get counts(): PhaseCounts | null {
      return listQuery.data.value?.counts ?? null;
    },
    get phase() {
      return phaseFilter.value;
    },
    set phase(v: Phase) {
      phaseFilter.value = v;
    },
    get search() {
      return searchInput.value;
    },
    set search(v: string) {
      searchInput.value = v;
    },
    get sseState() {
      return sseState.value;
    },
    get cursors() {
      return cursors.value;
    },
    get next() {
      return listQuery.data.value?.next_cursor ?? null;
    },
    get active() {
      return activeJobs.value.length;
    },
    pending,
    errors,
    startedAt,
  });

  async function refresh() {
    await Promise.all([activeQuery.refetch(), listQuery.refetch()]);
  }

  function setSearch(value: string) {
    searchInput.value = value;
    cursors.value = [null];
    if (searchTimer) clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      debouncedSearch.value = value;
    }, 200);
  }

  function upsertInCaches(job: Job) {
    queryClient.setQueryData<{ jobs: Job[] }>(ACTIVE_KEY, (cur) => {
      const list = cur?.jobs ?? [];
      const filtered = list.filter((x) => x.id !== job.id);
      return { jobs: terminal(job) ? filtered : [job, ...filtered] };
    });
    queryClient.setQueriesData<JobPage>(
      { queryKey: ["jobs", "list"] },
      (cur) => {
        if (!cur) return cur;
        const idx = cur.jobs.findIndex((x) => x.id === job.id);
        if (idx < 0) return cur;
        const next = [...cur.jobs];
        next[idx] = job;
        return { ...cur, jobs: next };
      },
    );
  }

  async function act(id: string, action: "retry" | "cancel" | "delete") {
    if (pending[id]) return false;
    pending[id] = true;
    errors[id] = "";
    try {
      const res = await api<Job | null>(
        `/api/jobs/${id}${action === "delete" ? "" : `/${action}`}`,
        {
          method: action === "delete" ? "DELETE" : "POST",
        },
      );
      if (action === "delete") {
        delete byId[id];
        delete startedAt[id];
        queryClient.setQueryData<{ jobs: Job[] }>(ACTIVE_KEY, (cur) =>
          cur ? { jobs: cur.jobs.filter((x) => x.id !== id) } : cur,
        );
        toast.info(t("jobs.toastDeleted"));
      } else if (action === "retry") {
        if (res && typeof res === "object" && "id" in res) {
          byId[id] = res;
          delete startedAt[id];
          upsertInCaches(res);
        } else {
          delete byId[id];
        }
        toast.info(t("jobs.toastRetried"));
      } else if (action === "cancel") {
        if (res && typeof res === "object" && "id" in res) {
          byId[id] = res;
          upsertInCaches(res);
        }
        toast.info(t("jobs.toastCancelled"));
      }
      await refresh();
      return true;
    } catch (e) {
      errors[id] = errorText(e);
      return false;
    } finally {
      pending[id] = false;
    }
  }

  function connectSse() {
    if (disposed || typeof EventSource === "undefined") {
      sseState.value = "polling";
      return;
    }
    if (sse && sse.readyState !== EventSource.CLOSED) return;
    if (sseReconnectTimer) {
      clearTimeout(sseReconnectTimer);
      sseReconnectTimer = null;
    }
    try {
      const next = new EventSource("/api/jobs/events");
      sse = next;
      next.addEventListener("open", () => {
        if (sse !== next) return;
        const reconnected = hadSseDisconnect;
        hadSseDisconnect = false;
        sseState.value = "live";
        if (reconnected)
          void queryClient.invalidateQueries({ queryKey: JOBS_KEY });
      });
      next.addEventListener("error", () => {
        if (sse !== next) return;
        hadSseDisconnect = true;
        sseState.value = "polling";
        if (next.readyState === EventSource.CLOSED && !disposed) {
          sse = null;
          sseReconnectTimer = setTimeout(() => connectSse(), 5000);
        }
      });
      next.addEventListener("resync", () => {
        void queryClient.invalidateQueries({ queryKey: JOBS_KEY });
      });
      next.addEventListener("job", (m) => {
        try {
          const ev = JSON.parse((m as MessageEvent).data);
          if (ev.type === "deleted") {
            delete byId[ev.id];
            delete startedAt[ev.id];
            void queryClient.invalidateQueries({ queryKey: JOBS_KEY });
            return;
          }
          const job: Job = ev.job;
          const prev = byId[job.id];
          notifyTransition(prev, job);
          remember([job], true);
          upsertInCaches(job);
          if (!prev || phase(prev) !== phase(job) || terminal(job)) {
            void queryClient.invalidateQueries({ queryKey: ["jobs", "list"] });
          }
        } catch {}
      });
    } catch {
      sseState.value = "polling";
    }
  }

  const onVis = () => {
    if (!document.hidden) connectSse();
  };

  onMounted(() => {
    document.addEventListener("visibilitychange", onVis);
    connectSse();
  });

  onUnmounted(() => {
    disposed = true;
    if (searchTimer) clearTimeout(searchTimer);
    if (sseReconnectTimer) clearTimeout(sseReconnectTimer);
    document.removeEventListener("visibilitychange", onVis);
    sse?.close();
  });

  return {
    state,
    refresh,
    setSearch,
    first: async () => {
      if (searchTimer) {
        clearTimeout(searchTimer);
        searchTimer = null;
      }
      phaseFilter.value = "all";
      searchInput.value = "";
      debouncedSearch.value = "";
      cursors.value = [null];
      await refresh();
    },
    filter: (v: Phase) => {
      if (phaseFilter.value !== v) {
        if (searchTimer) {
          clearTimeout(searchTimer);
          searchTimer = null;
          debouncedSearch.value = searchInput.value;
        }
        phaseFilter.value = v;
        cursors.value = [null];
      }
    },
    next: () => {
      const nextCur = state.next;
      if (nextCur && !state.loading) {
        cursors.value = [...cursors.value, nextCur];
      }
    },
    previousPage: () => {
      if (cursors.value.length > 1 && !state.loading) {
        cursors.value = cursors.value.slice(0, -1);
      }
    },
    act,
  };
}
export type JobsStore = ReturnType<typeof useJobs>;
