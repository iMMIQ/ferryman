<script setup lang="ts">
import { useToast } from "../../composables/useToast";
import { t } from "../../composables/useI18n";
import AppIcon from "./AppIcon.vue";

const { toasts, dismiss } = useToast();
</script>
<template>
  <div class="toast-stack" aria-live="polite" aria-atomic="false">
    <TransitionGroup name="toast">
      <div
        v-for="item in toasts"
        :key="item.id"
        class="toast-item"
        :class="`toast-${item.kind}`"
        role="status"
      >
        <AppIcon
          :name="
            item.kind === 'error'
              ? 'alert'
              : item.kind === 'success'
                ? 'check'
                : 'info'
          "
          :size="16"
        />
        <span class="toast-message">{{ item.message }}</span>
        <button
          type="button"
          class="ghost icon-btn toast-close"
          :aria-label="t('dialog.close', { title: '' })"
          @click="dismiss(item.id)"
        >
          <AppIcon name="close" :size="14" />
        </button>
      </div>
    </TransitionGroup>
  </div>
</template>
