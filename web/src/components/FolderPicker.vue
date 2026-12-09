<script setup lang="ts">
import { reactive, ref, computed, watch } from "vue";
import type { Source, Storage, Entry, Listing } from "../lib/types";
import { api, json, isCancelled } from "../lib/api";
import { storageNames, pathLabel, bytes, errorText } from "../lib/format";
import AppDialog from "./ui/AppDialog.vue";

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
const kindOpts = [
  ["all", "全部"],
  ["directory", "目录"],
  ["file", "文件"],
] as const;

const s = reactive({
  storage: "documents" as Storage,
  path: "",
  parent: null as string | null,
  entries: [] as Entry[],
  loading: false,
  creating: false,
  error: "",
  paths: { documents: "", remote_fs: "" } as Record<Storage, string>,
});
const search = ref("");
const kind = ref("all");
const draft = ref<Source[]>([]);
const newFolder = ref(false);
const name = ref("");
let ctrl: AbortController | null = null;

async function load(storage: Storage, path: string) {
  ctrl?.abort();
  const cur = (ctrl = new AbortController());
  Object.assign(s, { storage, path, error: "", loading: true });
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
    draft.value = props.selections.map((x) => ({ ...x }));
    search.value = name.value = "";
    kind.value = "all";
    newFolder.value = false;
    const st =
      props.purpose === "save" && props.save ? props.save.storage : s.storage;
    void load(
      st,
      props.purpose === "save" && props.save ? props.save.path : s.paths[st],
    );
  },
);

const rows = computed(() => {
  const list =
    props.purpose === "source"
      ? [
          {
            name: `当前目录 · ${s.path.split("/").at(-1) || "根目录"}`,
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
  const t = name.value.trim();
  if (!t || /[\\/]/.test(name.value) || [".", ".."].includes(t))
    return void (s.error = "请输入有效的文件夹名称");
  const path = s.path ? `${s.path}/${t}` : t;
  s.creating = true;
  s.error = "";
  try {
    await api("/api/documents/directories", json({ storage: s.storage, path }));
    await load(s.storage, path);
    newFolder.value = false;
    name.value = "";
  } catch (e) {
    s.error = errorText(e);
  } finally {
    s.creating = false;
  }
}
</script>
<template>
  <AppDialog
    id="folder-dialog"
    :open="open"
    :title="purpose === 'source' ? '选择文件或目录' : '选择保存目录'"
    :busy="s.creating"
    @update:open="$emit('update:open', $event)"
  >
    <div
      id="folder-storage"
      class="filter-bar"
      role="group"
      aria-label="存储位置"
    >
      <button
        v-for="(label, key) in storageNames"
        :key="key"
        :data-folder-storage="key"
        :aria-pressed="s.storage === key"
        :disabled="s.creating"
        @click="nav(key, s.paths[key])"
      >
        {{ label }}
      </button>
    </div>
    <div class="row">
      <button
        id="folder-up"
        aria-label="上一级"
        :disabled="s.loading || s.creating || s.parent == null"
        @click="nav(s.storage, s.parent || '')"
      >
        ↑
      </button>
      <strong
        id="folder-current-path"
        style="flex: 1; min-width: 0; overflow-wrap: anywhere"
        >{{ s.loading ? "正在读取…" : pathLabel(s.storage, s.path) }}</strong
      >
      <button
        v-if="purpose === 'save'"
        id="show-new-folder"
        :disabled="s.loading || s.creating || !!s.error"
        @click="newFolder = true"
      >
        新建文件夹
      </button>
    </div>
    <div class="folder-filters row">
      <input
        id="folder-search-input"
        v-model="search"
        type="search"
        placeholder="过滤当前目录"
        aria-label="过滤当前目录"
      />
      <div class="filter-bar" role="group" aria-label="内容类型">
        <button
          v-for="[v, l] in kindOpts"
          :key="v"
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
        aria-label="文件夹名称"
        maxlength="80"
        required
        :disabled="s.creating"
      />
      <button type="submit" class="primary" :disabled="s.creating">创建</button>
      <button type="button" :disabled="s.creating" @click="newFolder = false">
        取消
      </button>
    </form>
    <div v-if="s.error" class="notice error" role="alert">
      <span>{{ s.error }}</span
      ><button @click="load(s.storage, s.paths[s.storage])">重试</button>
    </div>
    <p v-if="s.loading" role="status">正在读取…</p>
    <ul
      v-else-if="!s.error"
      id="folder-list"
      class="folder-list"
      aria-label="文件与目录"
    >
      <li
        v-for="e in rows"
        :key="`${s.storage}:${e.path}`"
        class="folder-row row"
        :class="{ selected: selected(e.path) }"
      >
        <button
          v-if="purpose === 'source'"
          class="folder-checkbox"
          :data-entry-select="e.path"
          :aria-label="`${selected(e.path) ? '取消选择' : '选择'} ${e.name}`"
          :aria-pressed="selected(e.path)"
          :disabled="e.kind === 'file' && !e.supported"
          @click="toggle(e)"
        >
          {{ selected(e.path) ? "✓" : "" }}
        </button>
        <span aria-hidden="true">{{ e.kind === "directory" ? "▰" : "▤" }}</span>
        <button
          class="folder-row-main plain"
          :disabled="e.kind === 'file' && !e.supported"
          @click="
            e.kind === 'directory' && e.path !== s.path
              ? nav(s.storage, e.path)
              : toggle(e)
          "
        >
          <strong>{{ e.name }}</strong>
          <span class="muted">{{
            e.kind === "directory"
              ? e.path === s.path
                ? "选择整个目录"
                : "打开目录"
              : e.supported
                ? bytes(e.size)
                : "不支持"
          }}</span>
        </button>
      </li>
    </ul>
    <div v-if="!s.loading && !s.error && !rows.length" class="empty-state card">
      <strong>没有匹配项</strong>
      <p class="muted">尝试其他目录或清除筛选条件。</p>
    </div>
    <template #footer>
      <div v-if="purpose === 'source'" class="row" style="margin-right: auto">
        <span>已选 {{ draft.length }} 项</span
        ><button class="ghost" @click="draft = []">清空</button>
      </div>
      <button
        id="cancel-folder-dialog"
        :disabled="s.creating"
        @click="$emit('update:open', false)"
      >
        取消
      </button>
      <button
        id="select-current-folder"
        class="primary"
        :disabled="
          s.loading ||
          s.creating ||
          !!s.error ||
          (purpose === 'source' && !draft.length)
        "
        @click="confirm"
      >
        {{ purpose === "source" ? "确认选择" : "保存到此目录" }}
      </button>
    </template>
  </AppDialog>
</template>
