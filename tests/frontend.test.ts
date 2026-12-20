import { test, beforeAll, afterAll } from "bun:test";
import assert from "node:assert/strict";
import http from "node:http";
import { api, ApiError } from "../web/src/lib/api";
import {
  bytes,
  fileExtension,
  formatDuration,
  generateUuid,
  isModelAvailable,
  jobTimingHint,
  outputName,
} from "../web/src/lib/format";
import { t, useI18n } from "../web/src/composables/useI18n";
import { dictionaries } from "../web/src/lib/i18n";
import type { ModelInfo } from "../web/src/lib/generated/ModelInfo";
import type { Job } from "../web/src/lib/types";

let server: http.Server, origin: string;

beforeAll(async () => {
  server = http.createServer((req, res) => {
    if (req.url === "/slow") {
      const timer = setTimeout(() => res.end("{}"), 500);
      req.on("close", () => clearTimeout(timer));
      return;
    }
    if (req.url === "/error") {
      res.writeHead(409, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: "任务正在停止" }));
      return;
    }
    res.writeHead(200, {
      "content-type": req.url === "/html" ? "text/html" : "application/json",
    });
    res.end(
      req.url === "/html" ? "<html>login</html>" : JSON.stringify({ ok: true }),
    );
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert(address && typeof address !== "string");
  origin = `http://127.0.0.1:${address.port}`;
});

afterAll(async () => {
  server.closeAllConnections();
  await new Promise<void>((resolve) => server.close(() => resolve()));
});

test("timeouts are distinguished from deliberate cancellation", async () => {
  await assert.rejects(
    api(`${origin}/slow`, {}, 20),
    (e) => e instanceof ApiError && e.kind === "timeout",
  );
  const controller = new AbortController();
  const response = api(`${origin}/slow`, { signal: controller.signal });
  controller.abort();
  await assert.rejects(
    response,
    (e) => e instanceof DOMException && e.name === "AbortError",
  );
});

test("HTTP diagnostics and invalid response contracts remain distinct", async () => {
  await assert.rejects(
    api(`${origin}/error`),
    (e) =>
      e instanceof ApiError && e.status === 409 && e.message === "任务正在停止",
  );
  await assert.rejects(
    api(`${origin}/html`),
    (e) => e instanceof ApiError && e.kind === "contract",
  );
  assert.deepEqual(await api(`${origin}/ok`), { ok: true });
});

test("format helpers compute output names and byte sizes", () => {
  assert.equal(outputName("book.epub", "bilingual"), "book.bilingual.epub");
  assert.equal(outputName("notes.txt", "replace"), "notes.translated.txt");
  assert.equal(bytes(512), "512 B");
  assert.equal(bytes(2048), "2.0 KiB");
  assert.equal(fileExtension("path/to/My.Book.EPUB"), "epub");
  assert.equal(formatDuration(45), "45s");
  assert.equal(formatDuration(125), "2m 5s");
});

test("generateUuid works with and without crypto.randomUUID", () => {
  const uuidRe =
    /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
  assert.match(generateUuid(), uuidRe);

  const orig = crypto.randomUUID;
  Object.defineProperty(crypto, "randomUUID", {
    value: undefined,
    configurable: true,
    writable: true,
  });
  try {
    const fallback = generateUuid();
    assert.match(fallback, uuidRe);
    assert.notEqual(fallback, generateUuid());
  } finally {
    Object.defineProperty(crypto, "randomUUID", {
      value: orig,
      configurable: true,
      writable: true,
    });
  }
});

test("jobTimingHint uses completed segments and excludes queue wait time", () => {
  const baseJob: Job = {
    id: "j1",
    filename: "book.txt",
    target: "中文",
    mode: "bilingual",
    status: "translating",
    total: 100,
    completed: 50,
    translated: 40,
    failed_segments: 10,
    error: null,
    settings: { batch_size: 25, context_segments: 5, cache_enabled: true },
    result_available: false,
    created_at: 1000,
    updated_at: 1610,
  };
  // Queued for 600s, started translating at 1600, now is 1610 (10s elapsed, 50/100 completed -> 10s ETA)
  const hint = jobTimingHint(baseJob, 1610_000, 1600);
  assert.ok(hint.includes("10s"), `expected ~10s ETA, got ${hint}`);
});

test("i18n single-pass interpolation preserves placeholders inside values and has common.close", () => {
  const { setLocale } = useI18n();
  setLocale("en");
  assert.equal(
    t("create.exceedsLimit", { name: "{max}.txt", max: "512.0 MiB" }),
    "{max}.txt: exceeds 512.0 MiB",
  );
  for (const loc of ["zh-CN", "en", "ja"] as const) {
    assert.ok(dictionaries[loc]["common.close"]);
  }
  setLocale("zh-CN");
});

test("isModelAvailable gates discovered models on reported server_max_active", () => {
  const base: ModelInfo = {
    target: {
      id: "discovered:demo",
      name: "Demo",
      base_url: "http://127.0.0.1:8088/v1",
      model_id: "demo",
      adapter: "generic",
      context_length: 2048,
      max_output_tokens: 768,
      concurrency: 1,
    },
    source: "discovered",
    category: "chat",
    deployment_status: "succeeded",
    runtime_status: "running",
    available: true,
    has_api_key: false,
    server_max_active: null,
    devices: [],
  };
  assert.equal(isModelAvailable(base), false);
  assert.equal(isModelAvailable({ ...base, server_max_active: 4 }), true);
  assert.equal(
    isModelAvailable({ ...base, source: "custom", server_max_active: null }),
    true,
  );
});
