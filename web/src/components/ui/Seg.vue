<script setup lang="ts" generic="T extends string">
defineProps<{
  modelValue: T;
  name: string;
  label: string;
  options: readonly (readonly [T, string])[];
}>();
defineEmits<{ "update:modelValue": [v: T] }>();
</script>
<template>
  <fieldset class="segmented-field">
    <legend>{{ label }}</legend>
    <div class="segmented">
      <label
        v-for="[v, l] in options"
        :key="v"
        class="segment"
        :class="{ active: modelValue === v }"
      >
        <input
          type="radio"
          :name="name"
          :value="v"
          :checked="modelValue === v"
          @change="$emit('update:modelValue', v)"
        />
        <span>{{ l }}</span>
      </label>
    </div>
  </fieldset>
</template>
