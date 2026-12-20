<script setup lang="ts">
import { reactive, ref, nextTick } from "vue";
import type { ModelsStore } from "../composables/useModels";
import type { ModelInfo } from "../lib/generated/ModelInfo";
import type { PromptAdapter } from "../lib/generated/PromptAdapter";
import { errorText, isModelAvailable } from "../lib/format";
import { t } from "../composables/useI18n";
import { useToast } from "../composables/useToast";
import AppDialog from "./ui/AppDialog.vue";
import AppIcon from "./ui/AppIcon.vue";

const props = defineProps<{ store: ModelsStore }>();
const toast = useToast();

const editing = ref(false);
const busy = ref(false);
const probing = ref(false);
const error = ref("");
const probeMessage = ref("");
const aliases = ref<string[]>([]);
const form = ref<HTMLFormElement>();

interface ProviderPreset {
  label: string;
  name: string;
  base_url: string;
  adapter: PromptAdapter;
  context_length: number;
  max_output_tokens: number;
  concurrency: number;
}

const presets: ProviderPreset[] = [
  {
    label: "OpenAI",
    name: "OpenAI",
    base_url: "https://api.openai.com/v1",
    adapter: "generic",
    context_length: 128000,
    max_output_tokens: 4096,
    concurrency: 4,
  },
  {
    label: "DeepSeek",
    name: "DeepSeek",
    base_url: "https://api.deepseek.com/v1",
    adapter: "generic",
    context_length: 64000,
    max_output_tokens: 4096,
    concurrency: 4,
  },
  {
    label: "OpenRouter",
    name: "OpenRouter",
    base_url: "https://openrouter.ai/api/v1",
    adapter: "generic",
    context_length: 64000,
    max_output_tokens: 4096,
    concurrency: 4,
  },
  {
    label: "SiliconFlow",
    name: "SiliconFlow",
    base_url: "https://api.siliconflow.cn/v1",
    adapter: "generic",
    context_length: 32768,
    max_output_tokens: 4096,
    concurrency: 4,
  },
];

const emptyDraft = () => ({
  id: null as string | null,
  name: "",
  base_url: "",
  model_id: "",
  api_key: "",
  adapter: "generic" as PromptAdapter,
  context_length: 8192,
  max_output_tokens: 4096,
  concurrency: 4,
});
const draft = reactive(emptyDraft());
const nameTouched = ref(false);

function applyPreset(p: ProviderPreset) {
  draft.base_url = p.base_url;
  draft.adapter = p.adapter;
  draft.context_length = p.context_length;
  draft.max_output_tokens = p.max_output_tokens;
  draft.concurrency = p.concurrency;
  if (!nameTouched.value) {
    draft.name = draft.model_id ? `${p.name} · ${draft.model_id}` : p.name;
  }
  aliases.value = [];
  probeMessage.value = "";
}

function selectModelId(id: string) {
  draft.model_id = id;
  if (!nameTouched.value && !draft.name.trim()) {
    draft.name = id;
  }
}

const modelRows = (m: ModelInfo): [string, string | number][] => [
  [
    t("models.fieldSource"),
    m.source === "custom"
      ? t("models.sourceCustom")
      : t("models.sourceDiscovered"),
  ],
  [t("models.fieldModelId"), m.target.model_id],
  [t("models.fieldBaseUrl"), m.target.base_url],
  [
    t("models.fieldAdapter"),
    m.target.adapter === "index_translate"
      ? t("models.adapterIndex")
      : t("models.adapterGeneric"),
  ],
  [t("models.fieldContext"), `${m.target.context_length} tokens`],
  [t("models.fieldOutput"), `${m.target.max_output_tokens} tokens`],
  [
    m.source === "discovered"
      ? t("models.fieldServerConcurrency")
      : t("models.fieldCustomConcurrency"),
    m.source === "discovered"
      ? (m.server_max_active ?? t("models.unknown"))
      : m.target.concurrency,
  ],
  ...(m.devices.length
    ? ([[t("models.fieldDevices"), m.devices.join("、")]] as [string, string][])
    : []),
];

async function edit(model?: ModelInfo) {
  Object.assign(draft, model ? { ...model.target, api_key: "" } : emptyDraft());
  nameTouched.value = !!model;
  aliases.value = [];
  probeMessage.value = "";
  error.value = "";
  editing.value = true;
  await nextTick();
  await nextTick();
  if (!editing.value) return;
  form.value
    ?.querySelector<HTMLInputElement>(
      model ? 'input[name="api_name"]' : 'input[name="api_base_url"]',
    )
    ?.focus();
}

function finishEdit() {
  editing.value = false;
  error.value = "";
  probeMessage.value = "";
}

async function runBusy(fn: () => Promise<void>) {
  busy.value = true;
  error.value = "";
  try {
    await fn();
  } catch (e) {
    error.value = errorText(e);
  } finally {
    busy.value = false;
  }
}

async function onDiscover() {
  await props.store.discover();
  if (!props.store.state.error) {
    toast.info(t("models.toastDiscovered"));
  }
}

const readModels = () =>
  runBusy(async () => {
    probing.value = true;
    probeMessage.value = "";
    try {
      const res = await props.store.probe({
        base_url: draft.base_url,
        api_key: draft.api_key || null,
        id: draft.id,
      });
      aliases.value = res.models;
      if (!draft.model_id && aliases.value.length) {
        selectModelId(aliases.value[0]!);
      }
      if (res.context_length) {
        draft.context_length = res.context_length;
        draft.max_output_tokens = Math.min(
          8192,
          Math.floor(res.context_length / 2),
        );
      }
      probeMessage.value = aliases.value.length
        ? t("models.probeSuccess", { count: aliases.value.length })
        : t("models.probeEmpty");
    } finally {
      probing.value = false;
    }
  });

const save = () =>
  runBusy(async () => {
    const resolvedName = draft.name.trim() || draft.model_id.trim();
    await props.store.save({
      ...draft,
      name: resolvedName,
      api_key: draft.api_key || null,
    });
    busy.value = false;
    finishEdit();
    toast.success(t("models.toastSaved"));
  });

const remove = async (id: string) => {
  busy.value = true;
  try {
    await props.store.remove(id);
    toast.info(t("models.toastRemoved"));
  } catch (e) {
    toast.error(errorText(e));
  } finally {
    busy.value = false;
  }
};

const revealInvalid = (e: Event) => {
  const d = (e.target as HTMLElement).closest("details");
  if (d) d.open = true;
};
</script>
<template>
  <section
    id="models-workspace"
    class="models-section stack"
    :aria-label="t('models.title')"
  >
    <div class="models-toolbar">
      <span class="muted tabular">{{
        !store.loaded.value
          ? t("status.connecting")
          : !store.connected.value
            ? t("status.offline")
            : t("status.modelsReady", {
                count: store.models.value.filter((m) => isModelAvailable(m))
                  .length,
              })
      }}</span>
      <div class="row wrap">
        <button
          v-if="store.discoveryEnabled.value"
          id="discover-models"
          type="button"
          :disabled="store.state.pending || busy"
          @click="onDiscover"
        >
          <AppIcon
            name="refresh"
            :size="16"
            :class="{ spin: store.state.pending }"
          />
          {{
            store.state.pending ? t("models.discovering") : t("models.discover")
          }}
        </button>
        <button
          id="add-custom-model"
          type="button"
          class="primary"
          :disabled="busy"
          @click="edit()"
        >
          <AppIcon name="plus" :size="16" />
          {{ t("models.addCustom") }}
        </button>
      </div>
    </div>

    <div
      v-if="store.state.error || store.error.value"
      class="notice error"
      role="alert"
    >
      <AppIcon name="alert" :size="16" />
      <span>{{ store.state.error || store.error.value }}</span>
      <button
        v-if="!store.connected.value"
        type="button"
        class="btn-sm"
        @click="store.reload()"
      >
        {{ t("models.retry") }}
      </button>
    </div>
    <div v-if="store.state.partial" class="notice warn" role="status">
      <AppIcon name="info" :size="16" />
      <span>{{ t("models.partialNotice") }}</span>
    </div>
    <ul v-if="store.state.warnings.length" class="muted">
      <li v-for="w in store.state.warnings" :key="w">{{ w }}</li>
    </ul>

    <TransitionGroup
      v-if="store.models.value.length"
      tag="ul"
      name="list"
      class="models-grid"
      :aria-label="t('models.listLabel')"
      @before-leave="(el) => el.setAttribute('inert', '')"
    >
      <li v-for="m in store.models.value" :key="m.target.id" class="model-card">
        <div class="model-card-header">
          <div class="model-card-title">
            <strong>{{ m.target.name }}</strong>
            <span class="mono muted">{{ m.target.model_id }}</span>
          </div>
          <span
            class="model-connection-state"
            :class="{ unavailable: !isModelAvailable(m) }"
            >{{
              isModelAvailable(m)
                ? t("models.available")
                : t("models.unavailable")
            }}</span
          >
        </div>

        <div class="model-tags">
          <span class="spec-pill" :class="`source-${m.source}`">
            {{
              m.source === "custom"
                ? t("models.sourceCustom")
                : t("models.sourceDiscovered")
            }}
          </span>
          <span class="spec-pill">
            {{
              m.target.adapter === "index_translate"
                ? t("models.adapterIndex")
                : t("models.adapterGeneric")
            }}
          </span>
          <span class="spec-pill">
            ctx
            {{
              Math.round(m.target.context_length / 1024) >= 1
                ? `${Math.round(m.target.context_length / 1024)}K`
                : m.target.context_length
            }}
          </span>
          <span
            v-if="
              m.source === 'discovered'
                ? m.server_max_active != null
                : m.target.concurrency > 0
            "
            class="spec-pill"
          >
            ×{{
              m.source === "discovered"
                ? m.server_max_active
                : m.target.concurrency
            }}
          </span>
          <span v-for="dev in m.devices" :key="dev" class="spec-pill">
            {{ dev }}
          </span>
        </div>

        <details class="model-details muted">
          <summary>
            <AppIcon name="chevron-down" :size="14" class="settings-chevron" />
            <span>{{ t("models.details") }}</span>
          </summary>
          <dl class="detail-fields">
            <template v-for="[k, v] in modelRows(m)" :key="k">
              <dt>{{ k }}</dt>
              <dd
                :class="{
                  mono:
                    k === t('models.fieldBaseUrl') ||
                    k === t('models.fieldModelId'),
                }"
              >
                {{ v }}
              </dd>
            </template>
          </dl>
        </details>

        <div v-if="m.source === 'custom'" class="model-card-actions">
          <button
            type="button"
            class="btn-sm"
            :disabled="busy"
            :aria-label="t('models.editAria', { name: m.target.name })"
            @click="edit(m)"
          >
            <AppIcon name="edit" :size="14" />
            {{ t("models.edit") }}
          </button>
          <button
            type="button"
            class="danger btn-sm"
            :disabled="busy"
            :aria-label="t('models.removeAria', { name: m.target.name })"
            @click="remove(m.target.id)"
          >
            <AppIcon name="trash" :size="14" />
            {{ t("models.remove") }}
          </button>
        </div>
      </li>
    </TransitionGroup>

    <div
      v-else-if="store.loaded.value && store.connected.value"
      class="empty-state card"
    >
      <div class="empty-icon"><AppIcon name="model" :size="24" /></div>
      <strong>{{ t("models.emptyTitle") }}</strong>
      <p class="muted">{{ t("models.emptyDesc") }}</p>
      <button type="button" class="primary" @click="edit()">
        <AppIcon name="plus" :size="16" />
        {{ t("models.addCustom") }}
      </button>
    </div>

    <AppDialog
      id="model-dialog"
      :open="editing"
      variant="drawer"
      :title="draft.id ? t('models.formEditTitle') : t('models.formAddTitle')"
      :busy="busy"
      @update:open="(v) => !v && finishEdit()"
    >
      <form
        id="custom-api-form"
        ref="form"
        class="api-model-form stack"
        @submit.prevent="save"
        @invalid.capture="revealInvalid"
      >
        <div v-if="!draft.id" class="stack-sm">
          <span class="field-label">{{ t("models.presetsLabel") }}</span>
          <div class="provider-presets">
            <button
              v-for="p in presets"
              :key="p.label"
              type="button"
              class="chip-btn"
              :disabled="busy"
              @click="applyPreset(p)"
            >
              {{ p.label }}
            </button>
          </div>
        </div>

        <fieldset class="stack" :disabled="busy">
          <label>
            {{ t("models.baseUrl") }}
            <input
              v-model="draft.base_url"
              name="api_base_url"
              type="url"
              required
              :placeholder="t('models.baseUrlPlaceholder')"
            />
          </label>
          <label>
            {{ t("models.apiKey") }}
            <input
              v-model="draft.api_key"
              name="api_key"
              type="password"
              autocomplete="new-password"
              :placeholder="
                draft.id ? t('models.apiKeyKeep') : t('models.apiKeyOptional')
              "
            />
          </label>
          <div class="stack-sm">
            <div>
              <button
                id="read-api-models"
                type="button"
                :disabled="busy || !draft.base_url"
                @click="readModels"
              >
                <AppIcon
                  name="sparkles"
                  :size="15"
                  :class="{ spin: probing }"
                />
                {{ probing ? t("models.probing") : t("models.probe") }}
              </button>
            </div>
            <div v-if="probeMessage" class="notice info" role="status">
              <AppIcon name="check" :size="15" />
              <span>{{ probeMessage }}</span>
            </div>
            <div v-if="aliases.length" class="probe-chips">
              <button
                v-for="a in aliases.slice(0, 24)"
                :key="a"
                type="button"
                class="chip-btn mono"
                :aria-pressed="draft.model_id === a"
                @click="selectModelId(a)"
              >
                {{ a }}
              </button>
            </div>
          </div>

          <label>
            {{ t("models.modelId") }}
            <input
              v-model="draft.model_id"
              name="api_model_id"
              list="api-model-aliases"
              required
              maxlength="512"
              :placeholder="t('models.modelIdPlaceholder')"
            />
          </label>
          <datalist id="api-model-aliases">
            <option v-for="a in aliases" :key="a" :value="a" />
          </datalist>

          <label>
            {{ t("models.name") }}
            <input
              v-model="draft.name"
              name="api_name"
              maxlength="512"
              :placeholder="t('models.namePlaceholder')"
              @input="nameTouched = true"
            />
          </label>

          <details class="settings">
            <summary>
              <AppIcon name="sliders" :size="15" />
              <span>{{ t("models.modelParams") }}</span>
              <AppIcon
                name="chevron-down"
                :size="15"
                class="settings-chevron"
                style="margin-left: auto"
              />
            </summary>
            <label>
              {{ t("models.promptAdapter") }}
              <select v-model="draft.adapter" name="api_adapter">
                <option value="generic">
                  {{ t("models.adapterGenericOpt") }}
                </option>
                <option value="index_translate">Index-Translate</option>
              </select>
            </label>
            <div class="grid2">
              <label>
                {{ t("models.contextLimit") }}
                <input
                  v-model.number="draft.context_length"
                  name="api_context"
                  type="number"
                  min="512"
                  max="2000000"
                  required
                />
              </label>
              <label>
                {{ t("models.outputLimit") }}
                <input
                  v-model.number="draft.max_output_tokens"
                  name="api_output"
                  type="number"
                  min="1"
                  :max="Math.floor(draft.context_length / 2)"
                  required
                />
              </label>
              <label>
                {{ t("models.concurrencyLimit") }}
                <input
                  v-model.number="draft.concurrency"
                  name="api_concurrency"
                  type="number"
                  min="1"
                  max="256"
                  required
                />
              </label>
            </div>
          </details>
        </fieldset>

        <div v-if="error" class="notice error" role="alert">
          <AppIcon name="alert" :size="16" />
          <span>{{ error }}</span>
        </div>
      </form>
      <template #footer>
        <button type="button" :disabled="busy" @click="finishEdit">
          {{ t("models.cancelEdit") }}
        </button>
        <button
          type="submit"
          form="custom-api-form"
          class="primary"
          :disabled="busy"
        >
          {{ t("models.save") }}
        </button>
      </template>
    </AppDialog>
  </section>
</template>
