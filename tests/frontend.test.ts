import { test, beforeAll, afterAll } from "bun:test";
import assert from "node:assert/strict";
import http from "node:http";
import { api, ApiError } from "../web/src/lib/api";
import {
  bytes,
  fileExtension,
  formatDuration,
  outputName,
} from "../web/src/lib/format";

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
