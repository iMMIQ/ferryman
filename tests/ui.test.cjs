const { test, expect } = require("@playwright/test");
const assert = require("node:assert/strict");
const fs = require("node:fs/promises");
const path = require("node:path");

const shotDir = process.env.UI_SCREENSHOT_DIR;
test.beforeAll(async () => shotDir && fs.mkdir(shotDir, { recursive: true }));

const makeJobs = () =>
  [
    {
      id: "one",
      filename:
        "The Design of Everyday Things — Revised and Expanded Edition.epub",
      status: "translating",
      total: 420,
      completed: 148,
      translated: 148,
      failed_segments: 0,
    },
    {
      id: "two",
      filename: "季度财务分析报告与附录.docx",
      status: "completed",
      total: 100,
      completed: 100,
      translated: 96,
      failed_segments: 4,
      result_available: true,
    },
    {
      id: "three",
      filename: "字幕合集 — 第三集.srt",
      status: "failed",
      total: 120,
      completed: 8,
      translated: 8,
      failed_segments: 1,
      error: "连接推理服务失败：请求超时，请检查算力舱连接后重试。",
    },
  ].map((j) => ({
    ...j,
    target: "中文",
    mode: "bilingual",
    created_at: 1789990000,
    source_path: "研究资料/" + j.filename,
    source_storage: "documents",
  }));

const catalogue = () => ({
  discovery_enabled: true,
  partial: false,
  warnings: [],
  models: [
    [
      "index-translate-2b",
      "index-translate-2b",
      "index_translate",
      "translation",
      128,
      128,
    ],
    [
      "index-translate-35b",
      "index-translate-35b",
      "index_translate",
      "translation",
      64,
      64,
    ],
    ["general-chat", "通用聊天模型", "generic", "chat", 0, null],
  ].map(([id, name, adapter, category, concurrency, server_max_active]) => ({
    target: {
      id,
      name,
      model_id: id,
      base_url: "http://models.test/v1",
      adapter,
      context_length: 2048,
      max_output_tokens: 768,
      concurrency,
    },
    source: "discovered",
    category,
    available: true,
    deployment_status: "succeeded",
    runtime_status: "unknown",
    devices: ["AI Pod"],
    has_api_key: false,
    server_max_active,
  })),
});

async function withPage(
  page,
  fn,
  vp = { width: 1440, height: 1000 },
  init = {},
) {
  const s = {
    jobs: makeJobs(),
    offline: false,
    modelsOffline: false,
    posts: [],
    delayUpload: false,
    maxUploadBytes: 512 * 1024 * 1024,
    catalogue: catalogue(),
    ...init,
  };
  await page.setViewportSize(vp);
  page.setDefaultTimeout(10000);
  const errs = [];
  page.on("pageerror", (e) => errs.push(e.message));
  await page.route("**/api/**", async (route) => {
    const req = route.request();
    const u = new URL(req.url());
    if (s.offline || (s.modelsOffline && u.pathname === "/api/models"))
      return route.fulfill({ status: 503, json: { error: "测试连接中断" } });
    let data = {};
    if (req.method() === "POST") {
      s.posts.push({ path: u.pathname, body: req.postData() });
      if (u.pathname === "/api/jobs/selection/preview")
        data = {
          eligible_count: 1,
          files: [
            {
              source_path: "Books/book.txt",
              source_storage: "documents",
              save_path: "Books/book.txt",
              save_storage: "documents",
              overwrite: true,
              skip_reason: null,
            },
            {
              source_path: "Books/already.translated.txt",
              save_path: "Books/already.translated.txt",
              overwrite: true,
              skip_reason: "已生成的译文，不重复翻译",
            },
          ],
        };
      else if (u.pathname === "/api/models/discover") data = s.catalogue;
      else if (u.pathname === "/api/jobs/selection") {
        if (s.failSelection) return route.abort("failed");
        data = { jobs: [{ id: "created" }], skipped_generated: 1 };
      } else if (u.pathname === "/api/jobs") {
        if (s.invalidUpload)
          return route.fulfill({
            status: 200,
            contentType: "text/html",
            body: "<html>login</html>",
          });
        if (s.delayUpload) await new Promise((r) => setTimeout(r, 700));
        data = {
          ...makeJobs()[0],
          id: `uploaded-${s.posts.length}`,
          filename: "新上传文档.txt",
          status: "queued",
        };
        s.jobs.unshift(data);
      } else if (u.pathname.endsWith("/retry")) {
        if (s.delayMutation) await new Promise((r) => setTimeout(r, 800));
        const j = s.jobs.find((x) => u.pathname.includes(x.id));
        if (j) j.status = "queued";
      }
    } else if (u.pathname === "/api/config")
      data = { max_upload_bytes: s.maxUploadBytes };
    else if (u.pathname === "/api/jobs/active")
      data = {
        jobs: s.jobs.filter((j) =>
          ["queued", "translating"].includes(j.status),
        ),
      };
    else if (u.pathname === "/api/jobs") {
      const p = u.searchParams.get("phase");
      const q = (u.searchParams.get("q") || "").trim().toLowerCase();
      const matched = s.jobs.filter(
        (j) => !q || j.filename.toLowerCase().includes(q),
      );
      const counts = {
        all: matched.length,
        queued: matched.filter((j) => j.status === "queued").length,
        in_progress: matched.filter((j) =>
          ["starting_model", "translating", "writing"].includes(j.status),
        ).length,
        completed: matched.filter(
          (j) => j.status === "completed" && !j.failed_segments,
        ).length,
        partial: matched.filter(
          (j) => j.status === "completed" && j.failed_segments > 0,
        ).length,
        cancelled: matched.filter((j) => j.status === "cancelled").length,
        failed: matched.filter((j) => j.status === "failed").length,
      };
      const list = matched.filter(
        (j) =>
          !p ||
          (p === "in_progress"
            ? ["starting_model", "translating", "writing"].includes(j.status)
            : p === "partial"
              ? j.status === "completed" && j.failed_segments > 0
              : p === "completed"
                ? j.status === "completed" && !j.failed_segments
                : j.status === p),
      );
      data = {
        jobs: s.listLimit ? list.slice(0, s.listLimit) : list,
        total: list.length,
        counts,
        next_cursor: null,
      };
    } else if (/^\/api\/jobs\/[^/]+$/.test(u.pathname))
      data = s.jobs.find((j) => j.id === u.pathname.split("/").at(-1)) || {};
    else if (u.pathname === "/api/models") data = s.catalogue;
    else if (u.pathname === "/api/documents")
      data = {
        path: "",
        parent: null,
        entries: [
          { name: "Books", path: "Books", kind: "directory", supported: false },
          {
            name: "manual.docx",
            path: "manual.docx",
            kind: "file",
            supported: true,
            size: 1024,
          },
        ],
      };
    try {
      await route.fulfill({ json: data });
    } catch (e) {
      if (!s.delayUpload) throw e;
    }
  });
  await page.goto("/");
  await expect(page.locator("#translation-preset option")).toHaveCount(
    s.catalogue.models.length + 1,
  );
  await fn(page, s, (sel) => page.locator(sel));
  assert.deepEqual(errs, []);
}

const shot = (page, name) =>
  shotDir && page.screenshot({ path: path.join(shotDir, `${name}.png`) });
const txt = (name, body = "x") => ({
  name,
  mimeType: "text/plain",
  buffer: Buffer.from(body),
});
async function pickBooks(page, $) {
  await $("label.segment").filter({ hasText: "文稿与网盘" }).click();
  await $("#source-directory").click();
  await $('.folder-checkbox[data-entry-select="Books"]').click();
  await $("#select-current-folder").click();
}

test("composer collapses drop zone, restores focus after removal, and exposes settings", ({
  page,
}) =>
  withPage(page, async (page, _, $) => {
    await expect(
      page.getByRole("button", { name: "模型与 API", exact: true }),
    ).toHaveCount(1);
    await expect($(".jobs-workspace")).not.toBeVisible();
    await $('input[name="mode"][value="replace"]').check();
    await $("#file-input").setInputFiles([
      txt("first.epub"),
      txt("second.docx"),
    ]);
    await expect($("#drop-zone")).toHaveCount(0);
    await page
      .getByRole("button", { name: "移除 first.epub", exact: true })
      .focus();
    await page.keyboard.press("Enter");
    await expect($("#upload-list li")).toHaveCount(1);
    await expect(
      page.getByRole("button", { name: "移除 second.docx", exact: true }),
    ).toBeFocused();
    await page.keyboard.press("Enter");
    await expect($("#add-files")).toBeFocused();
    await expect($("#drop-zone")).toBeVisible();
    await $(".settings > summary").click();
    await expect($("#save-directory")).toBeVisible();
  }));

test("dialogs trap focus, honor reduced motion, and restore opener on Escape", ({
  page,
}) =>
  withPage(page, async (page, _, $) => {
    await page.emulateMedia({ reducedMotion: "no-preference" });
    await $("#models-open").click();
    await expect($("#models-workspace")).toBeVisible();
    await $("#add-custom-model").click();
    const d = $("#model-dialog");
    await expect(d).toBeVisible();
    assert.equal(
      await d.evaluate((el) => getComputedStyle(el).animationName),
      "drawer-enter",
    );
    await page.emulateMedia({ reducedMotion: "reduce" });
    assert.equal(
      await d.evaluate((el) => getComputedStyle(el).animationName),
      "none",
    );
    for (let i = 0; i < 18; i++) {
      await page.keyboard.press("Tab");
      assert.equal(
        await page.evaluate(
          () => !!document.activeElement.closest("#model-dialog"),
        ),
        true,
      );
    }
    await page.keyboard.press("Escape");
    await expect(d).toHaveCount(0);
    await expect($("#add-custom-model")).toBeFocused();
    await $('button[data-workspace="jobs"]').click();
    await $('button[data-workspace="create"]').click();
    assert.equal(await $(".submit-panel").evaluate((el) => el.inert), false);
    await expect($("#target-language")).toBeEditable();
  }));

test("filtered task leaving list transfers focus before exit", ({ page }) =>
  withPage(page, async (page, s, $) => {
    await $('button[data-workspace="jobs"]').click();
    await $('[data-job-phase="in_progress"]').click();
    await expect($("#jobs-body tr")).toHaveCount(1);
    await $('tr[data-id="one"] [data-action="cancel"]').focus();
    Object.assign(s.jobs[0], {
      status: "completed",
      translated: s.jobs[0].total,
    });
    await expect($("#jobs-body tr")).toHaveCount(0);
    await expect($("#refresh-jobs")).toBeFocused();
  }));

test("partial status, stable focus during progress, details and retry", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    await $('button[data-workspace="jobs"]').click();
    await expect($('tr[data-id="two"] .status-chip')).toHaveText("部分完成");
    assert.equal(
      await $('tr[data-id="two"] [role="progressbar"]').evaluate(
        (e) =>
          +e.getAttribute("aria-valuenow") / +e.getAttribute("aria-valuemax"),
      ),
      0.96,
    );
    await $('tr[data-id="one"] [data-action="cancel"]').focus();
    await page.evaluate(() => (window._btn = document.activeElement));
    s.jobs[0].translated = 150;
    await page.waitForFunction(() =>
      document
        .querySelector('tr[data-id="one"] .progress-label')
        ?.textContent.includes("150"),
    );
    assert.equal(
      await page.evaluate(
        () => document.activeElement === window._btn && window._btn.isConnected,
      ),
      true,
    );
    await shot(page, "desktop-workspace");
    await $('tr[data-id="two"] .file-title').click();
    await expect($("#job-detail-content")).toContainText(
      /季度财务分析报告与附录.docx/,
    );
    await $('#job-detail-actions [data-action="retry"]').click();
    assert(s.posts.some((p) => p.path === "/api/jobs/two/retry"));
  }));

test("job mutations share pending state and keep action errors local", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    s.delayMutation = true;
    await $('button[data-workspace="jobs"]').click();
    const row = $('tr[data-id="two"]');
    await row.locator('[data-action="retry"]').click();
    await row.locator(".file-title").click();
    const btn = $('#job-detail-actions [data-action="retry"]');
    await expect(btn).toBeDisabled();
    await btn.dispatchEvent("click");
    await page.waitForTimeout(100);
    assert.equal(
      s.posts.filter((p) => p.path === "/api/jobs/two/retry").length,
      1,
    );
    await page.waitForFunction(
      () =>
        !document.querySelector('#job-detail-actions [data-action="retry"]'),
    );
    await page.keyboard.press("Escape");
    await page.route("**/api/jobs/three/retry", (r) =>
      r.fulfill({ status: 409, json: { error: "任务正在停止，请稍后重试" } }),
    );
    await $('tr[data-id="three"] [data-action="retry"]').click();
    await expect($('tr[data-id="three"]')).toContainText(/正在停止/);
    await expect($("#jobs-error")).toHaveCount(0);
    await expect($("#jobs-body tr")).toHaveCount(3);
  }));

test("offline errors persist without false empty history and recover", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    await $('button[data-workspace="jobs"]').click();
    await $('tr[data-id="one"]').waitFor();
    s.offline = true;
    await $("#refresh-jobs").click();
    await expect($("#jobs-error")).toBeVisible();
    await expect($('tr[data-id="one"]')).toBeVisible();
    await page.reload();
    await $('button[data-workspace="jobs"]').click();
    await $("#jobs-error").waitFor();
    await expect($("#empty-state")).not.toBeVisible();
    s.offline = false;
    await $("#retry-jobs").click();
    await page.waitForFunction(() => !document.querySelector("#jobs-error"));
  }));

test("empty state hides pagination and offers creation", ({ page }) =>
  withPage(
    page,
    async (page, _, $) => {
      await $('button[data-workspace="jobs"]').click();
      await $("#empty-create").waitFor();
      await expect($(".jobs-pagination")).not.toBeVisible();
    },
    undefined,
    { jobs: [] },
  ));

test("responsive layouts keep drafts and submit reachable without overflow", ({
  page,
}) =>
  withPage(page, async (page, _, $) => {
    await $("#file-input").setInputFiles([
      txt("Designing Interfaces.epub"),
      txt("产品研究.txt"),
    ]);
    await $("#target-language").fill("日语");
    await $("#translation-preset").selectOption("index-translate-35b");
    await $('button[data-workspace="jobs"]').click();
    await $('[data-job-phase="failed"]').click();
    await expect($("#jobs-body tr")).toHaveCount(1);
    await $('button[data-workspace="create"]').click();
    await expect($("#upload-list li")).toHaveCount(2);
    await expect($("#target-language")).toHaveValue("日语");
    for (const vp of [
      { width: 900, height: 900 },
      { width: 390, height: 844 },
      { width: 360, height: 740 },
    ]) {
      await page.setViewportSize(vp);
      assert.equal(
        await page.evaluate(() => document.documentElement.scrollWidth),
        vp.width,
      );
    }
    await page.setViewportSize({ width: 390, height: 844 });
    const [sub, nav] = await Promise.all([
      $("#submit-job").boundingBox(),
      $(".workspace-tabs").boundingBox(),
    ]);
    assert(sub.y >= 0 && sub.y + sub.height <= nav.y);
    await $('button[data-workspace="jobs"]').click();
    await expect($(".jobs-section")).toBeVisible();
    await expect($("#submit-job")).not.toBeVisible();
    await page.setViewportSize({ width: 390, height: 420 });
    await $('button[data-workspace="create"]').click();
    await $("#target-language").fill("英语");
    await expect($("#target-language")).toHaveValue("英语");
  }));

test("multi-file validation, drag-drop size check, upload preview and invalid response safety", ({
  page,
}) =>
  withPage(
    page,
    async (page, s, $) => {
      await page.evaluate(() => {
        const dt = new DataTransfer();
        ["one.txt", "two.md", "large.txt"].forEach((n, i) =>
          dt.items.add(new File([i === 2 ? "too large" : "ok"], n)),
        );
        document
          .querySelector("#drop-zone")
          .dispatchEvent(
            new DragEvent("drop", { dataTransfer: dt, bubbles: true }),
          );
      });
      await expect($("#upload-list li")).toHaveCount(2);
      await expect($("#upload-validation")).toContainText(/large.txt.*超过/);
      await $("#file-input").setInputFiles([txt("bad.exe")]);
      await expect($("#upload-validation")).toContainText(/不支持/);
      await $('input[name="mode"][value="replace"]').check();
      s.invalidUpload = true;
      await $("#submit-job").click();
      await expect($("#submission-error")).toContainText("有效的任务记录");
      await expect($("#upload-list li")).toHaveCount(2);
      s.invalidUpload = false;
      await $("#submit-job").click();
      await page.waitForFunction(
        () => !document.querySelector("#submit-job").disabled,
      );
      const uploads = s.posts.filter((p) => p.path === "/api/jobs").slice(-2);
      for (const u of uploads)
        assert.match(u.body, /name="mode"\r\n\r\nreplace/);
      await expect($(".submission-success")).toContainText("已加入 2 个任务");
      await expect($("tr.new-job")).toHaveCount(2);
    },
    undefined,
    { maxUploadBytes: 4 },
  ));

test("cancel upload retains unsubmitted files", ({ page }) =>
  withPage(page, async (page, s, $) => {
    s.delayUpload = true;
    await $("#file-input").setInputFiles(txt("keep.txt", "keep"));
    await $("#submit-job").click();
    await $("#cancel-upload").click();
    await page.waitForFunction(
      () => !document.querySelector("#submit-job").disabled,
    );
    await expect($("#upload-list li")).toHaveCount(1);
    await expect($("#submission-error")).toContainText(/取消|停止/);
  }));

test("mounted preview requires overwrite acknowledgement and locks/cancels draft", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    await pickBooks(page, $);
    await $('input[name="mode"][value="replace"]').check();
    await $("label.segment").filter({ hasText: "覆盖原文件" }).click();
    await $("#submit-job").click();
    await expect($("#submission-files")).toContainText(/已生成的译文/);
    await expect($("#confirm-submit")).toBeDisabled();
    await $("#confirm-overwrite").check();
    await $("#confirm-submit").click();
    await page.waitForFunction(
      () => !document.querySelector("#submit-job").disabled,
    );
    assert.equal(
      s.posts.filter((p) => p.path === "/api/jobs/selection").length,
      1,
    );
  }));

test("preview locks draft, supports cancel, and refreshes snapshot", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    await pickBooks(page, $);
    await page.route("**/api/jobs/selection/preview", async (r) => {
      await new Promise((t) => setTimeout(t, 250));
      try {
        await r.fulfill({
          json: {
            eligible_count: 1,
            files: [
              {
                source_path: "Books/book.txt",
                source_storage: "documents",
                save_path: "Books/book.bilingual.txt",
                save_storage: "documents",
              },
            ],
          },
        });
      } catch {}
    });
    await $("#target-language").fill("English");
    await $("#submit-job").click();
    await expect($("#target-language")).toBeDisabled();
    await expect($('input[name="source"][value="upload"]')).toBeDisabled();
    await $("#cancel-preview").click();
    await page.waitForTimeout(350);
    await expect($("#submission-dialog")).toHaveCount(0);
    await $("#target-language").fill("日本語");
    await $("#submit-job").click();
    await expect($("#submission-summary")).toContainText(/日本語/);
    await $("#confirm-submit").click();
    await page.waitForFunction(
      () => !document.querySelector("#submit-job").disabled,
    );
    assert.equal(
      JSON.parse(s.posts.find((p) => p.path === "/api/jobs/selection").body)
        .target,
      "日本語",
    );
  }));

test("late directory responses cannot overwrite active storage", ({ page }) =>
  withPage(page, async (page, _, $) => {
    await page.route("**/api/documents?**", async (r) => {
      const st = new URL(r.request().url()).searchParams.get("storage");
      await new Promise((t) => setTimeout(t, st === "documents" ? 300 : 10));
      try {
        await r.fulfill({
          json: {
            path: st === "documents" ? "OLD_DOCS" : "NEW_REMOTE",
            parent: "",
            entries: [],
          },
        });
      } catch {}
    });
    await $("label.segment").filter({ hasText: "文稿与网盘" }).click();
    await $("#source-directory").click();
    await $('[data-folder-storage="remote_fs"]').click();
    await page.waitForFunction(() =>
      document
        .querySelector("#folder-current-path")
        .textContent.includes("NEW_REMOTE"),
    );
    await page.waitForTimeout(400);
    await expect($("#folder-current-path")).toContainText(
      /网盘挂载.*NEW_REMOTE/,
    );
    await expect($("#folder-dialog")).not.toContainText(/OLD_DOCS/);
  }));

test("models workspace displays concurrency, discovery errors, presets, and custom API CRUD", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    await $("#models-open").click();
    await expect($("#models-workspace")).toBeVisible();
    await $(".model-details").first().locator("summary").click();
    await expect(
      $(".model-details").first().locator('dt:has-text("服务端并发上限") + dd'),
    ).toHaveText("128");
    await $(".model-details").last().locator("summary").click();
    await expect(
      $(".model-details").last().locator('dt:has-text("服务端并发上限") + dd'),
    ).toHaveText("未知");
    await $("#discover-models").click();
    await expect
      .poll(
        () => s.posts.filter((p) => p.path === "/api/models/discover").length,
      )
      .toBeGreaterThan(0);
    let saved;
    await page.route("**/api/models/probe", (r) =>
      r.fulfill({
        json: { models: ["my-chat", "alt-chat"], context_length: 4096 },
      }),
    );
    await page.route("**/api/models", (r) =>
      r.request().method() === "POST"
        ? ((saved = r.request().postDataJSON()), r.fulfill({ json: {} }))
        : r.fulfill({ json: s.catalogue }),
    );
    await $("#add-custom-model").click();
    await expect($(".provider-presets button")).toHaveCount(4);
    await expect($(".provider-presets")).not.toContainText(
      /Ollama|Index-Translate/,
    );
    await $(".provider-presets button").filter({ hasText: "DeepSeek" }).click();
    await expect($('[name="api_base_url"]')).toHaveValue(
      "https://api.deepseek.com/v1",
    );
    await $('[name="api_base_url"]').fill("https://example.test/v1");
    await $('[name="api_key"]').fill("test-key");
    await $("#read-api-models").click();
    await expect($('[name="api_model_id"]')).toHaveValue("my-chat");
    await expect($('[name="api_context"]')).toHaveValue("4096");
    await expect($(".probe-chips button")).toHaveCount(2);
    await $('[name="api_name"]').fill("自定义聊天模型");
    await page.getByRole("button", { name: "保存 API", exact: true }).click();
    await expect($("#custom-api-form")).toHaveCount(0);
    assert.equal(saved.api_key, "test-key");
    assert.equal(saved.max_output_tokens, 2048);
    await page.route("**/api/models/discover", (r) =>
      r.fulfill({ status: 502, json: { error: "尚未获得微服用户授权" } }),
    );
    await $("#discover-models").click();
    await expect($("#models-workspace")).toContainText("尚未获得微服用户授权");
  }));

test("standalone model manager hides discovery controls", ({ page }) =>
  withPage(
    page,
    async (page, s, $) => {
      await $("#models-open").click();
      await expect($("#discover-models")).toHaveCount(0);
      await expect($("#models-workspace")).toContainText("暂无模型");
      assert.equal(
        s.posts.filter((p) => p.path === "/api/models/discover").length,
        0,
      );
    },
    undefined,
    {
      catalogue: {
        discovery_enabled: false,
        models: [],
        partial: false,
        warnings: [],
      },
    },
  ));

test("history reconciles missed jobs and details poll outside page 1", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    await $('button[data-workspace="jobs"]').click();
    await expect($('tr[data-id="one"] .status-chip')).toHaveText("翻译中");
    s.jobs.unshift({
      ...makeJobs()[1],
      id: "instant",
      filename: "instant.txt",
      failed_segments: 0,
    });
    await expect($('tr[data-id="instant"]')).toBeVisible({ timeout: 15000 });
    await $('tr[data-id="one"] .file-title').click();
    const old = s.jobs.find((j) => j.id === "one");
    Object.assign(old, {
      status: "completed",
      translated: old.total,
      completed: old.total,
      result_available: true,
    });
    s.listLimit = 1;
    await expect($("#job-detail-content")).toContainText("已完成");
    await expect($("#job-detail-actions .download-action")).toBeVisible();
  }));

test("mounted retries preserve idempotency key across unrelated uploads", ({
  page,
}) =>
  withPage(page, async (page, s, $) => {
    await pickBooks(page, $);
    await $("label.segment").filter({ hasText: "覆盖原文件" }).click();
    s.failSelection = true;
    await $("#submit-job").click();
    await $("#confirm-overwrite").check();
    await $("#confirm-submit").click();
    await expect($("#submission-error")).toContainText("原提交结果");
    await $("label.segment").filter({ hasText: "上传文件" }).click();
    await $("#file-input").setInputFiles(txt("unrelated.txt", "u"));
    await $("#submit-job").click();
    await expect($(".submission-success")).toContainText("已加入 1 个任务");
    await $('button[data-workspace="create"]').click();
    await $("label.segment").filter({ hasText: "文稿与网盘" }).click();
    s.failSelection = false;
    await $("#submit-job").click();
    await $("#confirm-overwrite").check();
    await $("#confirm-submit").click();
    await page.waitForFunction(
      () => !document.querySelector("#submit-job").disabled,
    );
    const reqs = s.posts
      .filter((p) => p.path === "/api/jobs/selection")
      .map((p) => JSON.parse(p.body));
    assert.equal(reqs.length, 2);
    assert(reqs[0].request_id && reqs[0].request_id === reqs[1].request_id);
  }));

test("theme, locale, URL hash, job search, and phase counts work cleanly", ({
  page,
}) =>
  withPage(page, async (page, _, $) => {
    await $("#theme-toggle").click();
    await $("#theme-toggle").click();
    await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
    await $('[data-locale="en"]').click();
    await expect($("#workspace-title")).toHaveText("New Translation");
    await $('[data-locale="ja"]').click();
    await expect($("#workspace-title")).toHaveText("新規翻訳");
    await $('[data-locale="zh-CN"]').click();
    await expect($("#workspace-title")).toHaveText("新建翻译");

    await $('button[data-workspace="jobs"]').click();
    assert.equal(new URL(page.url()).hash, "#jobs");
    await expect($('[data-job-phase="failed"] .filter-count')).toHaveText("1");
    await $("#jobs-search").fill("财务");
    await expect($("#jobs-body tr")).toHaveCount(1);
    await expect($('tr[data-id="two"]')).toBeVisible();
  }));
