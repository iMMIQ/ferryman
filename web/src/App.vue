<script setup lang="ts">
import { ref, nextTick, computed, watch, onMounted, onUnmounted } from "vue";
import { useJobs } from "./composables/useJobs";
import { useModels } from "./composables/useModels";
import { useTheme } from "./composables/useTheme";
import { useI18n } from "./composables/useI18n";
import { isModelAvailable, phase } from "./lib/format";
import JobsPanel from "./components/JobsPanel.vue";
import SubmissionPanel from "./components/SubmissionPanel.vue";
import ModelsPanel from "./components/ModelsPanel.vue";
import AppIcon from "./components/ui/AppIcon.vue";
import BrandLogo from "./components/ui/BrandLogo.vue";
import ToastStack from "./components/ui/ToastStack.vue";

type Workspace = "create" | "jobs" | "models";

const jobs = useJobs();
const models = useModels();
const { theme, cycleTheme } = useTheme();
const { locale, locales, setLocale, t } = useI18n();

function readHash(): Workspace {
  const h = window.location.hash.replace(/^#/, "");
  return h === "jobs" || h === "models" ? h : "create";
}

const workspace = ref<Workspace>(
  typeof window !== "undefined" ? readHash() : "create",
);
const submission = ref<InstanceType<typeof SubmissionPanel>>();
const heading = ref<HTMLElement>();
const submitted = ref("");
const createdIds = ref<string[]>([]);
const globalDragging = ref(false);
let dragDepth = 0;

const connection = computed(() =>
  !models.loaded.value
    ? t("status.connecting")
    : !models.connected.value
      ? t("status.offline")
      : t("status.modelsReady", {
          count: models.models.value.filter((m) => isModelAvailable(m)).length,
        }),
);

const pageTitle = computed(() =>
  workspace.value === "create"
    ? t("create.title")
    : workspace.value === "jobs"
      ? t("jobs.title")
      : t("models.title"),
);

const pageSubtitle = computed(() =>
  workspace.value === "create"
    ? t("create.subtitle")
    : workspace.value === "jobs"
      ? t("jobs.subtitle")
      : t("models.subtitle"),
);

const themeIcon = computed(() =>
  theme.value === "light" ? "sun" : theme.value === "dark" ? "moon" : "monitor",
);

const themeLabel = computed(() => t(`theme.${theme.value}`));

function cycleLocale() {
  const idx = locales.findIndex((l) => l.value === locale.value);
  setLocale(locales[(idx + 1) % locales.length]!.value);
}

async function navigate(view: Workspace, syncHash = true) {
  workspace.value = view;
  if (syncHash && typeof window !== "undefined") {
    const nextHash = `#${view}`;
    if (window.location.hash !== nextHash) {
      history.replaceState(null, "", nextHash);
    }
  }
  await nextTick();
  heading.value?.focus({ preventScroll: true });
  window.scrollTo({ top: 0, behavior: "instant" });
}

async function completed(ids: string[], message: string) {
  await jobs.first();
  submitted.value = message;
  createdIds.value = ids;
  await navigate("jobs");
}

async function create() {
  await navigate("create");
  submission.value?.chooseFile();
}

const setInert = (v: boolean) => (el: Element) => {
  (el as HTMLElement).inert = v;
};

// Dynamic document title reflecting active job progress
let hadActiveIds: string[] = [];
let titleDone = false;
watch(
  () => [jobs.state.activeJobs, locale.value] as const,
  ([active]) => {
    if (active.length > 0) {
      hadActiveIds = [
        ...new Set([...hadActiveIds, ...active.map((j) => j.id)]),
      ];
      titleDone = false;
      const running = active.find((j) => j.total > 0);
      if (running) {
        const pct = Math.min(
          100,
          Math.round((running.translated / running.total) * 100),
        );
        document.title = `(${pct}%) Ferryman`;
      } else {
        document.title = `(${active.length}) Ferryman`;
      }
    } else if (hadActiveIds.length > 0 && document.hidden) {
      const anySucceeded = hadActiveIds.some((id) => {
        const j = jobs.state.byId[id];
        if (!j) return false;
        const p = phase(j);
        return p === "completed" || p === "partial";
      });
      hadActiveIds = [];
      titleDone = anySucceeded;
      document.title = anySucceeded ? t("jobs.titleDone") : "Ferryman";
    } else if (titleDone && document.hidden) {
      document.title = t("jobs.titleDone");
    } else {
      hadActiveIds = [];
      titleDone = false;
      document.title = "Ferryman";
    }
  },
  { deep: true },
);

function focusHeading() {
  heading.value?.focus({ preventScroll: true });
}

function onHashChange() {
  const h = window.location.hash.replace(/^#/, "");
  if (h !== "" && h !== "create" && h !== "jobs" && h !== "models") return;
  const next = readHash();
  if (next !== workspace.value) void navigate(next, false);
}

function onVisibilityChange() {
  if (!document.hidden && !jobs.state.active) {
    titleDone = false;
    document.title = "Ferryman";
  }
}

function hasFiles(e: DragEvent) {
  return !!e.dataTransfer?.types?.includes("Files");
}

function onWindowDragEnter(e: DragEvent) {
  if (!hasFiles(e)) return;
  if (document.querySelector("dialog[open]")) return;
  dragDepth++;
  globalDragging.value = true;
}

function onWindowDragOver(e: DragEvent) {
  if (!hasFiles(e)) return;
  if (document.querySelector("dialog[open]")) return;
  e.preventDefault();
}

function onWindowDragLeave(e: DragEvent) {
  if (!globalDragging.value) return;
  dragDepth = Math.max(0, dragDepth - 1);
  if (dragDepth === 0 || !e.relatedTarget) {
    dragDepth = 0;
    globalDragging.value = false;
  }
}

async function onWindowDrop(e: DragEvent) {
  if (!globalDragging.value) return;
  e.preventDefault();
  dragDepth = 0;
  globalDragging.value = false;
  const files = [...(e.dataTransfer?.files || [])];
  if (!files.length) return;
  if (workspace.value !== "create") await navigate("create");
  submission.value?.addDroppedFiles(files);
}

onMounted(() => {
  window.addEventListener("hashchange", onHashChange);
  document.addEventListener("visibilitychange", onVisibilityChange);
  window.addEventListener("dragenter", onWindowDragEnter);
  window.addEventListener("dragover", onWindowDragOver);
  window.addEventListener("dragleave", onWindowDragLeave);
  window.addEventListener("drop", onWindowDrop);
});

onUnmounted(() => {
  window.removeEventListener("hashchange", onHashChange);
  document.removeEventListener("visibilitychange", onVisibilityChange);
  window.removeEventListener("dragenter", onWindowDragEnter);
  window.removeEventListener("dragover", onWindowDragOver);
  window.removeEventListener("dragleave", onWindowDragLeave);
  window.removeEventListener("drop", onWindowDrop);
});
</script>
<template>
  <div class="app" :data-workspace="workspace">
    <a
      class="skip-link"
      href="#workspace-title"
      @click.prevent="focusHeading"
      >{{ t("app.skip") }}</a
    >
    <aside class="app-sidebar">
      <div class="brand-block row">
        <BrandLogo :size="36" />
        <div class="brand-text">
          <strong>Ferryman</strong>
          <span class="brand-tag">{{ t("app.brandTag") }}</span>
        </div>
      </div>

      <nav class="workspace-tabs" :aria-label="t('app.navLabel')">
        <button
          data-workspace="create"
          :aria-pressed="workspace === 'create'"
          @click="navigate('create')"
        >
          <AppIcon name="plus" /><span>{{ t("nav.create") }}</span>
        </button>
        <button
          data-workspace="jobs"
          :aria-pressed="workspace === 'jobs'"
          @click="navigate('jobs')"
        >
          <AppIcon name="tasks" /><span>{{ t("nav.jobs") }}</span>
          <span
            v-if="jobs.state.active"
            id="active-job-count"
            class="nav-count"
            :aria-label="t('nav.activeCount', { count: jobs.state.active })"
            >{{ jobs.state.active }}</span
          >
        </button>
        <hr class="nav-divider" aria-hidden="true" />
        <button
          id="models-open"
          data-workspace="models"
          :aria-pressed="workspace === 'models'"
          @click="navigate('models')"
        >
          <AppIcon name="model" /><span>{{ t("nav.models") }}</span>
        </button>
      </nav>

      <div class="sidebar-footer">
        <div class="sidebar-controls">
          <div
            class="locale-switcher"
            role="group"
            :aria-label="t('lang.switch')"
          >
            <button
              v-for="l in locales"
              :key="l.value"
              type="button"
              :data-locale="l.value"
              :aria-pressed="locale === l.value"
              :title="l.label"
              @click="setLocale(l.value)"
            >
              {{ l.short }}
            </button>
          </div>
          <button
            id="theme-toggle"
            type="button"
            class="ghost icon-btn"
            :aria-label="t('theme.switch', { current: themeLabel })"
            :title="themeLabel"
            @click="cycleTheme"
          >
            <AppIcon :name="themeIcon" :size="17" />
          </button>
        </div>

        <div class="sidebar-connection">
          <span
            class="status-dot"
            :class="
              !models.loaded.value
                ? ''
                : models.connected.value
                  ? 'ready'
                  : 'err'
            "
          ></span>
          <span id="runtime-label" class="tabular">{{ connection }}</span>
          <span
            v-if="models.connected.value"
            class="sse-pill"
            :class="{ polling: jobs.state.sseState !== 'live' }"
          >
            {{
              jobs.state.sseState === "live"
                ? t("status.sseLive")
                : t("status.ssePolling")
            }}
          </span>
        </div>
      </div>
    </aside>

    <div class="app-main">
      <div class="mobile-brand">
        <BrandLogo :size="30" />
        <strong>Ferryman</strong>
        <div class="mobile-actions">
          <span class="connection-chip tabular">
            <span
              class="status-dot"
              :class="
                !models.loaded.value
                  ? ''
                  : models.connected.value
                    ? 'ready'
                    : 'err'
              "
            ></span>
            {{ connection }}
          </span>
          <button
            type="button"
            class="ghost icon-btn"
            :aria-label="t('lang.switch')"
            @click="cycleLocale"
          >
            <AppIcon name="globe" :size="17" />
          </button>
          <button
            type="button"
            class="ghost icon-btn"
            :aria-label="t('theme.switch', { current: themeLabel })"
            @click="cycleTheme"
          >
            <AppIcon :name="themeIcon" :size="17" />
          </button>
        </div>
      </div>

      <header class="page-heading">
        <h1 id="workspace-title" ref="heading" tabindex="-1">
          {{ pageTitle }}
        </h1>
        <p class="page-subtitle">{{ pageSubtitle }}</p>
      </header>

      <main class="workspace">
        <Transition
          name="workspace"
          @before-enter="setInert(false)"
          @before-leave="setInert(true)"
          @leave-cancelled="setInert(false)"
        >
          <SubmissionPanel
            v-show="workspace === 'create'"
            ref="submission"
            :models="models"
            :completed="completed"
            @manage-models="navigate('models')"
          />
        </Transition>
        <Transition
          name="workspace"
          @before-enter="setInert(false)"
          @before-leave="setInert(true)"
          @leave-cancelled="setInert(false)"
        >
          <div v-show="workspace === 'jobs'" class="jobs-workspace">
            <p
              v-if="submitted && workspace === 'jobs'"
              class="submission-success"
              role="status"
            >
              <AppIcon name="check" :size="16" />
              <span>{{ submitted }}</span>
              <button
                type="button"
                class="ghost icon-btn btn-sm"
                style="margin-left: auto"
                :aria-label="t('common.close')"
                @click="submitted = ''"
              >
                <AppIcon name="close" :size="14" />
              </button>
            </p>
            <JobsPanel
              :store="jobs"
              :created-ids="createdIds"
              @create="create"
            />
          </div>
        </Transition>
        <Transition
          name="workspace"
          @before-enter="setInert(false)"
          @before-leave="setInert(true)"
          @leave-cancelled="setInert(false)"
        >
          <ModelsPanel v-show="workspace === 'models'" :store="models" />
        </Transition>
      </main>
    </div>

    <div v-if="globalDragging" class="global-drop-overlay" aria-hidden="true">
      <div class="global-drop-card">
        <AppIcon name="upload" :size="34" />
        <strong>{{ t("drop.globalTitle") }}</strong>
        <span class="muted">{{ t("drop.globalHint") }}</span>
      </div>
    </div>

    <ToastStack />
  </div>
</template>
