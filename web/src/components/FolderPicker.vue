<script setup lang="ts">
import { reactive, ref, computed, watch } from "vue";
import type { Source, Storage, Entry, Listing } from "../lib/types";
import { api, json, isCancelled } from "../lib/api";
import { storageKeys, storageLabel, bytes, errorText } from "../lib/format";
import { t } from "../composables/useI18n";
import AppDialog from "./ui/AppDialog.vue";
import AppIcon from "./ui/AppIcon.vue";
import FormatBadge from "./ui/FormatBadge.vue";

const props = defineProps<{
  open: boolean;
  purpose: "source" | "save";
  selections: Source[];
  save?: Source | null;
}>();
const emit = defineEmits<{
  "update:open": [v: boolean];
  select: [v: Source[]];
  save: [v: Source];
}>();

const kindOpts = computed(
  () =>
    [
      ["all", t("folder.kindAll")],
      ["directory", t("folder.kindDir")],
      ["file", t("folder.kindFile")],
    ] as const,
);

const s = reactive({
  storage: "documents" as Storage,
  path: "",
  parent: null as string | null,
  entries: [] as Entry[],
  loading: false,
  creating: false,
  error: "",
  createError: "",
  paths: { documents: "", remote_fs: "" } as Record<Storage, string>,
});
const search = ref("");
const kind = ref("all");
const draft = ref<Source[]>([]);
const newFolder = ref(false);
const name = ref("");
let ctrl: AbortController | null = null;

function parentOf(path: string): string | null {
  const clean = path.replace(/^\/+|\/+$/g, "");
  if (!clean) return null;
  const idx = clean.lastIndexOf("/");
  return idx < 0 ? "" : clean.slice(0, idx);
}

async function load(storage: Storage, path: string) {
  ctrl?.abort();
  const cur = (ctrl = new AbortController());
  Object.assign(s, {
    storage,
    path,
    parent: parentOf(path),
    entries: [],
    error: "",
    createError: "",
    loading: true,
  });
  try {
    const d = await api<Listing>(
      `/api/documents?${new URLSearchParams({ storage, path })}`,
      { signal: cur.signal },
    );
    if (cur !== ctrl) return;
    Object.assign(s, { path: d.path, parent: d.parent, entries: d.entries });
    s.paths[storage] = d.path;
  } catch (e) {
    if (!isCancelled(e) && cur === ctrl) s.error = errorText(e);
  } finally {
    if (cur === ctrl) s.loading = false;
  }
}

watch(
  () => props.open,
  (open) => {
    if (!open) {
      ctrl?.abort();
      ctrl = null;
      s.loading = false;
      return;
    }
    draft.value =
      props.purpose === "source" ? props.selections.map((x) => ({ ...x })) : [];
    search.value = name.value = "";
    kind.value = "all";
    newFolder.value = false;
    s.createError = "";
    const st =
      props.purpose === "save" && props.save ? props.save.storage : s.storage;
    void load(
      st,
      props.purpose === "save" && props.save ? props.save.path : s.paths[st],
    );
  },
);

const breadcrumbs = computed(() => {
  const clean = s.path.replace(/^\/+|\/+$/g, "");
  const parts = clean ? clean.split("/") : [];
  const crumbs: { label: string; path: string }[] = [
    { label: storageLabel(s.storage), path: "" },
  ];
  let acc = "";
  for (const part of parts) {
    acc = acc ? `${acc}/${part}` : part;
    crumbs.push({ label: part, path: acc });
  }
  return crumbs;
});

const rows = computed(() => {
  const list =
    props.purpose === "source"
      ? [
          {
            name: t("folder.currentDir", {
              name: s.path.split("/").at(-1) || t("storage.root"),
            }),
            path: s.path,
            kind: "directory" as const,
            size: null,
            supported: true,
          },
          ...s.entries,
        ]
      : s.entries.filter((e) => e.kind === "directory");
  const q = search.value.toLocaleLowerCase();
  return list.filter(
    (e) =>
      (kind.value === "all" || e.kind === kind.value) &&
      `${e.name} ${e.path}`.toLocaleLowerCase().includes(q),
  );
});

const selected = (p: string) =>
  draft.value.some((x) => x.storage === s.storage && x.path === p);
const toggle = (e: Entry) => {
  draft.value = selected(e.path)
    ? draft.value.filter((x) => !(x.storage === s.storage && x.path === e.path))
    : [...draft.value, { storage: s.storage, path: e.path }];
};
const nav = (st: Storage, p: string) => {
  search.value = "";
  newFolder.value = false;
  s.createError = "";
  void load(st, p);
};
function confirm() {
  if (s.loading || s.error) return;
  if (props.purpose === "source")
    emit(
      "select",
      draft.value.map((x) => ({ ...x })),
    );
  else emit("save", { storage: s.storage, path: s.path });
  emit("update:open", false);
}
async function create() {
  if (s.creating || s.loading) return;
  const trimmed = name.value.trim();
  if (
    !trimmed ||
    /[\\/]/.test(name.value) ||
    trimmed.startsWith(".") ||
    [".", ".."].includes(trimmed)
  )
    return void (s.createError = t("folder.invalidName"));
  const path = s.path ? `${s.path}/${trimmed}` : trimmed;
  s.creating = true;
  s.createError = "";
  try {
    await api("/api/documents/directories", json({ storage: s.storage, path }));
    await load(s.storage, path);
    newFolder.value = false;
    name.value = "";
  } catch (e) {
    s.createError = errorText(e);
  } finally {
    s.creating = false;
  }
}
</script>
<template>
  <AppDialog
    id="folder-dialog"
    :open="open"
    :title="
      purpose === 'source' ? t('folder.titleSource') : t('folder.titleSave')
    "
    :busy="s.creating"
    @update:open="$emit('update:open', $event)"
  >
    <div
      id="folder-storage"
      class="filter-bar"
      role="group"
      :aria-label="t('folder.storageLabel')"
    >
      <button
        v-for="key in storageKeys"
        :key="key"
        type="button"
        :data-folder-storage="key"
        :aria-pressed="s.storage === key"
        :disabled="s.creating"
        @click="nav(key, s.paths[key])"
      >
        {{ storageLabel(key) }}
      </button>
    </div>

    <div class="folder-nav">
      <button
        id="folder-up"
        type="button"
        class="icon-btn"
        :aria-label="t('folder.up')"
        :disabled="s.loading || s.creating || s.parent == null"
        @click="nav(s.storage, s.parent || '')"
      >
        <AppIcon name="arrow-up" :size="16" />
      </button>

      <nav
        id="folder-current-path"
        class="breadcrumbs"
        :aria-label="t('folder.storageLabel')"
      >
        <template v-if="s.loading">
          <span class="muted">{{ t("folder.loading") }}</span>
        </template>
        <template v-else>
          <template v-for="(crumb, idx) in breadcrumbs" :key="crumb.path">
            <span v-if="idx > 0" class="crumb-sep" aria-hidden="true">
              <AppIcon name="chevron-right" :size="14" />
            </span>
            <button
              type="button"
              class="crumb-btn"
              :disabled="s.creating || idx === breadcrumbs.length - 1"
              @click="nav(s.storage, crumb.path)"
            >
              {{ crumb.label }}
            </button>
          </template>
        </template>
      </nav>

      <button
        v-if="purpose === 'save'"
        id="show-new-folder"
        type="button"
        class="btn-sm"
        :disabled="s.loading || s.creating || !!s.error"
        @click="newFolder = true"
      >
        <AppIcon name="folder-plus" :size="15" />
        {{ t("folder.newFolder") }}
      </button>
    </div>

    <div class="folder-filters">
      <div class="search-field">
        <AppIcon name="search" :size="15" class="search-icon" />
        <input
          id="folder-search-input"
          v-model="search"
          type="search"
          :placeholder="t('folder.searchPlaceholder')"
          :aria-label="t('folder.searchLabel')"
        />
        <button
          v-if="search"
          type="button"
          class="ghost icon-btn search-clear"
          :aria-label="t('jobs.clearSearch')"
          @click="search = ''"
        >
          <AppIcon name="close" :size="14" />
        </button>
      </div>
      <div
        v-if="purpose === 'source'"
        class="folder-kind-bar"
        role="group"
        :aria-label="t('folder.kindLabel')"
      >
        <button
          v-for="[v, l] in kindOpts"
          :key="v"
          type="button"
          :aria-pressed="kind === v"
          @click="kind = v"
        >
          {{ l }}
        </button>
      </div>
    </div>

    <form
      v-if="newFolder"
      id="new-folder-form"
      class="row"
      @submit.prevent="create"
    >
      <input
        id="new-folder-name"
        v-model="name"
        :aria-label="t('folder.folderNameLabel')"
        :placeholder="t('folder.folderNamePlaceholder')"
        maxlength="80"
        required
        :disabled="s.creating"
      />
      <button type="submit" class="primary" :disabled="s.creating">
        {{ t("folder.create") }}
      </button>
      <button
        type="button"
        :disabled="s.creating"
        @click="
          newFolder = false;
          s.createError = '';
        "
      >
        {{ t("folder.cancel") }}
      </button>
    </form>

    <div v-if="s.createError" class="notice error" role="alert">
      <AppIcon name="alert" :size="16" />
      <span>{{ s.createError }}</span>
    </div>

    <div v-if="s.error" class="notice error" role="alert">
      <AppIcon name="alert" :size="16" />
      <span>{{ s.error }}</span>
      <button type="button" class="btn-sm" @click="load(s.storage, s.path)">
        {{ t("folder.retry") }}
      </button>
    </div>

    <div
      v-if="s.loading"
      class="skeleton-list"
      role="status"
      :aria-label="t('folder.loading')"
    >
      <div v-for="i in 4" :key="i" class="skeleton" style="height: 36px" />
    </div>

    <ul
      v-else-if="!s.error && rows.length"
      id="folder-list"
      class="folder-list"
      :aria-label="t('folder.listLabel')"
    >
      <li
        v-for="e in rows"
        :key="`${s.storage}:${e.path}`"
        class="folder-row row"
        :class="{
          selected: props.purpose === 'source' && selected(e.path),
          unsupported: e.kind === 'file' && !e.supported,
        }"
      >
        <button
          v-if="purpose === 'source'"
          type="button"
          class="folder-checkbox"
          :data-entry-select="e.path"
          :aria-label="
            selected(e.path)
              ? t('folder.deselectAria', { name: e.name })
              : t('folder.selectAria', { name: e.name })
          "
          :aria-pressed="selected(e.path)"
          :disabled="(e.kind === 'file' && !e.supported) || s.creating"
          @click="toggle(e)"
        >
          <span class="folder-checkbox-box" aria-hidden="true">
            <AppIcon v-if="selected(e.path)" name="check" :size="13" />
          </span>
        </button>

        <span
          v-if="e.kind === 'directory'"
          class="folder-icon"
          aria-hidden="true"
        >
          <AppIcon name="folder" :size="18" />
        </span>
        <FormatBadge v-else :filename="e.name" />

        <button
          type="button"
          class="folder-row-main plain"
          :disabled="(e.kind === 'file' && !e.supported) || s.creating"
          @click="
            e.kind === 'directory' && e.path !== s.path
              ? nav(s.storage, e.path)
              : toggle(e)
          "
        >
          <strong>{{ e.name }}</strong>
          <span class="muted tabular">{{
            e.kind === "directory"
              ? e.path === s.path
                ? t("folder.selectWholeDir")
                : t("folder.openDir")
              : e.supported
                ? bytes(e.size)
                : t("folder.unsupported")
          }}</span>
        </button>
      </li>
    </ul>

    <div v-if="!s.loading && !s.error && !rows.length" class="empty-state card">
      <div class="empty-icon"><AppIcon name="folder" :size="22" /></div>
      <strong>{{ t("folder.emptyTitle") }}</strong>
      <p class="muted">{{ t("folder.emptyDesc") }}</p>
    </div>

    <template #footer>
      <div v-if="purpose === 'source'" class="row" style="margin-right: auto">
        <span class="tabular">{{
          t("create.selectedItems", { count: draft.length })
        }}</span>
        <button
          v-if="draft.length"
          type="button"
          class="ghost btn-sm"
          @click="draft = []"
        >
          {{ t("folder.clear") }}
        </button>
      </div>
      <button
        id="cancel-folder-dialog"
        type="button"
        :disabled="s.creating"
        @click="$emit('update:open', false)"
      >
        {{ t("folder.cancel") }}
      </button>
      <button
        id="select-current-folder"
        type="button"
        class="primary"
        :disabled="
          s.loading ||
          s.creating ||
          !!s.error ||
          (purpose === 'source' && !draft.length)
        "
        @click="confirm"
      >
        {{
          purpose === "source"
            ? t("folder.confirmSource")
            : t("folder.confirmSave")
        }}
      </button>
    </template>
  </AppDialog>
</template>
