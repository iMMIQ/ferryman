<script setup lang="ts">
import type { Job } from "../lib/types";
import { phase, retryable, terminal } from "../lib/format";

defineProps<{ job: Job; pending?: boolean; detail?: boolean }>();
defineEmits<{ action: [action: "retry" | "cancel" | "delete"]; details: [] }>();
</script>
<template>
  <div class="row-actions">
    <a
      v-if="job.status === 'completed' || job.result_available"
      class="button ghost download-action"
      :href="`/api/jobs/${job.id}/result`"
    >
      {{ phase(job) === "partial" ? "下载部分" : "下载结果" }}
    </a>
    <button
      v-if="retryable(job)"
      class="ghost"
      data-action="retry"
      :disabled="pending"
      @click="$emit('action', 'retry')"
    >
      {{
        job.status === "completed"
          ? "补译"
          : job.status === "cancelled"
            ? "继续"
            : "重试"
      }}
    </button>
    <button
      v-if="!terminal(job) && job.status !== 'writing'"
      class="ghost"
      data-action="cancel"
      :disabled="pending"
      @click="$emit('action', 'cancel')"
    >
      取消
    </button>
    <button
      v-if="detail && terminal(job)"
      class="danger"
      data-action="delete"
      :disabled="pending"
      @click="$emit('action', 'delete')"
    >
      删除记录
    </button>
    <button
      v-if="!detail"
      class="ghost"
      data-action="details"
      @click="$emit('details')"
    >
      查看详情
    </button>
  </div>
</template>
