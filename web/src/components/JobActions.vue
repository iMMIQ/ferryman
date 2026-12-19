<script setup lang="ts">
import type { Job } from "../lib/types";
import { phase, retryable, terminal } from "../lib/format";
import { t } from "../composables/useI18n";
import AppIcon from "./ui/AppIcon.vue";

defineProps<{ job: Job; pending?: boolean; detail?: boolean }>();
defineEmits<{ action: [action: "retry" | "cancel" | "delete"] }>();
</script>
<template>
  <div class="row-actions">
    <a
      v-if="job.status === 'completed' || job.result_available"
      class="button download-action"
      :href="`/api/jobs/${job.id}/result`"
    >
      <AppIcon name="download" :size="14" />
      <span>{{
        phase(job) === "partial"
          ? t("jobs.downloadPartial")
          : t("jobs.download")
      }}</span>
    </a>
    <button
      v-if="retryable(job)"
      type="button"
      class="ghost"
      data-action="retry"
      :disabled="pending"
      @click="$emit('action', 'retry')"
    >
      <AppIcon name="retry" :size="14" />
      <span>{{
        job.status === "completed"
          ? t("jobs.fillMissing")
          : job.status === "cancelled"
            ? t("jobs.resume")
            : t("jobs.retry")
      }}</span>
    </button>
    <button
      v-if="!terminal(job) && job.status !== 'writing'"
      type="button"
      class="ghost"
      data-action="cancel"
      :disabled="pending"
      @click="$emit('action', 'cancel')"
    >
      {{ t("jobs.cancel") }}
    </button>
    <button
      v-if="detail && terminal(job)"
      type="button"
      class="danger"
      data-action="delete"
      :disabled="pending"
      @click="$emit('action', 'delete')"
    >
      <AppIcon name="trash" :size="14" />
      <span>{{ t("jobs.delete") }}</span>
    </button>
  </div>
</template>
