import { ref } from "vue";
import {
  dictionaries,
  locales,
  type Locale,
  type MessageKey,
} from "../lib/i18n";

const KEY = "ferryman-locale";

function loadLocale(): Locale {
  try {
    const v = localStorage.getItem(KEY);
    if (v === "zh-CN" || v === "en" || v === "ja") return v;
  } catch {}
  return "zh-CN";
}

const locale = ref<Locale>(loadLocale());

function applyLang(l: Locale) {
  if (typeof document !== "undefined") {
    document.documentElement.lang = l;
  }
}

applyLang(locale.value);

export function t(
  key: MessageKey,
  params?: Record<string, string | number>,
): string {
  const dict = dictionaries[locale.value] ?? dictionaries["zh-CN"];
  let text = dict[key] ?? dictionaries["zh-CN"][key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      text = text.replaceAll(`{${k}}`, String(v));
    }
  }
  return text;
}

export function useI18n() {
  function setLocale(next: Locale) {
    locale.value = next;
    try {
      localStorage.setItem(KEY, next);
    } catch {}
    applyLang(next);
  }

  return {
    locale,
    locales,
    setLocale,
    t,
  };
}
