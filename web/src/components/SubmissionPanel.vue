<script setup lang="ts">
import {
  reactive,
  ref,
  computed,
  watch,
  nextTick,
  onMounted,
  onUnmounted,
} from "vue";
import type { ModelsStore } from "../composables/useModels";
import type {
  ClientConfig,
  Source,
  RequestData,
  Preview,
  Listing,
  CreatedJobs,
} from "../lib/types";
import { api, json, isCancelled, uploadForm } from "../lib/api";
import { bytes, pathLabel, errorText, outputName } from "../lib/format";
import AppIcon from "./ui/AppIcon.vue";
import AppDialog from "./ui/AppDialog.vue";
import Seg from "./ui/Seg.vue";
import FolderPicker from "./FolderPicker.vue";

const props = defineProps<{
  models: ModelsStore;
  completed: (ids: string[], msg: string) => Promise<void>;
}>();
defineEmits<{ "manage-models": [] }>();

const EXTS = new Set([
  "epub",
  "docx",
  "pdf",
  "srt",
  "vtt",
  "ass",
  "ssa",
  "lrc",
  "txt",
  "md",
  "markdown",
]);
const KEY = "ferryman-mounted-submission";
const langs = [
  "中文",
  "English",
  "日本語",
  "한국어",
  "Français",
  "Deutsch",
  "Español",
];
const srcOpts = [
  ["upload", "上传文件"],
  ["mounted", "文稿与网盘"],
] as const;
const modeOpts = [
  ["bilingual", "双语对照"],
  ["replace", "仅译文"],
] as const;
const stratOpts = [
  ["sibling_suffix", "保存副本"],
  ["sibling_overwrite", "覆盖原文件"],
  ["directory", "统一目录"],
] as const;

const s = reactive({
  stage: "editing" as "editing" | "previewing" | "confirming" | "submitting",
  sourceMode: "upload" as "upload" | "mounted",
  files: [] as File[],
  sources: [] as Source[],
  save: null as Source | null,
  model_id: "",
  target: "中文",
  mode: "bilingual" as "bilingual" | "replace",
  strategy: "sibling_suffix" as RequestData["save_strategy"],
  batch: 25,
  context: 5,
  cache: true,
  maxBytes: 512 * 1024 * 1024,
  validation: "",
  error: "",
  result: "",
  progress: 0 as number | null,
  uploadLabel: "",
  uploading: false,
  acknowledged: false,
  preview: null as Preview | null,
});

const locked = computed(() => s.stage !== "editing");
const selModel = computed(() =>
  props.models.models.value.find((m) => m.target.id === s.model_id),
);
const overwrite = computed(() =>
  s.preview?.files.some((f) => f.overwrite && !f.skip_reason),
);
const showSave = computed(
  () => s.sourceMode === "upload" || s.strategy === "directory",
);
const pickerOpen = ref(false);
const pickerPurpose = ref<"source" | "save">("source");
const fileInput = ref<HTMLInputElement>();
const dragging = ref(false);

let snap:
  | {
      request: RequestData;
      files: File[];
      sourceMode: "upload" | "mounted";
      preview: Preview;
    }
  | undefined;
let previewCtrl: AbortController | undefined;
let activeXhr: XMLHttpRequest | undefined;
let cancelled = false;
let attempt: { payload: string; id: string } | undefined;

try {
  const v = JSON.parse(sessionStorage.getItem(KEY) || "null");
  if (typeof v?.payload === "string" && typeof v?.id === "string") attempt = v;
} catch {}
const saveAttempt = () => {
  try {
    attempt
      ? sessionStorage.setItem(KEY, JSON.stringify(attempt))
      : sessionStorage.removeItem(KEY);
  } catch {}
};

onMounted(() =>
  api<ClientConfig>("/api/config")
    .then((c) => (s.maxBytes = c.max_upload_bytes))
    .catch(() => {}),
);
onUnmounted(() => {
  previewCtrl?.abort();
  cancelUpload();
});
watch(
  () => s.sourceMode,
  () => (s.validation = ""),
);
watch(
  () => props.models.models.value,
  (list) => {
    if (!s.model_id && !locked.value)
      s.model_id = list.find((m) => m.available)?.target.id || "";
  },
  { immediate: true },
);

function addFiles(files: File[]) {
  if (locked.value) return;
  const errs: string[] = [];
  for (const f of files) {
    const ext = f.name.split(".").at(-1)?.toLowerCase() || "";
    if (!EXTS.has(ext)) errs.push(`${f.name}：不支持的格式`);
    else if (f.size > s.maxBytes)
      errs.push(`${f.name}：超过 ${bytes(s.maxBytes)}`);
    else if (
      !s.files.some(
        (x) =>
          x.name === f.name &&
          x.size === f.size &&
          x.lastModified === f.lastModified,
      )
    )
      s.files.push(f);
  }
  s.validation = errs.join("；");
}
const onPick = (e: Event) => {
  const el = e.target as HTMLInputElement;
  addFiles([...(el.files || [])]);
  el.value = "";
};
const onDrop = (e: DragEvent) => {
  dragging.value = false;
  addFiles([...(e.dataTransfer?.files || [])]);
};
const pick = (p: "source" | "save") => {
  if (!locked.value) {
    pickerPurpose.value = p;
    pickerOpen.value = true;
  }
};
const chooseFile = () => {
  if (!locked.value) {
    s.sourceMode = "upload";
    fileInput.value?.click();
  }
};

async function removeFile(i: number) {
  const focused = document.activeElement?.matches("[data-remove-file]");
  s.files.splice(i, 1);
  await nextTick();
  if (focused) {
    const btns = document.querySelectorAll<HTMLButtonElement>(
      "#upload-list li:not(.list-leave-active) [data-remove-file]",
    );
    (
      btns[Math.min(i, btns.length - 1)] ||
      document.querySelector<HTMLButtonElement>("#add-files")
    )?.focus();
  }
}

async function preview() {
  if (locked.value) return;
  s.error = s.result = "";
  if (s.sourceMode === "upload" && !s.files.length)
    return void (s.error = "请先选择至少一个文档。");
  if (s.sourceMode === "mounted" && !s.sources.length)
    return void (s.error = "请选择来源文件或目录。");
  if (s.sourceMode === "mounted" && s.strategy === "directory" && !s.save)
    return void (s.error = "请选择保存目录。");
  if (!s.model_id)
    return void (s.error = "请先选择翻译模型，或在模型与 API 中添加服务。");

  const save = showSave.value && s.save ? { ...s.save } : null;
  const data: RequestData = {
    sources: s.sources.map((x) => ({ ...x })),
    save_strategy: s.strategy,
    ...(save
      ? { save_storage: save.storage, save_path: save.path || "." }
      : {}),
    model_id: s.model_id,
    target: s.target.trim(),
    mode: s.mode,
    settings: {
      batch_size: s.batch,
      context_segments: s.context,
      cache_enabled: s.cache,
    },
  };
  const { sourceMode } = s;
  const files = s.files.slice();
  s.stage = "previewing";
  previewCtrl?.abort();
  const ctrl = (previewCtrl = new AbortController());
  try {
    let result: Preview;
    if (sourceMode === "mounted") {
      result = await api<Preview>("/api/jobs/selection/preview", {
        ...json(data),
        signal: ctrl.signal,
      });
    } else {
      const existing = new Set<string>();
      if (save) {
        const q = new URLSearchParams({
          storage: save.storage,
          path: save.path,
        });
        (
          await api<Listing>(`/api/documents?${q}`, { signal: ctrl.signal })
        ).entries.forEach((e) => existing.add(e.name));
      }
      const seen = new Set<string>();
      const entries = files.map((f) => {
        const name = outputName(f.name, data.mode);
        const skip =
          save && (existing.has(name) || seen.has(name))
            ? "输出文件已存在或同批文件重名，不会覆盖"
            : null;
        seen.add(name);
        return {
          source_path: f.name,
          save_path: `${save?.path ? `${save.path}/` : ""}${name}`,
          save_storage: save?.storage,
          skip_reason: skip,
        };
      });
      result = {
        files: entries,
        eligible_count: entries.filter((f) => !f.skip_reason).length,
      };
    }
    if (ctrl !== previewCtrl) return;
    snap = {
      request: data,
      sourceMode,
      files: files.filter((_, i) => !result.files[i]?.skip_reason),
      preview: result,
    };
    s.preview = result;
    s.acknowledged = false;
    s.stage = "confirming";
  } catch (e) {
    if (!isCancelled(e) && ctrl === previewCtrl) {
      s.error = `无法预览：${errorText(e)}`;
      s.stage = "editing";
    }
  }
}

function edit() {
  if (s.stage === "submitting") return;
  previewCtrl?.abort();
  previewCtrl = snap = undefined;
  s.preview = null;
  s.stage = "editing";
}
function cancelUpload() {
  cancelled = true;
  activeXhr?.abort();
}

async function submit() {
  if (
    s.stage !== "confirming" ||
    !snap?.preview.eligible_count ||
    (overwrite.value && !s.acknowledged)
  )
    return;
  const cap = snap;
  s.stage = "submitting";
  cancelled = false;
  let added = 0;
  const ids: string[] = [];
  try {
    if (cap.sourceMode === "upload") {
      for (const [i, file] of cap.files.entries()) {
        if (cancelled)
          throw new Error("已停止后续上传；已经加入队列的任务不会取消。");
        Object.assign(s, {
          uploading: true,
          progress: 0,
          uploadLabel: `上传 ${i + 1}/${cap.files.length}：${file.name}`,
        });
        const form = new FormData();
        form.append("file", file);
        for (const k of [
          "model_id",
          "target",
          "mode",
          "save_storage",
          "save_path",
        ] as const)
          if (cap.request[k] != null) form.append(k, String(cap.request[k]));
        for (const [k, v] of Object.entries(cap.request.settings))
          form.append(k, String(v));
        ids.push(
          await uploadForm(
            "/api/jobs",
            form,
            (p) => (s.progress = p),
            (x) => (activeXhr = x),
          ),
        );
        added++;
        s.files = s.files.filter((f) => f !== file);
      }
    } else {
      const payload = JSON.stringify(cap.request);
      if (attempt?.payload !== payload)
        attempt = { payload, id: crypto.randomUUID() };
      saveAttempt();
      const res = await api<CreatedJobs>(
        "/api/jobs/selection",
        json({ ...cap.request, request_id: attempt.id }),
        120000,
      );
      added = res.jobs.length;
      ids.push(...res.jobs.map((j) => j.id));
      const sk =
        (res.skipped_existing || 0) +
        (res.skipped_generated || 0) +
        (res.skipped_incompatible || 0) +
        (res.skipped_unsupported || 0);
      if (sk)
        s.result = `已加入 ${added} 个任务；提交时重新检查并跳过 ${sk} 个文件。`;
      attempt = undefined;
      saveAttempt();
    }
    if (!s.result) s.result = `已加入 ${added} 个任务，将自动开始翻译。`;
    await props.completed(ids, s.result);
  } catch (e) {
    s.error =
      cap.sourceMode === "mounted"
        ? `${errorText(e)} 请先刷新任务列表核实；以相同设置重试将查询原提交结果，不会重复创建任务。`
        : `${added ? `已加入 ${added} 个任务。` : ""}${errorText(e)} 未确认的文件已保留，请先核实任务列表。`;
  } finally {
    activeXhr = snap = undefined;
    s.uploading = false;
    s.stage = "editing";
    s.preview = null;
  }
}

const summary = computed(() =>
  s.preview && snap
    ? `将创建 ${snap.preview.eligible_count} 个任务，跳过 ${snap.preview.files.length - snap.preview.eligible_count} 个文件 · ${snap.request.target} · ${snap.request.mode === "replace" ? "仅译文" : "双语对照"}`
    : "",
);
const reveal = (e: Event) => {
  const d = (e.target as HTMLElement).closest("details");
  if (d) d.open = true;
};
defineExpose({ chooseFile });
</script>
<template>
  <section class="submit-panel" aria-label="新建翻译">
    <form
      id="job-form"
      class="stack"
      :aria-busy="locked"
      @submit.prevent="preview"
      @invalid.capture="reveal"
    >
      <fieldset class="draft-fields stack" :disabled="locked">
        <section class="source-section stack">
          <div class="row between">
            <h2>
              {{
                s.sourceMode === "upload" && s.files.length
                  ? `${s.files.length} 个文件`
                  : "选择文件"
              }}
            </h2>
            <button
              v-if="s.sourceMode === 'upload'"
              id="add-files"
              type="button"
              class="ghost"
              @click="chooseFile"
            >
              <AppIcon name="plus" :size="16" />添加文件
            </button>
          </div>
          <Seg
            v-model="s.sourceMode"
            name="source"
            label="翻译来源"
            :options="srcOpts"
          />
          <div
            v-show="s.sourceMode === 'upload'"
            class="upload-area"
            :class="{ dragging }"
            @dragover.prevent="dragging = !locked"
            @dragleave.prevent="dragging = false"
            @drop.prevent="onDrop"
          >
            <input
              id="file-input"
              ref="fileInput"
              type="file"
              multiple
              class="visually-hidden"
              accept=".epub,.docx,.pdf,.srt,.vtt,.ass,.ssa,.lrc,.txt,.md,.markdown"
              @change="onPick"
            />
            <label
              v-if="!s.files.length"
              id="drop-zone"
              for="file-input"
              class="drop-zone"
              ><AppIcon name="upload" :size="28" /><strong
                >拖入文档，或选择文件</strong
              ></label
            >
            <details v-if="!s.files.length" class="muted">
              <summary>支持格式与大小</summary>
              <p id="upload-hint">
                EPUB、DOCX、PDF、TXT、Markdown、字幕 · 单文件最大
                {{ bytes(s.maxBytes) }}
              </p>
            </details>
            <TransitionGroup
              id="upload-list"
              tag="ul"
              name="list"
              class="upload-list card"
              aria-label="待上传文件"
              @before-leave="(el) => el.setAttribute('inert', '')"
            >
              <li
                v-for="(file, i) in s.files"
                :key="`${file.name}:${file.size}:${file.lastModified}`"
              >
                <span class="file-type" aria-hidden="true"
                  ><AppIcon name="file"
                /></span>
                <span class="upload-filename"
                  >{{ file.name }}<small>{{ bytes(file.size) }}</small></span
                >
                <button
                  type="button"
                  class="ghost"
                  :data-remove-file="i"
                  :aria-label="`移除 ${file.name}`"
                  @click="removeFile(i)"
                >
                  ×
                </button>
              </li>
            </TransitionGroup>
            <div
              v-if="s.validation"
              id="upload-validation"
              class="notice error"
              role="alert"
            >
              <span>{{ s.validation }}</span>
            </div>
          </div>
          <button
            v-if="s.sourceMode === 'mounted'"
            id="source-directory"
            type="button"
            class="path-picker"
            @click="pick('source')"
          >
            <span
              >来源文件与目录<strong>{{
                s.sources.length
                  ? `已选 ${s.sources.length} 项`
                  : "选择文件或目录"
              }}</strong></span
            ><span aria-hidden="true">›</span>
          </button>
        </section>

        <section class="stack">
          <div class="grid2">
            <div>
              <label class="field-label" for="target-language">目标语言</label>
              <input
                id="target-language"
                v-model="s.target"
                name="target"
                list="target-languages"
                maxlength="64"
                required
                autocomplete="off"
              />
              <datalist id="target-languages">
                <option v-for="l in langs" :key="l" :value="l" />
              </datalist>
            </div>
            <div>
              <label for="translation-preset" class="field-label"
                >翻译模型</label
              >
              <select id="translation-preset" v-model="s.model_id">
                <option value="" disabled>请选择模型</option>
                <option
                  v-for="m in models.models.value"
                  :key="m.target.id"
                  :value="m.target.id"
                  :disabled="!m.available"
                >
                  {{ m.target.name
                  }}{{ m.source === "custom" ? " · 自定义" : ""
                  }}{{ !m.available ? " · 不可用" : "" }}
                </option>
              </select>
              <button
                v-if="models.loaded.value && !models.models.value.length"
                id="configure-models"
                type="button"
                class="ghost"
                @click="$emit('manage-models')"
              >
                添加模型
              </button>
            </div>
          </div>
          <div
            v-if="selModel && !selModel.available"
            class="notice error"
            role="alert"
          >
            <span>所选模型当前不可用，请选择其他模型。</span>
          </div>
          <Seg
            v-model="s.mode"
            name="mode"
            label="输出方式"
            class="output-options"
            :options="modeOpts"
          />
          <Seg
            v-if="s.sourceMode === 'mounted'"
            v-model="s.strategy"
            name="save_strategy"
            label="保存方式"
            :options="stratOpts"
          />
          <p
            v-if="
              s.sourceMode === 'mounted' && s.strategy === 'sibling_overwrite'
            "
            id="save-hint"
            class="job-warning"
          >
            将覆盖来源文件，提交前需确认
          </p>
          <details
            class="settings"
            :open="s.sourceMode === 'mounted' && s.strategy === 'directory'"
          >
            <summary>
              更多设置<span v-if="s.save">{{
                pathLabel(s.save.storage, s.save.path)
              }}</span>
            </summary>
            <div v-if="showSave">
              <span class="field-label">保存位置</span>
              <div class="row">
                <button
                  id="save-directory"
                  type="button"
                  class="path-picker"
                  @click="pick('save')"
                >
                  <span
                    ><strong>{{
                      s.save
                        ? pathLabel(s.save.storage, s.save.path)
                        : "完成后下载"
                    }}</strong></span
                  ><span aria-hidden="true">›</span>
                </button>
                <button
                  v-if="s.save"
                  id="clear-save-directory"
                  type="button"
                  aria-label="清除保存位置"
                  @click="s.save = null"
                >
                  ×
                </button>
              </div>
            </div>
            <div class="grid2">
              <label
                >每批段数<input
                  v-model.number="s.batch"
                  name="batch_size"
                  type="number"
                  min="1"
                  max="100"
                  step="1"
                  required
              /></label>
              <label
                >上下文段数<input
                  v-model.number="s.context"
                  name="context_segments"
                  type="number"
                  min="0"
                  max="50"
                  step="1"
                  required
              /></label>
            </div>
            <label class="row check-setting"
              ><input
                id="cache-enabled"
                v-model="s.cache"
                type="checkbox"
              />使用翻译缓存</label
            >
          </details>
        </section>
      </fieldset>

      <div
        v-if="s.error"
        id="submission-error"
        class="notice error"
        role="alert"
      >
        <span>{{ s.error }}</span>
      </div>
      <div
        v-if="s.result"
        id="submission-result"
        class="notice info"
        role="status"
      >
        <span>{{ s.result }}</span>
      </div>
      <div
        v-if="s.stage === 'submitting'"
        id="upload-progress"
        class="stack"
        role="status"
      >
        <label for="upload-meter"
          >{{ s.uploadLabel || "正在准备任务…" }}
          {{
            s.uploading && s.progress !== null ? `${s.progress}%` : ""
          }}</label
        >
        <progress
          v-if="s.uploading"
          id="upload-meter"
          :value="s.progress ?? undefined"
          max="100"
        />
        <button
          v-if="s.sourceMode === 'upload'"
          id="cancel-upload"
          type="button"
          @click="cancelUpload"
        >
          取消上传
        </button>
      </div>
      <div class="submit-bar row wrap">
        <div class="submit-summary">
          {{
            s.sourceMode === "upload"
              ? `${s.files.length} 个文件`
              : `已选 ${s.sources.length} 项`
          }}
        </div>
        <button
          id="submit-job"
          type="submit"
          class="primary"
          :disabled="locked"
          :aria-busy="locked || undefined"
        >
          {{
            s.stage === "previewing"
              ? "正在预览…"
              : s.stage === "submitting"
                ? "正在提交…"
                : "开始翻译"
          }}
        </button>
        <button
          v-if="s.stage === 'previewing'"
          id="cancel-preview"
          type="button"
          @click="edit"
        >
          取消预览
        </button>
      </div>
    </form>

    <FolderPicker
      v-model:open="pickerOpen"
      :purpose="pickerPurpose"
      :selections="s.sources"
      :save="s.save"
      @select="s.sources = $event"
      @save="s.save = $event"
    />
    <AppDialog
      id="submission-dialog"
      :open="s.stage === 'confirming'"
      title="确认翻译任务"
      @update:open="(v) => !v && edit()"
    >
      <p id="submission-summary">{{ summary }}</p>
      <div id="submission-files">
        <div
          v-for="(f, i) in s.preview?.files"
          :key="i"
          class="preview-file"
          :class="{ skipped: f.skip_reason }"
        >
          <strong>{{
            f.source_storage
              ? pathLabel(f.source_storage, f.source_path)
              : f.source_path
          }}</strong>
          <span class="muted">{{
            f.skip_reason
              ? `跳过：${f.skip_reason}`
              : `${f.overwrite ? "覆盖原文件" : "保存副本"} → ${f.save_storage ? pathLabel(f.save_storage, f.save_path) : `完成后下载 / ${f.save_path}`}`
          }}</span>
        </div>
      </div>
      <label v-if="overwrite" class="row check-setting"
        ><input
          id="confirm-overwrite"
          v-model="s.acknowledged"
          type="checkbox"
        />我确认覆盖以上文件，原内容将被替换</label
      >
      <template #footer>
        <button @click="edit">返回修改</button>
        <button
          id="confirm-submit"
          class="primary"
          :disabled="
            !s.preview?.eligible_count || (overwrite && !s.acknowledged)
          "
          @click="submit"
        >
          确认加入队列
        </button>
      </template>
    </AppDialog>
  </section>
</template>
