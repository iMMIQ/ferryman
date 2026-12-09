<script setup lang="ts">
import {
  computed,
  ref,
  watch,
  onBeforeUpdate,
  onUpdated,
  onUnmounted,
} from "vue";
import { api, isCancelled } from "../lib/api";
import type { JobsStore } from "../composables/useJobs";
import type { Job } from "../lib/types";
import {
  phases,
  phase,
  pathLabel,
  time,
  statusLabel,
  errorText,
  terminal,
} from "../lib/format";
import AppDialog from "./ui/AppDialog.vue";
import JobActions from "./JobActions.vue";

const props = defineProps<{ store: JobsStore; createdIds?: string[] }>();
defineEmits<{ create: [] }>();

const s = props.store.state;
const detailId = ref<string | null>(null);
const detailData = ref<Job | null>(null);
const detailError = ref("");
const deleting = ref(false);
let ctrl: AbortController | null = null;
let timer: ReturnType<typeof setTimeout> | null = null;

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
      detailError.value = errorText(e);
      timer = setTimeout(() => void fetchDetail(id), 2500);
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
  (live) => live && (detailData.value = live),
);
onUnmounted(stop);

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

const fields = computed(() => {
  const j = job.value;
  return j
    ? {
        文件名: j.filename,
        状态: statusLabel(j),
        模型: j.model?.name || "未配置模型",
        目标语言: j.target,
        输出方式: j.mode === "replace" ? "仅译文" : "双语对照",
        来源:
          j.source_path != null
            ? pathLabel(j.source_storage || "documents", j.source_path)
            : "上传文件",
        保存位置:
          j.save_path != null
            ? pathLabel(j.save_storage || "documents", j.save_path)
            : "任务内保存 · 完成后下载",
        创建时间: time(j.created_at),
        进度: `已译 ${j.translated}/${j.total} · 已处理 ${j.completed} · 未译 ${j.failed_segments}`,
        诊断: j.error || "—",
      }
    : {};
});

const ratio = (j: Job) =>
  Math.max(0, Math.min(1, j.translated / (j.total || 1)));
const progressText = (j: Job) =>
  j.total > 0
    ? `已译 ${j.translated}/${j.total} 段 · ${Math.min(100, Math.round((j.translated / j.total) * 100))}%`
    : j.status === "queued"
      ? "等待调度"
      : "准备中";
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
  await props.store.act(j.id, act);
  if (detailId.value === j.id) void fetchDetail(j.id);
}
async function remove() {
  if (job.value && (await props.store.act(job.value.id, "delete")))
    detailId.value = null;
}
</script>
<template>
  <section class="jobs-section stack" aria-labelledby="jobs-title">
    <div class="row between">
      <div>
        <h2 id="jobs-title" class="visually-hidden">翻译记录</h2>
        <span id="jobs-count" class="muted">{{
          s.loaded ? `${s.total} 项` : ""
        }}</span>
      </div>
      <button
        id="refresh-jobs"
        :disabled="s.loading"
        :aria-busy="s.loading || undefined"
        aria-label="刷新任务"
        @click="store.refresh"
      >
        ↻
      </button>
    </div>
    <div
      id="job-status-filter"
      class="filter-bar"
      role="group"
      aria-label="筛选任务状态"
    >
      <button
        v-for="p in phases"
        :key="p.value"
        :data-job-phase="p.value"
        :aria-pressed="s.phase === p.value"
        @click="store.filter(p.value)"
      >
        {{ p.label }}
      </button>
    </div>
    <div v-if="s.error" id="jobs-error" class="notice error" role="alert">
      <span>{{ s.error }}</span
      ><button id="retry-jobs" @click="store.refresh">重试</button>
    </div>
    <div v-if="s.jobs.length" class="table-shell card">
      <table>
        <thead>
          <tr>
            <th>文件</th>
            <th>模型</th>
            <th>状态</th>
            <th>进度</th>
            <th>操作</th>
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
              <button
                class="file-title plain"
                :title="item.filename"
                @click="details(item)"
              >
                {{ item.filename }}
              </button>
              <span class="muted"
                >{{ item.target }} ·
                {{ item.mode === "replace" ? "仅译文" : "双语对照" }}</span
              >
              <p v-if="item.error" class="job-error-summary">
                {{ item.error }}
              </p>
              <p v-if="item.failed_segments" class="job-warning">
                {{ item.failed_segments }} 段未译
              </p>
              <div v-if="s.errors[item.id]" class="notice error" role="alert">
                <span>{{ s.errors[item.id] }}</span>
              </div>
            </td>
            <td class="muted">{{ item.model?.name || "未配置模型" }}</td>
            <td>
              <span class="status-chip" role="status" :class="phase(item)">{{
                statusLabel(item)
              }}</span>
            </td>
            <td>
              <div class="stack">
                <div
                  class="job-progress-track"
                  role="progressbar"
                  :class="phase(item)"
                  :aria-valuenow="item.total > 0 ? item.translated : undefined"
                  aria-valuemin="0"
                  :aria-valuemax="item.total || 1"
                  :aria-label="`${item.filename} 翻译进度`"
                >
                  <span
                    class="job-progress-fill"
                    :style="{ transform: `scaleX(${ratio(item)})` }"
                  ></span>
                </div>
                <span class="progress-label muted">{{
                  progressText(item)
                }}</span>
              </div>
            </td>
            <td>
              <JobActions
                :job="item"
                :pending="s.pending[item.id]"
                @action="action(item, $event)"
                @details="details(item)"
              />
            </td>
          </tr>
        </TransitionGroup>
      </table>
    </div>
    <div
      v-if="!s.jobs.length && !s.error"
      id="empty-state"
      class="empty-state card"
    >
      <strong>{{ s.loaded ? "暂无任务" : "正在加载任务…" }}</strong>
      <button
        v-if="s.loaded"
        id="empty-create"
        class="primary"
        @click="$emit('create')"
      >
        选择文档开始翻译
      </button>
    </div>
    <nav
      v-if="s.cursors.length > 1 || s.next"
      class="jobs-pagination row end"
      aria-label="翻译记录分页"
    >
      <button
        id="jobs-previous"
        :disabled="s.cursors.length === 1 || s.loading"
        @click="store.previousPage"
      >
        上一页
      </button>
      <span class="muted">第 {{ s.cursors.length }} 页</span>
      <button
        id="jobs-next"
        :disabled="!s.next || s.loading"
        @click="store.next"
      >
        下一页
      </button>
    </nav>
    <AppDialog
      id="job-detail-dialog"
      :open="!!job"
      title="任务详情"
      @update:open="detailId = null"
    >
      <dl id="job-detail-content" class="detail-fields">
        <template v-for="(v, k) in fields" :key="k"
          ><dt>{{ k }}</dt>
          <dd>{{ v }}</dd></template
        >
      </dl>
      <div
        v-if="(job && s.errors[job.id]) || detailError"
        id="job-detail-error"
        class="notice error"
        role="alert"
      >
        <span>{{ (job && s.errors[job.id]) || detailError }}</span>
      </div>
      <div v-if="deleting && job && terminal(job)" class="notice error">
        <span>删除这条记录及任务内文件？保存到文稿或网盘的结果不会删除。</span>
        <button class="danger" :disabled="s.pending[job.id]" @click="remove">
          确认删除
        </button>
        <button @click="deleting = false">保留记录</button>
      </div>
      <template #footer
        ><JobActions
          v-if="job"
          id="job-detail-actions"
          :job="job"
          detail
          :pending="s.pending[job.id]"
          @action="action(job, $event)"
      /></template>
    </AppDialog>
  </section>
</template>
