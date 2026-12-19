import { reactive } from "vue";

export type ToastKind = "success" | "info" | "error";

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

const toasts = reactive<ToastItem[]>([]);
const timers = new Map<number, ReturnType<typeof setTimeout>>();
let seq = 1;

function dismiss(id: number) {
  const timer = timers.get(id);
  if (timer) {
    clearTimeout(timer);
    timers.delete(id);
  }
  const idx = toasts.findIndex((t) => t.id === id);
  if (idx >= 0) toasts.splice(idx, 1);
}

function push(kind: ToastKind, message: string, durationMs = 4200) {
  if (!message) return 0;
  const id = seq++;
  toasts.push({ id, kind, message });
  while (toasts.length > 4) {
    const oldest = toasts[0];
    if (oldest) dismiss(oldest.id);
  }
  if (durationMs > 0) {
    timers.set(
      id,
      setTimeout(() => dismiss(id), durationMs),
    );
  }
  return id;
}

export function useToast() {
  return {
    toasts,
    dismiss,
    success: (message: string, ms?: number) => push("success", message, ms),
    info: (message: string, ms?: number) => push("info", message, ms),
    error: (message: string, ms = 6000) => push("error", message, ms),
  };
}
