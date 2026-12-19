import { reactive, onMounted, onUnmounted } from "vue";
import { api, isCancelled } from "../lib/api";
import { errorText, phase, terminal } from "../lib/format";
import { t } from "./useI18n";
import { useToast } from "./useToast";
import type { Job, JobPage, Phase, PhaseCounts } from "../lib/types";

export function useJobs() {
  const toast = useToast();
  const state = reactive({
    jobs: [] as Job[],
    activeJobs: [] as Job[],
    byId: {} as Record<string, Job>,
    loaded: false,
    loading: false,
    error: "",
    total: 0,
    counts: null as PhaseCounts | null,
    phase: "all" as Phase,
    search: "",
    sseState: "connecting" as "connecting" | "live" | "polling",
    cursors: [null] as (string | null)[],
    next: null as string | null,
    get active() {
      return this.activeJobs.length;
    },
    pending: {} as Record<string, boolean>,
    errors: {} as Record<string, string>,
    startedAt: {} as Record<string, number>,
  });

  const ctrls: Record<string, AbortController | undefined> = {};
  let sse: EventSource | null = null;
  let sseLive = false;
  let hadSseDisconnect = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let searchTimer: ReturnType<typeof setTimeout> | null = null;
  let disposed = false;

  const mergeLive = (items: Job[]) => {
    const live = new Map(state.activeJobs.map((j) => [j.id, j]));
    return items.map((j) => live.get(j.id) ?? j);
  };
  const trackStart = (prev: Job | undefined, next: Job) => {
    if (terminal(next)) {
      delete state.startedAt[next.id];
    } else if (prev?.status === "queued" && next.status !== "queued") {
      state.startedAt[next.id] = Math.floor(Date.now() / 1000);
    }
  };
  const remember = (items: Job[]) =>
    items.forEach((j) => {
      trackStart(state.byId[j.id], j);
      state.byId[j.id] = j;
    });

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

  async function req<T>(key: string, url: string): Promise<T | undefined> {
    ctrls[key]?.abort();
    const ctrl = (ctrls[key] = new AbortController());
    try {
      const data = await api<T>(url, { signal: ctrl.signal });
      return ctrl === ctrls[key] ? data : undefined;
    } catch (e) {
      if (!isCancelled(e) && ctrl === ctrls[key]) state.error = errorText(e);
      return undefined;
    }
  }

  async function fetchList() {
    state.loading = true;
    const q = new URLSearchParams();
    if (state.phase !== "all") q.set("phase", state.phase);
    const trimmed = state.search.trim();
    if (trimmed) q.set("q", trimmed);
    const cur = state.cursors.at(-1);
    if (cur) q.set("cursor", cur);
    const page = await req<JobPage>("list", `/api/jobs?${q}`);
    state.loading = false;
    if (!page) return;
    if (!page.jobs.length && state.cursors.length > 1) {
      state.cursors.pop();
      return void fetchList();
    }
    for (const j of page.jobs) notifyTransition(state.byId[j.id], j);
    state.jobs = mergeLive(page.jobs);
    state.total = page.total;
    state.counts = page.counts ?? null;
    state.next = page.next_cursor;
    state.loaded = true;
    state.error = "";
    remember(page.jobs);
  }

  async function fetchActive() {
    const res = await req<{ jobs: Job[] }>("active", "/api/jobs/active");
    if (!res) return;
    const prev = state.activeJobs;
    state.activeJobs = res.jobs;
    remember(res.jobs);
    const live = new Map(res.jobs.map((j) => [j.id, j]));
    const changed =
      prev.some(
        (j) => !live.has(j.id) || phase(j) !== phase(live.get(j.id)!),
      ) ||
      res.jobs.some((j) => !prev.some((o) => o.id === j.id)) ||
      state.jobs.some((j) => !terminal(j) && !live.has(j.id));
    state.jobs = mergeLive(state.jobs);
    if (changed) void fetchList();
  }

  function schedulePoll() {
    if (disposed) return;
    if (timer) clearTimeout(timer);
    const ms = state.error
      ? 2500
      : sseLive
        ? state.active
          ? 15000
          : 30000
        : state.active
          ? 2500
          : 10000;
    timer = setTimeout(async () => {
      if (!document.hidden) await Promise.all([fetchActive(), fetchList()]);
      schedulePoll();
    }, ms);
  }

  async function refresh() {
    await Promise.all([fetchActive(), fetchList()]);
    schedulePoll();
  }

  function setSearch(value: string) {
    state.search = value;
    state.cursors = [null];
    if (searchTimer) clearTimeout(searchTimer);
    searchTimer = setTimeout(() => void fetchList(), 200);
  }

  async function act(id: string, action: "retry" | "cancel" | "delete") {
    if (state.pending[id]) return false;
    state.pending[id] = true;
    state.errors[id] = "";
    try {
      await api(`/api/jobs/${id}${action === "delete" ? "" : `/${action}`}`, {
        method: action === "delete" ? "DELETE" : "POST",
      });
      if (action === "delete") {
        delete state.byId[id];
        delete state.startedAt[id];
        toast.info(t("jobs.toastDeleted"));
      } else if (action === "retry") {
        toast.info(t("jobs.toastRetried"));
      } else if (action === "cancel") {
        toast.info(t("jobs.toastCancelled"));
      }
      await refresh();
      return true;
    } catch (e) {
      state.errors[id] = errorText(e);
      return false;
    } finally {
      state.pending[id] = false;
    }
  }

  const onVis = () => !document.hidden && void refresh();
  onMounted(() => {
    void refresh();
    document.addEventListener("visibilitychange", onVis);
    if (typeof EventSource === "undefined") {
      state.sseState = "polling";
      return;
    }
    try {
      sse = new EventSource("/api/jobs/events");
      sse.addEventListener("open", () => {
        const reconnected = hadSseDisconnect;
        hadSseDisconnect = false;
        sseLive = true;
        state.sseState = "live";
        if (reconnected) void refresh();
        else schedulePoll();
      });
      sse.addEventListener("error", () => {
        hadSseDisconnect = true;
        sseLive = false;
        state.sseState = "polling";
        schedulePoll();
      });
      sse.addEventListener("resync", () => void refresh());
      sse.addEventListener("job", (m) => {
        try {
          const ev = JSON.parse((m as MessageEvent).data);
          if (ev.type === "deleted") {
            delete state.byId[ev.id];
            delete state.startedAt[ev.id];
            return void refresh();
          }
          const job: Job = ev.job;
          const prev = state.byId[job.id];
          notifyTransition(prev, job);
          remember([job]);
          state.activeJobs = terminal(job)
            ? state.activeJobs.filter((x) => x.id !== job.id)
            : [job, ...state.activeJobs.filter((x) => x.id !== job.id)];
          const i = state.jobs.findIndex((x) => x.id === job.id);
          if (i >= 0) state.jobs[i] = job;
          if (!prev || phase(prev) !== phase(job) || terminal(job))
            void fetchList();
        } catch {}
      });
    } catch {
      sseLive = false;
      state.sseState = "polling";
    }
  });

  onUnmounted(() => {
    disposed = true;
    if (timer) clearTimeout(timer);
    if (searchTimer) clearTimeout(searchTimer);
    document.removeEventListener("visibilitychange", onVis);
    Object.values(ctrls).forEach((c) => c?.abort());
    sse?.close();
  });

  return {
    state,
    refresh,
    setSearch,
    first: async () => {
      state.phase = "all";
      state.search = "";
      state.cursors = [null];
      await refresh();
    },
    filter: (v: Phase) => {
      if (state.phase !== v) {
        state.phase = v;
        state.cursors = [null];
        void fetchList();
      }
    },
    next: () => {
      if (state.next && !state.loading) {
        state.cursors.push(state.next);
        void fetchList();
      }
    },
    previousPage: () => {
      if (state.cursors.length > 1 && !state.loading) {
        state.cursors.pop();
        void fetchList();
      }
    },
    act,
  };
}
export type JobsStore = ReturnType<typeof useJobs>;
