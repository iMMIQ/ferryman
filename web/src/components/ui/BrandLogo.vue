<script setup lang="ts">
withDefaults(defineProps<{ size?: number }>(), { size: 36 });
</script>
<template>
  <svg
    class="brand-logo"
    :width="size"
    :height="size"
    viewBox="0 0 512 512"
    aria-hidden="true"
    focusable="false"
  >
    <rect width="512" height="512" rx="108" fill="#15231e" />
    <path
      d="M96 332c54-30 104-28 154 4 48 31 103 33 166-2v48c-62 31-119 27-171-7-45-29-95-30-149-1z"
      fill="#4eb889"
    />
    <path d="M133 287h246l-42 61H174z" fill="#f4f6f5" />
    <path d="M246 118h25v169h-25z" fill="#d7a74d" />
    <path d="M271 133l96 67-96 25z" fill="#f4f6f5" />
    <circle cx="258" cy="118" r="20" fill="#d7a74d" />
  </svg>
</template>
