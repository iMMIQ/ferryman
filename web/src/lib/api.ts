import { t } from "../composables/useI18n";

export class ApiError extends Error {
  constructor(
    message: string,
    public kind: "http" | "network" | "timeout" | "contract",
    public status?: number,
  ) {
    super(message);
  }
}

export const isCancelled = (e: unknown) =>
  e instanceof DOMException && e.name === "AbortError";

export async function api<T>(
  path: string,
  options: RequestInit = {},
  timeoutMs = 20000,
): Promise<T> {
  const ctrl = new AbortController();
  let timedOut = false;
  const abort = () => ctrl.abort();
  if (options.signal?.aborted) ctrl.abort();
  options.signal?.addEventListener("abort", abort, { once: true });
  const timer = setTimeout(() => {
    timedOut = true;
    ctrl.abort();
  }, timeoutMs);
  try {
    const res = await fetch(path, { ...options, signal: ctrl.signal });
    const isJson = res.headers
      .get("content-type")
      ?.includes("application/json");
    let body = null;
    if (isJson) {
      try {
        body = await res.json();
      } catch {
        throw new ApiError(t("api.invalidJson"), "contract");
      }
    }
    if (!res.ok)
      throw new ApiError(
        body?.error || t("api.requestFailed", { status: res.status }),
        "http",
        res.status,
      );
    if (res.status !== 204 && body === null)
      throw new ApiError(t("api.unexpectedResponse"), "contract");
    return body as T;
  } catch (e) {
    if (timedOut) throw new ApiError(t("api.timeout"), "timeout");
    if (ctrl.signal.aborted)
      throw new DOMException(t("api.cancelled"), "AbortError");
    if (e instanceof ApiError) throw e;
    throw new ApiError(t("api.network"), "network");
  } finally {
    clearTimeout(timer);
    options.signal?.removeEventListener("abort", abort);
  }
}

export const json = (body: unknown): RequestInit => ({
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify(body),
});

export function uploadForm(
  path: string,
  form: FormData,
  onProgress: (pct: number | null) => void,
  onXhr?: (xhr: XMLHttpRequest | undefined) => void,
): Promise<string> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    onXhr?.(xhr);
    xhr.open("POST", path);
    xhr.timeout = 1800000;
    xhr.upload.addEventListener("progress", (e) =>
      onProgress(
        e.lengthComputable ? Math.round((e.loaded / e.total) * 100) : null,
      ),
    );
    xhr.addEventListener("load", () => {
      onXhr?.(undefined);
      if (xhr.status >= 200 && xhr.status < 300) {
        try {
          if (
            !xhr.getResponseHeader("content-type")?.includes("application/json")
          )
            throw 0;
          const id = JSON.parse(xhr.responseText).id;
          if (typeof id !== "string" || !id.trim()) throw 0;
          return resolve(id);
        } catch {
          return reject(new Error(t("api.uploadUnconfirmed")));
        }
      }
      let msg = t("api.uploadFailed", { status: xhr.status });
      try {
        msg = JSON.parse(xhr.responseText).error || msg;
      } catch {}
      reject(new Error(msg));
    });
    xhr.addEventListener("error", () =>
      reject(new Error(t("api.uploadNetwork"))),
    );
    xhr.addEventListener("timeout", () =>
      reject(new Error(t("api.uploadTimeout"))),
    );
    xhr.addEventListener("abort", () =>
      reject(new Error(t("api.uploadAborted"))),
    );
    xhr.send(form);
  });
}
