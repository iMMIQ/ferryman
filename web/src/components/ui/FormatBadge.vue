<script setup lang="ts">
import { computed } from "vue";
import { fileExtension } from "../../lib/format";

const props = defineProps<{ filename: string }>();

const ext = computed(() => fileExtension(props.filename));
const label = computed(() => {
  const e = ext.value;
  if (e === "markdown") return "MD";
  return (e || "DOC").toUpperCase().slice(0, 4);
});
const tone = computed(() => {
  switch (ext.value) {
    case "epub":
      return "epub";
    case "pdf":
      return "pdf";
    case "docx":
      return "docx";
    case "srt":
    case "vtt":
    case "ass":
    case "ssa":
    case "lrc":
      return "sub";
    default:
      return "text";
  }
});
</script>
<template>
  <span class="format-badge" :class="`fmt-${tone}`" aria-hidden="true">{{
    label
  }}</span>
</template>
