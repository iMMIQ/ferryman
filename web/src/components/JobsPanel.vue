<script setup lang="ts">
import {
  computed,
  ref,
  watch,
  onBeforeUpdate,
  onUpdated,
  onMounted,
  onUnmounted,
} from "vue";
import { ApiError, api, isCancelled } from "../lib/api";
import type { JobsStore } from "../composables/useJobs";
import type { Job, Phase } from "../lib/types";
import {
  phaseKeys,
  phaseLabel,
  phase,
  pathLabel,
  time,
  relativeTime,
  jobTimingHint,
  statusLabel,
  errorText,
  terminal,
} from "../lib/format";
import { t } from "../composables/useI18n";
import { useToast } from "../composables/useToast";
import AppDialog from "./ui/AppDialog.vue";
import AppIcon from "./ui/AppIcon.vue";
import FormatBadge from "./ui/FormatBadge.vue";
import JobActions from "./JobActions.vue";

const props = defineProps<{ store: JobsStore; createdIds?: string[] }>();
defineEmits<{ create: [] }>();

const toast = useToast();
const s = props.store.state;
const detailId = ref<string | null>(null);
const detailData = ref<Job | null>(null);
const detailError = ref("");
const deleting = ref(false);
const nowMs = ref(Date.now());
const notifPerm = ref<NotificationPermission | "unsupported">(
  typeof Notification !== "undefined" ? Notification.permission : "unsupported",
);
let ctrl: AbortController | null = null;
let timer: ReturnType<typeof setTimeout> | null = null;
let clockTimer: ReturnType<typeof setInterval> | null = null;

function stop() {
  ctrl?.abort();
  ctrl = null;
  if (timer) clearTimeout(timer);
  timer = null;
}

async function fetchDetail(id: string) {
  stop();
  const c = (ctrl = new AbortController());
  try {
    const d = await api<Job>(`/api/jobs/${id}`, { signal: c.signal });
    if (c !== ctrl) return;
    detailData.value = d;
    detailError.value = "";
    if (!terminal(d)) timer = setTimeout(() => void fetchDetail(id), 2500);
  } catch (e) {
    if (!isCancelled(e) && c === ctrl) {
      if (e instanceof ApiError && e.status === 404) {
        detailId.value = null;
        detailData.value = null;
        detailError.value = "";
        stop();
      } else {
        detailError.value = errorText(e);
        timer = setTimeout(() => void fetchDetail(id), 2500);
      }
    }
  }
}

watch(detailId, (id) => {
  detailData.value = null;
  detailError.value = "";
  if (id) void fetchDetail(id);
  else stop();
});
watch(
  () => (detailId.value ? s.byId[detailId.value] : undefined),
  (live, prev) => {
    if (live) {
      detailData.value = live;
    } else if (prev && detailId.value) {
      detailId.value = null;
      detailData.value = null;
      stop();
    }
  },
);

onMounted(() => {
  clockTimer = setInterval(() => {
    if (s.active > 0 || s.jobs.length > 0) nowMs.value = Date.now();
  }, 15000);
});
onUnmounted(() => {
  stop();
  if (clockTimer) clearInterval(clockTimer);
});

const job = computed(() =>
  detailId.value ? (detailData.value ?? s.byId[detailId.value]) : undefined,
);
let priorFocus: HTMLElement | null = null;
let focusedRow: Element | null = null;
onBeforeUpdate(() => {
  priorFocus = document.activeElement as HTMLElement;
  focusedRow = priorFocus?.closest("tr[data-id]");
});
onUpdated(() => {
  if (
    focusedRow &&
    priorFocus &&
    (!priorFocus.isConnected || !priorFocus.getClientRects().length)
  ) {
    [...document.querySelectorAll<HTMLElement>(".file-title,#refresh-jobs")]
      .find((el) => el.getClientRects().length)
      ?.focus({ preventScroll: true });
  }
});

const stepperSteps = computed(() => {
  const j = job.value;
  if (!j) return [];
  const stepLabels = [
    t("jobs.stepQueued"),
    t("jobs.stepPreparing"),
    t("jobs.stepTranslating"),
    t("jobs.stepDone"),
  ];
  const activeIdx =
    j.status === "queued"
      ? 0
      : j.status === "starting_model"
        ? 1
        : j.status === "translating" || j.status === "writing"
          ? 2
          : 3;
  const isErr = j.status === "failed" || j.status === "cancelled";
  return stepLabels.map((label, idx) => ({
    label,
    num: idx + 1,
    state:
      idx < activeIdx
        ? "done"
        : idx === activeIdx
          ? isErr
            ? "failed"
            : j.status === "completed"
              ? "done"
              : "current"
          : "pending",
  }));
});

const fields = computed(() => {
  const j = job.value;
  if (!j) return [] as [string, string][];
  const rows: [string, string][] = [
    [t("jobs.fieldFilename"), j.filename],
    [t("jobs.fieldStatus"), statusLabel(j)],
    [t("jobs.fieldModel"), j.model?.name || t("jobs.unconfiguredModel")],
    [t("jobs.fieldTarget"), j.target],
    [
      t("jobs.fieldMode"),
      j.mode === "replace" ? t("mode.replace") : t("mode.bilingual"),
    ],
    [
      t("jobs.fieldSource"),
      j.source_path != null
        ? pathLabel(j.source_storage || "documents", j.source_path)
        : t("jobs.sourceUpload"),
    ],
    [
      t("jobs.fieldSave"),
      j.save_path != null
        ? pathLabel(j.save_storage || "documents", j.save_path)
        : t("jobs.saveDownload"),
    ],
    [t("jobs.fieldCreated"), time(j.created_at)],
    [
      t("jobs.fieldProgress"),
      t("jobs.progressDetail", {
        translated: j.translated,
        total: j.total,
        completed: j.completed,
        failed: j.failed_segments,
      }),
    ],
  ];
  if (j.settings) {
    rows.push([
      t("jobs.fieldSettings"),
      t("jobs.settingsValue", {
        batch: j.settings.batch_size,
        context: j.settings.context_segments,
        cache: j.settings.cache_enabled
          ? t("jobs.cacheOn")
          : t("jobs.cacheOff"),
      }),
    ]);
  }
  return rows;
});

const phaseCount = (p: Phase): number | null => {
  if (!s.counts) return null;
  return s.counts[p];
};

const ratio = (j: Job) =>
  j.total > 0
    ? Math.max(0, Math.min(1, j.translated / j.total))
    : j.status === "completed"
      ? 1
      : 0;
const progressText = (j: Job) => {
  if (j.total > 0) {
    return t("jobs.progressLabel", {
      translated: j.translated,
      total: j.total,
      pct: Math.min(100, Math.round((j.translated / j.total) * 100)),
    });
  }
  if (j.status === "queued") return t("jobs.waitingQueue");
  if (j.status === "completed")
    return t("jobs.progressLabel", { translated: 0, total: 0, pct: 100 });
  if (j.status === "failed" || j.status === "cancelled") return "—";
  return t("jobs.preparing");
};

const details = (j: Job) => {
  detailId.value = j.id;
  deleting.value = false;
};

function retireRow(el: Element) {
  const focused = el.contains(document.activeElement);
  el.setAttribute("inert", "");
  if (focused) {
    [...document.querySelectorAll<HTMLElement>(".file-title,#refresh-jobs")]
      .find((c) => !el.contains(c) && c.getClientRects().length)
      ?.focus({ preventScroll: true });
  }
}

async function action(j: Job, act: "retry" | "cancel" | "delete") {
  if (act === "delete") return void (deleting.value = true);
  deleting.value = false;
  await props.store.act(j.id, act);
  if (detailId.value === j.id) void fetchDetail(j.id);
}

async function remove() {
  if (job.value && (await props.store.act(job.value.id, "delete")))
    detailId.value = null;
}

async function copyDiagnostics(text: string) {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      toast.success(t("jobs.copied"));
      return;
    }
  } catch {}
  try {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    area.style.pointerEvents = "none";
    document.body.appendChild(area);
    area.select();
    const ok = document.execCommand("copy");
    document.body.removeChild(area);
    if (ok) {
      toast.success(t("jobs.copied"));
      return;
    }
  } catch {}
  toast.error(t("jobs.copyFailed"));
}

async function requestNotifications() {
  if (typeof Notification === "undefined") return;
  try {
    notifPerm.value = await Notification.requestPermission();
    if (notifPerm.value === "granted") {
      toast.success(t("jobs.notifyEnabled"));
    }
  } catch {}
}
</script>
<template>
  <section class="jobs-section stack" aria-labelledby="jobs-title">
    <h2 id="jobs-title" class="visually-hidden">
      {{ t("jobs.headingHidden") }}
    </h2>

    <div class="jobs-toolbar">
      <div class="search-field">
        <AppIcon name="search" :size="15" class="search-icon" />
        <input
          id="jobs-search"
          type="search"
          :value="s.search"
          :placeholder="t('jobs.searchPlaceholder')"
          :aria-label="t('jobs.searchLabel')"
          @input="store.setSearch(($event.target as HTMLInputElement).value)"
        />
        <button
          v-if="s.search"
          type="button"
          class="ghost icon-btn search-clear"
          :aria-label="t('jobs.clearSearch')"
          @click="store.setSearch('')"
        >
          <AppIcon name="close" :size="14" />
        </button>
      </div>

      <div class="jobs-toolbar-right">
        <span id="jobs-count" class="muted tabular">{{
          s.loaded ? t("jobs.count", { count: s.total }) : ""
        }}</span>
        <button
          v-if="notifPerm !== 'unsupported'"
          type="button"
          class="ghost icon-btn"
          :disabled="notifPerm === 'denied'"
          :aria-label="
            notifPerm === 'granted'
              ? t('jobs.notifyEnabled')
              : notifPerm === 'denied'
                ? t('jobs.notifyDenied')
                : t('jobs.notifyEnable')
          "
          :title="
            notifPerm === 'granted'
              ? t('jobs.notifyEnabled')
              : notifPerm === 'denied'
                ? t('jobs.notifyDenied')
                : t('jobs.notifyEnable')
          "
          @click="requestNotifications"
        >
          <AppIcon
            :name="notifPerm === 'denied' ? 'bell-off' : 'bell'"
            :size="17"
            :style="notifPerm === 'granted' ? 'color: var(--ac)' : undefined"
          />
        </button>
        <button
          id="refresh-jobs"
          type="button"
          class="icon-btn"
          :disabled="s.loading"
          :aria-busy="s.loading || undefined"
          :aria-label="t('jobs.refresh')"
          :title="t('jobs.refresh')"
          @click="store.refresh"
        >
          <AppIcon name="refresh" :size="16" :class="{ spin: s.loading }" />
        </button>
      </div>
    </div>

    <div
      id="job-status-filter"
      class="filter-bar jobs-filter-bar"
      role="group"
      :aria-label="t('jobs.filterLabel')"
    >
      <button
        v-for="p in phaseKeys"
        :key="p"
        type="button"
        :data-job-phase="p"
        :aria-pressed="s.phase === p"
        @click="store.filter(p)"
      >
        <span>{{ phaseLabel(p) }}</span>
        <span v-if="phaseCount(p) !== null" class="filter-count">{{
          phaseCount(p)
        }}</span>
      </button>
    </div>

    <div v-if="s.error" id="jobs-error" class="notice error" role="alert">
      <AppIcon name="alert" :size="16" />
      <span>{{ s.error }}</span>
      <button
        id="retry-jobs"
        type="button"
        class="btn-sm"
        @click="store.refresh"
      >
        {{ t("jobs.retryLoad") }}
      </button>
    </div>

    <div
      v-if="!s.loaded && !s.error"
      class="card skeleton-list"
      aria-busy="true"
    >
      <div v-for="i in 3" :key="i" class="skeleton-row">
        <div class="skeleton" style="height: 22px" />
        <div class="skeleton" style="height: 20px" />
        <div class="skeleton" style="height: 20px" />
        <div class="skeleton" style="height: 16px" />
      </div>
    </div>

    <div v-if="s.jobs.length" class="table-shell card">
      <table>
        <thead>
          <tr>
            <th>{{ t("jobs.colFile") }}</th>
            <th>{{ t("jobs.colModel") }}</th>
            <th>{{ t("jobs.colStatus") }}</th>
            <th>{{ t("jobs.colProgress") }}</th>
            <th>{{ t("jobs.colActions") }}</th>
          </tr>
        </thead>
        <TransitionGroup
          id="jobs-body"
          tag="tbody"
          name="list"
          @before-leave="retireRow"
        >
          <tr
            v-for="item in s.jobs"
            :key="item.id"
            :data-id="item.id"
            :class="{ 'new-job': createdIds?.includes(item.id) }"
          >
            <td>
              <div class="job-file-cell">
                <FormatBadge :filename="item.filename" />
                <div class="job-file-meta">
                  <button
                    type="button"
                    class="file-title plain"
                    :title="item.filename"
                    @click="details(item)"
                  >
                    {{ item.filename }}
                  </button>
                  <span class="muted tabular" :title="time(item.created_at)">
                    {{ item.target }} ·
                    {{
                      item.mode === "replace"
                        ? t("mode.replace")
                        : t("mode.bilingual")
                    }}
                    · {{ relativeTime(item.created_at, nowMs) }}
                  </span>
                  <p v-if="item.error" class="job-error-summary">
                    {{ item.error }}
                  </p>
                  <p v-if="item.failed_segments" class="job-warning tabular">
                    {{
                      t("jobs.failedSegments", { count: item.failed_segments })
                    }}
                  </p>
                  <div
                    v-if="s.errors[item.id]"
                    class="notice error"
                    role="alert"
                  >
                    <span>{{ s.errors[item.id] }}</span>
                  </div>
                </div>
              </div>
            </td>
            <td>
              <span
                class="model-pill"
                :title="item.model?.name || t('jobs.unconfiguredModel')"
              >
                {{ item.model?.name || t("jobs.unconfiguredModel") }}
              </span>
            </td>
            <td>
              <span class="status-chip" role="status" :class="phase(item)">{{
                statusLabel(item)
              }}</span>
            </td>
            <td>
              <div class="job-progress-stack">
                <div
                  class="job-progress-track"
                  role="progressbar"
                  :class="phase(item)"
                  :aria-valuenow="item.total > 0 ? item.translated : undefined"
                  aria-valuemin="0"
                  :aria-valuemax="item.total || 1"
                  :aria-label="t('jobs.progressAria', { name: item.filename })"
                >
                  <span
                    class="job-progress-fill"
                    :style="{ transform: `scaleX(${ratio(item)})` }"
                  ></span>
                </div>
                <div class="progress-meta muted tabular">
                  <span class="progress-label">{{ progressText(item) }}</span>
                  <span
                    v-if="jobTimingHint(item, nowMs, s.startedAt[item.id])"
                    >{{
                      jobTimingHint(item, nowMs, s.startedAt[item.id])
                    }}</span
                  >
                </div>
              </div>
            </td>
            <td>
              <JobActions
                :job="item"
                :pending="s.pending[item.id]"
                @action="action(item, $event)"
              />
            </td>
          </tr>
        </TransitionGroup>
      </table>
    </div>

    <div
      v-if="s.loaded && !s.jobs.length && !s.error"
      id="empty-state"
      class="empty-state card"
    >
      <div class="empty-icon"><AppIcon name="tasks" :size="24" /></div>
      <strong>{{
        s.search || s.phase !== "all"
          ? t("jobs.emptySearchTitle")
          : t("jobs.emptyTitle")
      }}</strong>
      <p v-if="s.search || s.phase !== 'all'" class="muted">
        {{ t("jobs.emptySearchDesc") }}
      </p>
      <button
        v-if="!s.search && s.phase === 'all'"
        id="empty-create"
        type="button"
        class="primary"
        @click="$emit('create')"
      >
        <AppIcon name="plus" :size="16" />
        {{ t("jobs.emptyCreate") }}
      </button>
    </div>

    <nav
      v-if="s.cursors.length > 1 || s.next"
      class="jobs-pagination row end"
      :aria-label="t('jobs.paginationLabel')"
    >
      <button
        id="jobs-previous"
        type="button"
        :disabled="s.cursors.length === 1 || s.loading"
        @click="store.previousPage"
      >
        {{ t("jobs.prevPage") }}
      </button>
      <span class="muted tabular">{{
        t("jobs.pageNum", { page: s.cursors.length })
      }}</span>
      <button
        id="jobs-next"
        type="button"
        :disabled="!s.next || s.loading"
        @click="store.next"
      >
        {{ t("jobs.nextPage") }}
      </button>
    </nav>

    <AppDialog
      id="job-detail-dialog"
      :open="!!job"
      variant="drawer"
      :title="t('jobs.detailTitle')"
      @update:open="detailId = null"
    >
      <div v-if="job" class="job-stepper" aria-hidden="true">
        <div
          v-for="step in stepperSteps"
          :key="step.num"
          class="step-item"
          :class="step.state"
        >
          <span class="step-dot">
            <AppIcon v-if="step.state === 'done'" name="check" :size="12" />
            <AppIcon
              v-else-if="step.state === 'failed'"
              name="close"
              :size="12"
            />
            <template v-else>{{ step.num }}</template>
          </span>
          <span>{{ step.label }}</span>
        </div>
      </div>

      <dl id="job-detail-content" class="detail-fields">
        <template v-for="[k, v] in fields" :key="k">
          <dt>{{ k }}</dt>
          <dd class="tabular">{{ v }}</dd>
        </template>
      </dl>

      <div v-if="job?.error" class="diag-box">
        <div class="row between">
          <strong style="font-size: 13px; color: var(--err)">{{
            t("jobs.fieldError")
          }}</strong>
          <button
            type="button"
            class="ghost btn-sm"
            @click="copyDiagnostics(job.error!)"
          >
            <AppIcon name="copy" :size="14" />
            {{ t("jobs.copyError") }}
          </button>
        </div>
        <pre>{{ job.error }}</pre>
      </div>

      <div
        v-if="(job && s.errors[job.id]) || detailError"
        id="job-detail-error"
        class="notice error"
        role="alert"
      >
        <AppIcon name="alert" :size="16" />
        <span>{{ (job && s.errors[job.id]) || detailError }}</span>
      </div>

      <div v-if="deleting && job && terminal(job)" class="notice error">
        <span>{{ t("jobs.deleteConfirmText") }}</span>
        <button
          type="button"
          class="danger btn-sm"
          :disabled="s.pending[job.id]"
          @click="remove"
        >
          {{ t("jobs.confirmDelete") }}
        </button>
        <button type="button" class="btn-sm" @click="deleting = false">
          {{ t("jobs.keepRecord") }}
        </button>
      </div>

      <template #footer>
        <JobActions
          v-if="job"
          id="job-detail-actions"
          :job="job"
          detail
          :pending="s.pending[job.id]"
          @action="action(job, $event)"
        />
      </template>
    </AppDialog>
  </section>
</template>
