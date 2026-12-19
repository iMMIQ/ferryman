<script setup lang="ts">
import { nextTick, ref, watch } from "vue";
import { t } from "../../composables/useI18n";
import AppIcon from "./AppIcon.vue";

const props = defineProps<{
  open: boolean;
  id: string;
  title: string;
  busy?: boolean;
  variant?: "dialog" | "drawer";
}>();
const emit = defineEmits<{ "update:open": [v: boolean] }>();
const el = ref<HTMLDialogElement>();
let ret: HTMLElement | null = null;

watch(
  () => props.open,
  async (open, prev) => {
    if (open) {
      ret = document.activeElement as HTMLElement | null;
      await nextTick();
      if (el.value && !el.value.open) el.value.showModal();
    } else if (prev) {
      await nextTick();
      [
        ret,
        ...document.querySelectorAll<HTMLElement>(
          "#refresh-jobs,#models-open,#target-language",
        ),
      ]
        .find(
          (c) =>
            c?.isConnected &&
            c.getClientRects().length &&
            !c.matches(":disabled") &&
            !c.closest("[inert]"),
        )
        ?.focus();
    }
  },
  { flush: "sync", immediate: true },
);

const close = () => !props.busy && emit("update:open", false);
let pointerDownOnBackdrop = false;

function onBackdropMousedown(e: MouseEvent) {
  pointerDownOnBackdrop = e.target === el.value;
}

function onBackdropClick(e: MouseEvent) {
  const shouldClose = pointerDownOnBackdrop && e.target === el.value;
  pointerDownOnBackdrop = false;
  if (shouldClose) close();
}

function onKeydown(e: KeyboardEvent) {
  if (e.key !== "Tab" || !el.value) return;
  const list = [
    ...el.value.querySelectorAll<HTMLElement>(
      'a[href],button:not(:disabled),input:not(:disabled),select:not(:disabled),summary,[tabindex]:not([tabindex="-1"])',
    ),
  ].filter((n) => n.getClientRects().length && !n.closest("[inert]"));
  if (!list.length) return;
  if (e.shiftKey && document.activeElement === list[0]) {
    e.preventDefault();
    list.at(-1)!.focus();
  } else if (!e.shiftKey && document.activeElement === list.at(-1)) {
    e.preventDefault();
    list[0]!.focus();
  }
}
</script>
<template>
  <dialog
    v-if="open"
    :id="id"
    ref="el"
    class="app-dialog"
    :class="{ 'app-drawer': variant === 'drawer' }"
    :aria-labelledby="`${id}-title`"
    @cancel.prevent="close"
    @mousedown="onBackdropMousedown"
    @click="onBackdropClick"
    @keydown="onKeydown"
  >
    <header class="dialog-header row between">
      <h2 :id="`${id}-title`">{{ title }}</h2>
      <button
        type="button"
        class="ghost icon-btn"
        :disabled="busy"
        :aria-label="t('dialog.close', { title })"
        @click="close"
      >
        <AppIcon name="close" :size="18" />
      </button>
    </header>
    <div class="dialog-body stack"><slot /></div>
    <footer v-if="$slots.footer" class="dialog-footer row wrap end">
      <slot name="footer" />
    </footer>
  </dialog>
</template>
