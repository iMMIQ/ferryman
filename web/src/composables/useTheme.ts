import { computed, ref } from "vue";

export type ThemePreference = "system" | "light" | "dark";

const KEY = "ferryman-theme";
const pref = ref<ThemePreference>(loadPref());
const systemDark = ref(
  typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-color-scheme: dark)").matches,
);

function loadPref(): ThemePreference {
  try {
    const v = localStorage.getItem(KEY);
    if (v === "light" || v === "dark" || v === "system") return v;
  } catch {}
  return "system";
}

function apply(dark: boolean) {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.theme = dark ? "dark" : "light";
  }
}

if (typeof window !== "undefined" && typeof window.matchMedia === "function") {
  const mq = window.matchMedia("(prefers-color-scheme: dark)");
  mq.addEventListener?.("change", (e) => {
    systemDark.value = e.matches;
    if (pref.value === "system") apply(e.matches);
  });
}

const isDark = computed(() =>
  pref.value === "system" ? systemDark.value : pref.value === "dark",
);

apply(isDark.value);

export function useTheme() {
  function setTheme(next: ThemePreference) {
    pref.value = next;
    try {
      localStorage.setItem(KEY, next);
    } catch {}
    apply(isDark.value);
  }

  function cycleTheme() {
    const order: ThemePreference[] = ["system", "light", "dark"];
    setTheme(order[(order.indexOf(pref.value) + 1) % order.length]!);
  }

  return {
    theme: pref,
    isDark,
    setTheme,
    cycleTheme,
  };
}
