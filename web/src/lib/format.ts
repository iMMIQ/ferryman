import { t, useI18n } from "../composables/useI18n";
import type { MessageKey } from "./i18n";
import type { Job, Phase, Storage } from "./types";

export const storageKeys: Storage[] = ["documents", "remote_fs"];

export const phaseKeys: Phase[] = [
  "all",
  "queued",
  "in_progress",
  "completed",
  "partial",
  "cancelled",
  "failed",
];

export const storageLabel = (storage: Storage): string =>
  t(`storage.${storage}` as MessageKey);

export const phaseLabel = (value: Phase): string =>
  t(`phase.${value}` as MessageKey);

export const phase = (job: Job): Phase =>
  job.status === "completed" && job.failed_segments > 0
    ? "partial"
    : ["starting_model", "translating", "writing"].includes(job.status)
      ? "in_progress"
      : (job.status as Phase);

export const retryable = (job: Job) =>
  ["partial", "failed", "cancelled"].includes(phase(job));
export const terminal = (job: Job) =>
  ["completed", "failed", "cancelled"].includes(job.status);

export const statusLabel = (job: Job) => {
  if (
    job.status === "starting_model" ||
    job.status === "translating" ||
    job.status === "writing"
  ) {
    return t(`status.${job.status}` as MessageKey);
  }
  return phaseLabel(phase(job));
};

export function bytes(value: number | null = 0) {
  const n = value || 0;
  if (n < 1024) return `${n} B`;
  const i = Math.min(3, Math.floor(Math.log(n) / Math.log(1024)));
  return `${(n / 1024 ** i).toFixed(1)} ${["B", "KiB", "MiB", "GiB"][i]}`;
}

export function fileExtension(filename: string): string {
  const clean = filename.split(/[\\/]/).at(-1) || filename;
  const dot = clean.lastIndexOf(".");
  return dot > 0 ? clean.slice(dot + 1).toLowerCase() : "";
}

export const pathLabel = (storage: Storage, path: string) =>
  `${storageLabel(storage)} · /${path.replace(/^\//, "")}`;

export const time = (epoch: number) => {
  const { locale } = useI18n();
  return new Date(epoch * 1000).toLocaleString(locale.value, { hour12: false });
};

export function relativeTime(epoch: number, nowMs = Date.now()): string {
  const diffSec = Math.max(0, Math.floor(nowMs / 1000 - epoch));
  if (diffSec < 60) return t("time.justNow");
  const mins = Math.floor(diffSec / 60);
  if (mins < 60) return t("time.minutesAgo", { n: mins });
  const hours = Math.floor(mins / 60);
  if (hours < 24) return t("time.hoursAgo", { n: hours });
  return t("time.daysAgo", { n: Math.floor(hours / 24) });
}

export function formatDuration(seconds: number): string {
  const s = Math.max(0, Math.round(seconds));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const remS = s % 60;
  if (m < 60) return remS ? `${m}m ${remS}s` : `${m}m`;
  const h = Math.floor(m / 60);
  const remM = m % 60;
  return remM ? `${h}h ${remM}m` : `${h}h`;
}

export function jobTimingHint(job: Job, nowMs = Date.now()): string {
  if (terminal(job) || job.status === "queued") return "";
  const elapsed = Math.max(0, Math.floor(nowMs / 1000 - job.created_at));
  if (job.translated > 0 && job.total > job.translated && elapsed >= 3) {
    const rate = job.translated / elapsed;
    if (rate > 0) {
      const remaining = (job.total - job.translated) / rate;
      if (Number.isFinite(remaining) && remaining < 86400) {
        return t("jobs.eta", { duration: formatDuration(remaining) });
      }
    }
  }
  return elapsed >= 2
    ? t("jobs.elapsed", { duration: formatDuration(elapsed) })
    : "";
}

export const outputName = (name: string, mode: string) => {
  const dot = name.lastIndexOf(".");
  return `${dot < 0 ? name : name.slice(0, dot)}.${mode === "replace" ? "translated" : "bilingual"}${dot < 0 ? "" : name.slice(dot)}`;
};

export const errorText = (error: unknown) =>
  error instanceof Error ? error.message : "请求失败，请重试。";
