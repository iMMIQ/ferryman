<script setup lang="ts">
import { reactive, ref, nextTick } from "vue";
import type { ModelsStore } from "../composables/useModels";
import type { ModelInfo } from "../lib/generated/ModelInfo";
import type { PromptAdapter } from "../lib/generated/PromptAdapter";
import { errorText } from "../lib/format";
import AppDialog from "./ui/AppDialog.vue";

const props = defineProps<{ store: ModelsStore }>();
const open = ref(false);
const editing = ref(false);
const busy = ref(false);
const error = ref("");
const aliases = ref<string[]>([]);
const form = ref<HTMLFormElement>();
let editTrigger: HTMLElement | null = null;

const emptyDraft = () => ({
  id: null as string | null,
  name: "",
  base_url: "",
  model_id: "",
  api_key: "",
  adapter: "generic" as PromptAdapter,
  context_length: 2048,
  max_output_tokens: 768,
  concurrency: 4,
});
const draft = reactive(emptyDraft());

const modelRows = (m: ModelInfo): [string, string | number][] => [
  ["来源", m.source === "custom" ? "自定义 API" : "自动发现"],
  ["模型 ID", m.target.model_id],
  ["API 地址", m.target.base_url],
  [
    "提示词",
    m.target.adapter === "index_translate" ? "Index-Translate" : "通用翻译",
  ],
  ["上下文预算", `${m.target.context_length} tokens`],
  ["输出预算", `${m.target.max_output_tokens} tokens`],
  [
    m.source === "discovered" ? "服务端并发上限" : "自定义并发上限",
    m.source === "discovered"
      ? (m.server_max_active ?? "未知")
      : m.target.concurrency,
  ],
  ...(m.devices.length
    ? ([["设备", m.devices.join("、")]] as [string, string][])
    : []),
];

async function edit(model?: ModelInfo) {
  editTrigger = document.activeElement as HTMLElement;
  Object.assign(draft, model ? { ...model.target, api_key: "" } : emptyDraft());
  aliases.value = [];
  error.value = "";
  editing.value = true;
  await nextTick();
  form.value
    ?.querySelector<HTMLInputElement>('input[name="api_name"]')
    ?.focus();
}
async function finishEdit() {
  editing.value = false;
  await nextTick();
  (editTrigger?.isConnected
    ? editTrigger
    : document.getElementById("add-custom-model")
  )?.focus();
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
const readModels = () =>
  runBusy(async () => {
    const res = await props.store.probe({
      base_url: draft.base_url,
      api_key: draft.api_key || null,
      id: draft.id,
    });
    aliases.value = res.models;
    if (!draft.model_id && aliases.value.length)
      draft.model_id = aliases.value[0]!;
    if (res.context_length) {
      draft.context_length = res.context_length;
      draft.max_output_tokens = Math.min(
        8192,
        Math.floor(res.context_length / 2),
      );
    }
  });
const save = () =>
  runBusy(async () => {
    await props.store.save({ ...draft, api_key: draft.api_key || null });
    busy.value = false;
    await finishEdit();
  });
const remove = (id: string) => runBusy(() => props.store.remove(id));
const revealInvalid = (e: Event) => {
  const d = (e.target as HTMLElement).closest("details");
  if (d) d.open = true;
};

defineExpose({ manage: () => (open.value = true) });
</script>
<template>
  <AppDialog
    id="model-dialog"
    v-model:open="open"
    title="模型与 API"
    :busy="busy"
  >
    <div class="row wrap">
      <button
        v-if="store.discoveryEnabled.value"
        id="discover-models"
        :disabled="store.state.pending || busy"
        @click="store.discover"
      >
        {{ store.state.pending ? "正在发现…" : "刷新自动发现" }}
      </button>
      <button id="add-custom-model" :disabled="busy" @click="edit()">
        添加自定义 API
      </button>
    </div>
    <div
      v-if="store.state.error || store.error.value"
      class="notice error"
      role="alert"
    >
      <span>{{ store.state.error || store.error.value }}</span>
    </div>
    <p v-if="store.state.partial" class="muted" role="status">
      发现结果不完整，已保留之前的模型记录。
    </p>
    <ul v-if="store.state.warnings.length" class="muted">
      <li v-for="w in store.state.warnings" :key="w">{{ w }}</li>
    </ul>
    <TransitionGroup
      tag="ul"
      name="list"
      class="api-model-list"
      aria-label="可选模型"
      @before-leave="(el) => el.setAttribute('inert', '')"
    >
      <li v-for="m in store.models.value" :key="m.target.id">
        <div class="row between wrap">
          <strong>{{ m.target.name }}</strong>
          <span
            class="model-connection-state"
            :class="{ unavailable: !m.available }"
            >{{ m.available ? "可用" : "不可用" }}</span
          >
        </div>
        <details class="model-details muted">
          <summary>连接详情</summary>
          <dl class="detail-fields">
            <template v-for="[k, v] in modelRows(m)" :key="k"
              ><dt>{{ k }}</dt>
              <dd>{{ v }}</dd></template
            >
          </dl>
        </details>
        <div v-if="m.source === 'custom'" class="row wrap">
          <button
            :disabled="busy"
            :aria-label="`编辑 ${m.target.name}`"
            @click="edit(m)"
          >
            编辑
          </button>
          <button
            :disabled="busy"
            :aria-label="`移除 ${m.target.name}`"
            @click="remove(m.target.id)"
          >
            移除
          </button>
        </div>
      </li>
    </TransitionGroup>
    <p v-if="!store.models.value.length" class="muted">暂无模型</p>
    <Transition
      name="panel"
      @before-leave="(el) => el.setAttribute('inert', '')"
    >
      <form
        v-if="editing"
        id="custom-api-form"
        ref="form"
        class="api-model-form"
        @submit.prevent="save"
        @invalid.capture="revealInvalid"
      >
        <fieldset :disabled="busy">
          <legend>{{ draft.id ? "编辑 API" : "添加自定义 API" }}</legend>
          <label
            >名称<input
              v-model="draft.name"
              name="api_name"
              required
              maxlength="512"
              placeholder="我的翻译模型"
          /></label>
          <label
            >API 地址<input
              v-model="draft.base_url"
              name="api_base_url"
              type="url"
              required
              placeholder="https://example.com/v1"
          /></label>
          <label
            >API Key<input
              v-model="draft.api_key"
              name="api_key"
              type="password"
              autocomplete="new-password"
              :placeholder="
                draft.id ? '留空保留已保存的 Key' : '本地服务可留空'
              "
          /></label>
          <button id="read-api-models" type="button" @click="readModels">
            读取模型列表
          </button>
          <label
            >模型 ID<input
              v-model="draft.model_id"
              name="api_model_id"
              list="api-model-aliases"
              required
              maxlength="512"
          /></label>
          <datalist id="api-model-aliases">
            <option v-for="a in aliases" :key="a" :value="a" />
          </datalist>
          <details class="settings">
            <summary>模型参数</summary>
            <label
              >翻译提示词<select v-model="draft.adapter" name="api_adapter">
                <option value="generic">通用聊天模型</option>
                <option value="index_translate">Index-Translate</option>
              </select></label
            >
            <div class="grid2">
              <label
                >上下文上限<input
                  v-model.number="draft.context_length"
                  name="api_context"
                  type="number"
                  min="512"
                  max="2000000"
                  required
              /></label>
              <label
                >译文输出上限<input
                  v-model.number="draft.max_output_tokens"
                  name="api_output"
                  type="number"
                  min="1"
                  :max="Math.floor(draft.context_length / 2)"
                  required
              /></label>
              <label
                >请求并发上限<input
                  v-model.number="draft.concurrency"
                  name="api_concurrency"
                  type="number"
                  min="1"
                  required
              /></label>
            </div>
          </details>
          <div class="row wrap">
            <button type="submit" class="primary">保存 API</button
            ><button type="button" @click="finishEdit">取消编辑</button>
          </div>
        </fieldset>
      </form>
    </Transition>
    <div v-if="error" class="notice error" role="alert">
      <span>{{ error }}</span>
    </div>
  </AppDialog>
</template>
