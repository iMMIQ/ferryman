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
        throw new ApiError("服务返回了无效的 JSON 数据。", "contract");
      }
    }
    if (!res.ok)
      throw new ApiError(
        body?.error || `请求失败 (${res.status})`,
        "http",
        res.status,
      );
    if (res.status !== 204 && body === null)
      throw new ApiError("服务返回了非预期的数据，请刷新后重试。", "contract");
    return body as T;
  } catch (e) {
    if (timedOut) throw new ApiError("请求超时，请重试。", "timeout");
    if (ctrl.signal.aborted) throw new DOMException("请求已取消", "AbortError");
    if (e instanceof ApiError) throw e;
    throw new ApiError("连接中断，请检查网络后重试。", "network");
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
          return reject(
            new Error(
              "服务未返回有效的任务记录，提交结果尚未确认；请先刷新任务列表核实。",
            ),
          );
        }
      }
      let msg = `上传失败 (${xhr.status})`;
      try {
        msg = JSON.parse(xhr.responseText).error || msg;
      } catch {}
      reject(new Error(msg));
    });
    xhr.addEventListener("error", () =>
      reject(new Error("上传连接中断，请重试。")),
    );
    xhr.addEventListener("timeout", () =>
      reject(new Error("上传超时，请重试。")),
    );
    xhr.addEventListener("abort", () =>
      reject(new Error("已取消上传；已经加入队列的任务不会取消。")),
    );
    xhr.send(form);
  });
}
