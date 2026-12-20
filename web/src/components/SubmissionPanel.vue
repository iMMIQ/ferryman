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
import {
  bytes,
  fileExtension,
  pathLabel,
  errorText,
  outputName,
  generateUuid,
  isModelAvailable,
} from "../lib/format";
import { t } from "../composables/useI18n";
import { useToast } from "../composables/useToast";
import AppIcon from "./ui/AppIcon.vue";
import AppDialog from "./ui/AppDialog.vue";
import FormatBadge from "./ui/FormatBadge.vue";
import Seg from "./ui/Seg.vue";
import FolderPicker from "./FolderPicker.vue";

const props = defineProps<{
  models: ModelsStore;
  completed: (ids: string[], msg: string) => Promise<void>;
}>();
defineEmits<{ "manage-models": [] }>();

const toast = useToast();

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
const FORMAT_PILLS = [
  "EPUB",
  "DOCX",
  "PDF",
  "MD",
  "TXT",
  "SRT",
  "VTT",
  "ASS",
  "LRC",
];
const KEY = "ferryman-mounted-submission";
const PREFS_KEY = "ferryman-composer-prefs";
const langs = [
  "中文",
  "English",
  "日本語",
  "한국어",
  "Français",
  "Deutsch",
  "Español",
];
const quickLangs = ["中文", "English", "日本語", "한국어"];

const srcOpts = computed(
  () =>
    [
      ["upload", t("create.sourceUpload")],
      ["mounted", t("create.sourceMounted")],
    ] as const,
);
const stratOpts = computed(
  () =>
    [
      ["sibling_suffix", t("create.strategySuffix")],
      ["sibling_overwrite", t("create.strategyOverwrite")],
      ["directory", t("create.strategyDirectory")],
    ] as const,
);

function loadPrefs() {
  try {
    const raw = JSON.parse(localStorage.getItem(PREFS_KEY) || "null");
    if (raw && typeof raw === "object") return raw as Record<string, unknown>;
  } catch {}
  return {};
}
const savedPrefs = loadPrefs();

const s = reactive({
  stage: "editing" as "editing" | "previewing" | "confirming" | "submitting",
  sourceMode: "upload" as "upload" | "mounted",
  files: [] as File[],
  sources: [] as Source[],
  save: null as Source | null,
  model_id: typeof savedPrefs.model_id === "string" ? savedPrefs.model_id : "",
  target: typeof savedPrefs.target === "string" ? savedPrefs.target : "中文",
  mode: (savedPrefs.mode === "replace" ? "replace" : "bilingual") as
    "bilingual" | "replace",
  strategy: "sibling_suffix" as RequestData["save_strategy"],
  batch:
    typeof savedPrefs.batch === "number" &&
    savedPrefs.batch >= 1 &&
    savedPrefs.batch <= 100
      ? savedPrefs.batch
      : 25,
  context:
    typeof savedPrefs.context === "number" &&
    savedPrefs.context >= 0 &&
    savedPrefs.context <= 50
      ? savedPrefs.context
      : 5,
  cache: typeof savedPrefs.cache === "boolean" ? savedPrefs.cache : true,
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
const settingsSummary = computed(() => {
  const parts: string[] = [];
  if (showSave.value && s.save)
    parts.push(pathLabel(s.save.storage, s.save.path));
  if (s.batch !== 25 || s.context !== 5)
    parts.push(
      t("create.summaryBatch", { batch: s.batch, context: s.context }),
    );
  if (!s.cache) parts.push(t("create.cacheSummaryOff"));
  return parts.join(" · ");
});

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
    if (attempt) {
      sessionStorage.setItem(KEY, JSON.stringify(attempt));
    } else {
      sessionStorage.removeItem(KEY);
    }
  } catch {}
};

watch(
  () => [s.target, s.mode, s.model_id, s.batch, s.context, s.cache],
  () => {
    try {
      localStorage.setItem(
        PREFS_KEY,
        JSON.stringify({
          target: s.target,
          mode: s.mode,
          model_id: s.model_id,
          batch: s.batch,
          context: s.context,
          cache: s.cache,
        }),
      );
    } catch {}
  },
);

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
  { flush: "sync" },
);
watch(
  () =>
    [
      props.models.loaded.value,
      props.models.connected.value,
      props.models.models.value,
    ] as const,
  ([loaded, connected, list]) => {
    if (!loaded || !connected || locked.value) return;
    const stillValid = list.some((m) => m.target.id === s.model_id);
    if (!s.model_id || !stillValid) {
      s.model_id = list.find((m) => isModelAvailable(m))?.target.id || "";
    }
  },
  { immediate: true },
);

function addFiles(files: File[]) {
  if (locked.value) return;
  const errs: string[] = [];
  for (const f of files) {
    const ext = fileExtension(f.name);
    if (!EXTS.has(ext))
      errs.push(t("create.unsupportedFormat", { name: f.name }));
    else if (f.size > s.maxBytes)
      errs.push(
        t("create.exceedsLimit", { name: f.name, max: bytes(s.maxBytes) }),
      );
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

function addDroppedFiles(files: File[]) {
  if (locked.value) return;
  s.sourceMode = "upload";
  addFiles(files);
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
    return void (s.error = t("create.errNoFiles"));
  if (s.sourceMode === "mounted" && !s.sources.length)
    return void (s.error = t("create.errNoSources"));
  if (s.sourceMode === "mounted" && s.strategy === "directory" && !s.save)
    return void (s.error = t("create.errNoSaveDir"));
  if (!s.model_id) return void (s.error = t("create.errNoModel"));
  if (!selModel.value || !isModelAvailable(selModel.value))
    return void (s.error = t("create.errUnavailableModel"));
  if (!s.target.trim()) return void (s.error = t("create.errEmptyTarget"));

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
            ? t("create.skippedConflict")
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

    const hasSkips = result.files.some((f) => !!f.skip_reason);
    const hasOverwrite = result.files.some(
      (f) => f.overwrite && !f.skip_reason,
    );
    if (
      sourceMode === "upload" &&
      !hasSkips &&
      !hasOverwrite &&
      result.eligible_count > 0
    ) {
      await submit(true);
      return;
    }
    s.stage = "confirming";
  } catch (e) {
    if (!isCancelled(e) && ctrl === previewCtrl) {
      s.error = t("create.errPreview", { reason: errorText(e) });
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

async function submit(direct = false) {
  if (
    (!direct && s.stage !== "confirming") ||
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
        if (cancelled) throw new Error(t("create.uploadCancelled"));
        Object.assign(s, {
          uploading: true,
          progress: 0,
          uploadLabel: t("create.uploadItem", {
            index: i + 1,
            total: cap.files.length,
            name: file.name,
          }),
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
        attempt = { payload, id: generateUuid() };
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
      if (sk) s.result = t("create.createdWithSkipped", { added, skipped: sk });
      attempt = undefined;
      saveAttempt();
    }
    if (!s.result) s.result = t("create.createdSuccess", { added });
    const notice = s.result;
    toast.success(notice);
    await props.completed(ids, notice);
    s.result = "";
  } catch (e) {
    s.error =
      cap.sourceMode === "mounted"
        ? t("create.errMountedRetry", { reason: errorText(e) })
        : t("create.errUploadRetry", {
            prefix: added ? t("create.errUploadPrefix", { added }) : "",
            reason: errorText(e),
          });
  } finally {
    activeXhr = snap = undefined;
    s.uploading = false;
    s.progress = null;
    s.uploadLabel = "";
    s.stage = "editing";
    s.preview = null;
  }
}

const summary = computed(() =>
  s.preview && snap
    ? t("create.confirmSummary", {
        eligible: snap.preview.eligible_count,
        skipped: snap.preview.files.length - snap.preview.eligible_count,
        target: snap.request.target,
        mode:
          snap.request.mode === "replace"
            ? t("mode.replace")
            : t("mode.bilingual"),
      })
    : "",
);
const reveal = (e: Event) => {
  const d = (e.target as HTMLElement).closest("details");
  if (d) d.open = true;
};

defineExpose({ chooseFile, addDroppedFiles });
</script>
<template>
  <section class="submit-panel" :aria-label="t('create.title')">
    <form
      id="job-form"
      class="stack"
      :aria-busy="locked"
      @submit.prevent="preview"
      @invalid.capture="reveal"
    >
      <fieldset class="draft-fields stack" :disabled="locked">
        <section class="source-section card composer-card stack">
          <div class="row between wrap">
            <h2>
              {{
                s.sourceMode === "upload" && s.files.length
                  ? t("create.filesCount", { count: s.files.length })
                  : t("create.filesHeading")
              }}
            </h2>
            <div v-if="s.sourceMode === 'upload'" class="row">
              <button
                v-if="s.files.length"
                type="button"
                class="ghost btn-sm"
                @click="s.files = []"
              >
                {{ t("create.clearFiles") }}
              </button>
              <button
                id="add-files"
                type="button"
                class="ghost btn-sm"
                @click="chooseFile"
              >
                <AppIcon name="plus" :size="15" />{{ t("create.addFiles") }}
              </button>
            </div>
          </div>

          <Seg
            v-model="s.sourceMode"
            name="source"
            :label="t('create.sourceLabel')"
            :options="srcOpts"
          />

          <div
            v-show="s.sourceMode === 'upload'"
            class="upload-area stack-sm"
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
            >
              <span class="drop-zone-icon">
                <AppIcon name="upload" :size="22" />
              </span>
              <strong>{{ t("create.dropTitle") }}</strong>
              <span id="upload-hint" class="muted">{{
                t("create.dropHint", { max: bytes(s.maxBytes) })
              }}</span>
              <span class="drop-formats" aria-hidden="true">
                <span
                  v-for="fmt in FORMAT_PILLS"
                  :key="fmt"
                  class="drop-format-pill"
                  >{{ fmt }}</span
                >
              </span>
            </label>

            <TransitionGroup
              id="upload-list"
              tag="ul"
              name="list"
              class="upload-list"
              :aria-label="t('create.uploadListLabel')"
              @before-leave="(el) => el.setAttribute('inert', '')"
            >
              <li
                v-for="(file, i) in s.files"
                :key="`${file.name}:${file.size}:${file.lastModified}`"
              >
                <FormatBadge :filename="file.name" />
                <span class="upload-filename">
                  {{ file.name }}
                  <small class="tabular">
                    {{ bytes(file.size) }} ·
                    {{
                      t("create.outputPreview", {
                        name: outputName(file.name, s.mode),
                      })
                    }}
                  </small>
                </span>
                <button
                  type="button"
                  class="ghost icon-btn"
                  :data-remove-file="i"
                  :aria-label="t('create.removeFile', { name: file.name })"
                  @click="removeFile(i)"
                >
                  <AppIcon name="close" :size="16" />
                </button>
              </li>
            </TransitionGroup>

            <div
              v-if="s.validation"
              id="upload-validation"
              class="notice error"
              role="alert"
            >
              <AppIcon name="alert" :size="16" />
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
            <span class="row">
              <AppIcon name="folder" :size="18" class="folder-icon" />
              <span>
                <span class="muted">{{ t("create.pickSource") }}</span>
                <strong>{{
                  s.sources.length
                    ? t("create.selectedItems", { count: s.sources.length })
                    : t("create.pickSourcePlaceholder")
                }}</strong>
              </span>
            </span>
            <AppIcon name="chevron-right" :size="16" />
          </button>
        </section>

        <section class="card composer-card stack">
          <h2>{{ t("create.settingsHeading") }}</h2>

          <div class="grid2">
            <div>
              <label class="field-label" for="target-language">{{
                t("create.targetLanguage")
              }}</label>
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
              <div class="quick-chips">
                <button
                  v-for="lang in quickLangs"
                  :key="lang"
                  type="button"
                  class="chip-btn"
                  :aria-pressed="s.target.trim() === lang"
                  @click="s.target = lang"
                >
                  {{ lang }}
                </button>
              </div>
            </div>

            <div>
              <label for="translation-preset" class="field-label">{{
                t("create.modelLabel")
              }}</label>
              <select id="translation-preset" v-model="s.model_id">
                <option value="" disabled>
                  {{ t("create.modelPlaceholder") }}
                </option>
                <option
                  v-for="m in models.models.value"
                  :key="m.target.id"
                  :value="m.target.id"
                  :disabled="!isModelAvailable(m)"
                >
                  {{ m.target.name
                  }}{{
                    m.source === "custom" ? t("create.modelCustomSuffix") : ""
                  }}{{
                    !isModelAvailable(m)
                      ? t("create.modelUnavailableSuffix")
                      : ""
                  }}
                </option>
              </select>
            </div>
          </div>

          <div
            v-if="
              models.loaded.value &&
              models.connected.value &&
              !models.models.value.length
            "
            class="model-empty-callout"
          >
            <div class="stack-sm" style="gap: 2px">
              <strong>{{ t("create.noModelsTitle") }}</strong>
              <small>{{ t("create.noModelsDesc") }}</small>
            </div>
            <button
              id="configure-models"
              type="button"
              class="primary btn-sm"
              @click="$emit('manage-models')"
            >
              {{ t("create.configureModels") }}
            </button>
          </div>

          <div
            v-if="selModel && !isModelAvailable(selModel)"
            class="notice error"
            role="alert"
          >
            <AppIcon name="alert" :size="16" />
            <span>{{ t("create.modelUnavailable") }}</span>
          </div>

          <fieldset>
            <legend>{{ t("create.outputMode") }}</legend>
            <div class="output-mode-grid">
              <label
                class="mode-card"
                :class="{ active: s.mode === 'bilingual' }"
              >
                <input
                  v-model="s.mode"
                  type="radio"
                  name="mode"
                  value="bilingual"
                />
                <span class="mode-card-title">
                  <span>{{ t("mode.bilingual") }}</span>
                  <AppIcon
                    v-if="s.mode === 'bilingual'"
                    name="check"
                    :size="16"
                  />
                </span>
                <span class="mode-card-desc">{{
                  t("mode.bilingualDesc")
                }}</span>
              </label>

              <label
                class="mode-card"
                :class="{ active: s.mode === 'replace' }"
              >
                <input
                  v-model="s.mode"
                  type="radio"
                  name="mode"
                  value="replace"
                />
                <span class="mode-card-title">
                  <span>{{ t("mode.replace") }}</span>
                  <AppIcon
                    v-if="s.mode === 'replace'"
                    name="check"
                    :size="16"
                  />
                </span>
                <span class="mode-card-desc">{{ t("mode.replaceDesc") }}</span>
              </label>
            </div>
          </fieldset>

          <Seg
            v-if="s.sourceMode === 'mounted'"
            v-model="s.strategy"
            name="save_strategy"
            :label="t('create.saveStrategy')"
            :options="stratOpts"
          />

          <p
            v-if="
              s.sourceMode === 'mounted' && s.strategy === 'sibling_overwrite'
            "
            id="save-hint"
            class="notice warn"
          >
            <AppIcon name="alert" :size="16" />
            <span>{{ t("create.overwriteHint") }}</span>
          </p>

          <details
            class="settings"
            :open="s.sourceMode === 'mounted' && s.strategy === 'directory'"
          >
            <summary>
              <AppIcon name="sliders" :size="15" />
              <span>{{ t("create.moreSettings") }}</span>
              <span v-if="settingsSummary" class="settings-summary-pill">{{
                settingsSummary
              }}</span>
              <AppIcon
                name="chevron-down"
                :size="16"
                class="settings-chevron"
                :style="settingsSummary ? undefined : 'margin-left: auto'"
              />
            </summary>

            <div v-if="showSave">
              <span class="field-label">{{ t("create.saveLocation") }}</span>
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
                        : s.sourceMode === "mounted"
                          ? t("create.selectSaveDir")
                          : t("create.downloadAfter")
                    }}</strong></span
                  >
                  <AppIcon name="chevron-right" :size="16" />
                </button>
                <button
                  v-if="s.save"
                  id="clear-save-directory"
                  type="button"
                  class="icon-btn"
                  :aria-label="t('create.clearSaveLocation')"
                  @click="s.save = null"
                >
                  <AppIcon name="close" :size="16" />
                </button>
              </div>
            </div>

            <div class="grid2">
              <label>
                {{ t("create.batchSize") }}
                <input
                  v-model.number="s.batch"
                  name="batch_size"
                  type="number"
                  min="1"
                  max="100"
                  step="1"
                  required
                />
              </label>
              <label>
                {{ t("create.contextSegments") }}
                <input
                  v-model.number="s.context"
                  name="context_segments"
                  type="number"
                  min="0"
                  max="50"
                  step="1"
                  required
                />
              </label>
            </div>

            <label class="row check-setting">
              <input id="cache-enabled" v-model="s.cache" type="checkbox" />
              <span>{{ t("create.cacheEnabled") }}</span>
            </label>
          </details>
        </section>
      </fieldset>

      <div
        v-if="s.error"
        id="submission-error"
        class="notice error"
        role="alert"
      >
        <AppIcon name="alert" :size="16" />
        <span>{{ s.error }}</span>
      </div>
      <div
        v-if="s.result"
        id="submission-result"
        class="notice info"
        role="status"
      >
        <AppIcon name="check" :size="16" />
        <span>{{ s.result }}</span>
      </div>
      <div
        v-if="s.stage === 'submitting'"
        id="upload-progress"
        class="card composer-card stack-sm"
        role="status"
      >
        <div class="row between">
          <label v-if="s.uploading" for="upload-meter" class="tabular">
            {{ s.uploadLabel || t("create.uploadPreparing") }}
            {{ s.progress !== null ? `${s.progress}%` : "" }}
          </label>
          <span v-else class="tabular">
            {{ s.uploadLabel || t("create.uploadPreparing") }}
          </span>
          <button
            v-if="s.sourceMode === 'upload'"
            id="cancel-upload"
            type="button"
            class="btn-sm"
            @click="cancelUpload"
          >
            {{ t("create.cancelUpload") }}
          </button>
        </div>
        <progress
          v-if="s.uploading"
          id="upload-meter"
          :value="s.progress ?? undefined"
          max="100"
        />
      </div>

      <div class="submit-bar row wrap">
        <div class="submit-summary tabular">
          {{
            s.sourceMode === "upload"
              ? t("create.filesCount", { count: s.files.length })
              : t("create.selectedItems", { count: s.sources.length })
          }}
          <span v-if="selModel"> · {{ selModel.target.name }}</span>
        </div>
        <button
          v-if="s.stage === 'previewing'"
          id="cancel-preview"
          type="button"
          @click="edit"
        >
          {{ t("create.cancelPreview") }}
        </button>
        <button
          id="submit-job"
          type="submit"
          class="primary"
          :disabled="locked"
          :aria-busy="locked || undefined"
        >
          <span>{{
            s.stage === "previewing"
              ? t("create.previewing")
              : s.stage === "submitting"
                ? t("create.submitting")
                : t("create.submit")
          }}</span>
          <AppIcon v-if="!locked" name="arrow-right" :size="16" />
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
      :title="t('create.confirmTitle')"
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
              ? t("create.confirmSkip", { reason: f.skip_reason })
              : `${f.overwrite ? t("create.confirmOverwriteLabel") : t("create.confirmCopyLabel")} → ${f.save_storage ? pathLabel(f.save_storage, f.save_path) : t("create.confirmDownloadPrefix", { path: f.save_path })}`
          }}</span>
        </div>
      </div>
      <label v-if="overwrite" class="row check-setting">
        <input
          id="confirm-overwrite"
          v-model="s.acknowledged"
          type="checkbox"
        />
        <span>{{ t("create.confirmAck") }}</span>
      </label>
      <template #footer>
        <button type="button" @click="edit">
          {{ t("create.backToEdit") }}
        </button>
        <button
          id="confirm-submit"
          type="button"
          class="primary"
          :disabled="
            !s.preview?.eligible_count || (overwrite && !s.acknowledged)
          "
          @click="submit()"
        >
          {{ t("create.confirmSubmit") }}
        </button>
      </template>
    </AppDialog>
  </section>
</template>
