const { test, expect } = require("@playwright/test");
const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const path = require("node:path");
const os = require("node:os");
const net = require("node:net");
const http = require("node:http");
const { spawn } = require("node:child_process");
const { once } = require("node:events");

test("built frontend uses real Rust config, storage, preview and job lifecycle APIs", async ({
  page,
}) => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "ferryman-web-smoke-"));
  const sock = net.createServer();
  await new Promise((r) => sock.listen(0, "127.0.0.1", r));
  const port = sock.address().port;
  await new Promise((r) => sock.close(r));
  const docs = path.join(root, "documents");
  const remote = path.join(root, "remote");
  const userDocs = path.join(docs, "local-development-user");
  await fs.mkdir(userDocs, { recursive: true });
  await fs.mkdir(path.join(remote, "local-development-user"), {
    recursive: true,
  });
  await fs.writeFile(
    path.join(userDocs, "smoke.txt"),
    "A real preview fixture.",
  );

  let delay = true;
  const seen = [];
  const timers = new Set();
  const inference = http.createServer((req, res) => {
    res.setHeader("Content-Type", "application/json");
    assert.equal(req.headers["x-hc-user-ticket"], undefined);
    assert.equal(req.headers.cookie, undefined);
    assert.equal(req.headers.authorization, "Bearer smoke-private-key");
    if (req.url === "/v1/models")
      return res.end(JSON.stringify({ data: [{ id: "test-chat" }] }));
    if (req.url === "/health")
      return res.end(JSON.stringify({ status: "ready", max_context: 2048 }));
    if (req.url !== "/v1/chat/completions")
      return ((res.statusCode = 404), res.end("{}"));
    let body = "";
    req.on("data", (d) => (body += d));
    req.on("end", () => {
      const r = JSON.parse(body);
      seen.push(r);
      const tags = [
        ...r.messages.at(-1).content.matchAll(/<c(\d+)>[\s\S]*?<\/c\1>/g),
      ];
      const content = tags.length
        ? tags.map((m) => `<c${m[1]}>已翻译</c${m[1]}>`).join("\n")
        : "已翻译";
      const reply = () =>
        !res.destroyed &&
        res.end(
          JSON.stringify({
            choices: [{ message: { content }, finish_reason: "stop" }],
          }),
        );
      if (delay) {
        const t = setTimeout(() => {
          timers.delete(t);
          reply();
        }, 5000);
        timers.add(t);
      } else reply();
    });
  });
  await new Promise((r) => inference.listen(0, "127.0.0.1", r));
  const origin = `http://127.0.0.1:${port}`;
  const getJson = (p, h) =>
    fetch(`${origin}${p}`, h ? { headers: h } : undefined).then((r) =>
      r.json(),
    );
  const postJson = (p, body) =>
    fetch(`${origin}${p}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });

  const child = spawn(
    process.env.FERRYMAN_SMOKE_BINARY ||
      path.resolve("target/debug/ferryman-web"),
    [],
    {
      env: {
        ...process.env,
        FERRYMAN_WEB_LISTEN: `127.0.0.1:${port}`,
        FERRYMAN_WEB_DIR: path.resolve("dist/web"),
        FERRYMAN_DATA_DIR: path.join(root, "data"),
        FERRYMAN_USER_DOCUMENTS_DIR: docs,
        FERRYMAN_REMOTE_FS_DIR: remote,
        FERRYMAN_ALLOW_LOCAL_USER: "true",
        FERRYMAN_MODEL_DISCOVERY_URL: "http://127.0.0.1:1/must-not-be-called",
        RUST_LOG: "warn",
      },
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  let logs = "";
  let spawnErr;
  child.stderr.on("data", (b) => (logs += b));
  child.stdout.on("data", (b) => (logs += b));
  child.on("error", (e) => (spawnErr = e));

  try {
    await expect
      .poll(
        async () => {
          if (spawnErr) throw spawnErr;
          if (child.exitCode !== null) throw new Error(logs);
          return fetch(`${origin}/api/config`).then(
            (r) => r.ok,
            () => false,
          );
        },
        { timeout: 10000 },
      )
      .toBe(true);

    assert((await getJson("/api/config")).max_upload_bytes > 0);
    assert.equal((await getJson("/api/models")).discovery_enabled, false);
    assert(
      [404, 405].includes(
        (await fetch(`${origin}/api/models/discover`, { method: "POST" }))
          .status,
      ),
    );
    const html = await (await fetch(origin)).text();
    assert.match(html, /\/assets\/index-[\w-]+\.js/);
    assert.equal(
      (await fetch(origin + html.match(/src="([^"]+\.js)"/)[1])).status,
      200,
    );

    const errs = [];
    page.on("pageerror", (e) => errs.push(e.message));
    await page.goto(origin);
    await page.locator("#models-open").click();
    await expect(page.locator("#discover-models")).toHaveCount(0);
    await page.locator("#add-custom-model").click();
    await page.locator('[name="api_name"]').fill("Smoke chat");
    await page
      .locator('[name="api_base_url"]')
      .fill(`http://127.0.0.1:${inference.address().port}/v1`);
    await page.locator('[name="api_key"]').fill("smoke-private-key");
    await page.locator("#read-api-models").click();
    await expect(page.locator('[name="api_model_id"]')).toHaveValue(
      "test-chat",
    );
    await page.getByRole("button", { name: "保存 API", exact: true }).click();
    await expect(page.locator("#custom-api-form")).toHaveCount(0);
    await page.locator('button[data-workspace="create"]').click();

    const modelText = await (await fetch(`${origin}/api/models`)).text();
    assert(!modelText.includes("smoke-private-key"));
    const modelId = JSON.parse(modelText).models[0].target.id;
    assert.deepEqual(
      (await getJson("/api/models", { safe_uid: "another-user" })).models,
      [],
    );

    await page
      .locator("label.segment")
      .filter({ hasText: "文稿与网盘" })
      .click();
    await page.locator("#source-directory").click();
    await page
      .locator('.folder-checkbox[data-entry-select="smoke.txt"]')
      .click();
    await page.locator("#select-current-folder").click();
    await page.locator("#submit-job").click();
    await expect(page.locator("#submission-files")).toContainText(
      /smoke.bilingual.txt/,
    );
    await expect(page.locator("#submission-summary")).toContainText(/1 个任务/);
    assert.deepEqual((await getJson("/api/jobs")).jobs, []);

    const sel = {
      sources: [{ storage: "documents", path: "smoke.txt" }],
      save_strategy: "sibling_suffix",
      model_id: modelId,
      target: "中文",
      mode: "bilingual",
    };
    const created = await (await postJson("/api/jobs/selection", sel)).json();
    assert.equal(created.jobs[0].model.name, "Smoke chat");
    await page.keyboard.press("Escape");
    await page.locator('button[data-workspace="jobs"]').click();
    await page.locator("#refresh-jobs").click();
    await page
      .locator(`tr[data-id="${created.jobs[0].id}"] .file-title`)
      .click();
    await expect.poll(() => seen.length).toBeGreaterThan(0);
    await page.locator('#job-detail-actions [data-action="cancel"]').click();
    await expect(page.locator("#job-detail-content")).toContainText("已取消");
    await page.locator('#job-detail-actions [data-action="delete"]').click();
    await expect(async () => {
      await page.getByRole("button", { name: "确认删除", exact: true }).click();
      await expect(page.locator("#empty-create")).toBeVisible({
        timeout: 1000,
      });
    }).toPass({ timeout: 10000 });
    assert.deepEqual((await getJson("/api/jobs")).jobs, []);

    delay = false;
    const completedId = (
      await (await postJson("/api/jobs/selection", sel)).json()
    ).jobs[0].id;
    await expect
      .poll(async () => (await getJson(`/api/jobs/${completedId}`)).status)
      .toBe("completed");
    assert(
      (
        await (await fetch(`${origin}/api/jobs/${completedId}/result`)).text()
      ).includes("已翻译"),
    );
    assert.equal(seen.at(-1).model, "test-chat");
    assert.equal(seen.at(-1).messages[0].role, "system");
    assert.equal(seen.at(-1).max_tokens, 1024);

    const docx = Buffer.from(
      "UEsDBBQAAAAAAAAAIQAVlbo5oQAAAKEAAAARAAAAd29yZC9kb2N1bWVudC54bWw8dzpkb2N1bWVudCB4bWxuczp3PSJodHRwOi8vc2NoZW1hcy5vcGVueG1sZm9ybWF0cy5vcmcvd29yZHByb2Nlc3NpbmdtbC8yMDA2L21haW4iPjx3OmJvZHk+PHc6cD48dzpyPjx3OnQ+SGVsbG8gZnJvbSBET0NYPC93OnQ+PC93OnI+PC93OnA+PC93OmJvZHk+PC93OmRvY3VtZW50PlBLAQIUAxQAAAAAAAAAIQAVlbo5oQAAAKEAAAARAAAAAAAAAAAAAACAAQAAAAB3b3JkL2RvY3VtZW50LnhtbFBLBQYAAAAAAQABAD8AAADQAAAAAAA=",
      "base64",
    );
    await fs.writeFile(path.join(userDocs, "smoke.docx"), docx);
    const form = new FormData();
    Object.entries({
      model_id: modelId,
      target: "中文",
      mode: "replace",
    }).forEach(([k, v]) => form.set(k, v));
    form.set("file", new Blob([docx]), "uploaded.docx");
    const upId = (
      await (
        await fetch(`${origin}/api/jobs`, { method: "POST", body: form })
      ).json()
    ).id;
    const docxSel = {
      sources: [{ storage: "documents", path: "smoke.docx" }],
      save_strategy: "sibling_suffix",
      model_id: modelId,
      target: "中文",
      mode: "replace",
    };
    const prev = await (
      await postJson("/api/jobs/selection/preview", docxSel)
    ).json();
    assert.equal(prev.eligible_count, 1);
    assert.equal(prev.skipped_incompatible, 0);
    const mId = (await (await postJson("/api/jobs/selection", docxSel)).json())
      .jobs[0].id;
    for (const id of [upId, mId]) {
      await expect
        .poll(async () => (await getJson(`/api/jobs/${id}`)).status)
        .toBe("completed");
      const out = Buffer.from(
        await (await fetch(`${origin}/api/jobs/${id}/result`)).arrayBuffer(),
      );
      assert.equal(out.subarray(0, 4).toString("hex"), "504b0304");
      assert(
        out.includes(Buffer.from("已翻译")) &&
          !out.includes(Buffer.from("Hello from DOCX")),
      );
      if (id === mId)
        assert.deepEqual(
          out,
          await fs.readFile(path.join(userDocs, "smoke.translated.docx")),
        );
    }
    assert.deepEqual(errs, []);
  } finally {
    if (child.exitCode === null && !spawnErr) {
      child.kill("SIGTERM");
      await once(child, "exit");
    }
    timers.forEach(clearTimeout);
    inference.closeAllConnections();
    await new Promise((r) => inference.close(r));
    await fs.rm(root, { recursive: true, force: true });
  }
});
