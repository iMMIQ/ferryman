import { access, readdir, readFile } from "node:fs/promises";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const REQUIRED_DOCS = [
  "README.md",
  "README.zh-CN.md",
  "README.ja.md",
  "CHANGELOG.md",
  "docs/cli.md",
  "docs/formats.md",
  "docs/deployment.md",
  "docs/packaging.md",
  "docs/development.md",
];
export const EVERGREEN_DOCS = REQUIRED_DOCS.filter((p) => p !== "CHANGELOG.md");
export const BANNED_LEGACY_PATTERNS = [
  { label: "--preset", pattern: /(^|[\s`'"(])--preset\b/ },
  { label: "--serve", pattern: /(^|[\s`'"(])--serve\b/ },
  { label: "ferryman-agent", pattern: /\bferryman-agent\b/ },
  { label: "Dockerfile.web", pattern: /\bDockerfile\.web\b/ },
  { label: "strip-ansi-escapes", pattern: /\bstrip-ansi-escapes\b/ },
  { label: "rustix", pattern: /\brustix\b/ },
];
const NON_RUNTIME_ENV_VARS = new Set([
  "FERRYMAN_TYPES_DIR",
  "FERRYMAN_PDF_PROBE",
  "FERRYMAN_PDF_TEST_OUTPUT",
]);

export function extractLocalLinks(md) {
  const cleaned = md
    .replace(/^```[\s\S]*?^```/gm, "")
    .replace(/^~~~[\s\S]*?^~~~/gm, "")
    .replace(/`[^`\n]*`/g, "");
  const out = [];
  for (const m of cleaned.matchAll(
    /!?\[[^\]]*\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g,
  )) {
    const raw = m[1].replace(/^<|>$/g, "");
    if (!raw || raw.startsWith("#") || /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(raw))
      continue;
    const t = raw.split("#")[0].split("?")[0];
    if (t) out.push(t);
  }
  return out;
}

export function extractCliFlags(src) {
  const m = /struct\s+Cli\s*\{([\s\S]*?)^\}/m.exec(src);
  if (!m) throw new Error("Could not locate `struct Cli` in CLI source");
  const flags = [];
  let sawArg = false;
  let explicit = null;
  for (const line of m[1].split("\n")) {
    const t = line.trim();
    if (t.startsWith("#[arg(")) {
      sawArg = true;
      const c = /long\s*=\s*"([^"]+)"/.exec(t);
      if (c) explicit = c[1];
    } else if (sawArg && t && !t.startsWith("//")) {
      const f = /^([a-z_][a-z0-9_]*)\s*:/.exec(t);
      if (f) {
        flags.push(`--${explicit ?? f[1].replaceAll("_", "-")}`);
        sawArg = false;
        explicit = null;
      }
    }
  }
  return flags;
}

export function stripTestModule(src) {
  let out = "";
  let cur = 0;
  for (const m of src.matchAll(
    /#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+[a-zA-Z0-9_]+\s*\{/g,
  )) {
    const start = m.index ?? 0;
    if (start < cur) continue;
    out += src.slice(cur, start);
    let depth = 0;
    let i = start + m[0].length - 1;
    for (; i < src.length; i++) {
      if (src[i] === "{") depth++;
      else if (src[i] === "}" && --depth === 0) {
        i++;
        break;
      }
    }
    cur = i;
  }
  return out + src.slice(cur);
}

export function extractRuntimeEnvVars(src) {
  const vars = new Set();
  for (const m of stripTestModule(src).matchAll(
    /env::var(?:_os)?\s*\(\s*"(FERRYMAN_[A-Z0-9_]+)"/g,
  )) {
    if (!NON_RUNTIME_ENV_VARS.has(m[1])) vars.add(m[1]);
  }
  return [...vars].toSorted();
}

export function findLegacyReferences(md) {
  return BANNED_LEGACY_PATTERNS.filter((x) => x.pattern.test(md)).map(
    (x) => x.label,
  );
}

async function listRustFiles(dir) {
  const out = [];
  for (const e of await readdir(dir, { withFileTypes: true })) {
    const full = join(dir, e.name);
    if (e.isDirectory() && e.name !== "tests")
      out.push(...(await listRustFiles(full)));
    else if (
      e.isFile() &&
      e.name.endsWith(".rs") &&
      !["tests.rs", "regression_tests.rs"].includes(e.name)
    )
      out.push(full);
  }
  return out;
}

const exists = (p) =>
  access(p).then(
    () => true,
    () => false,
  );

export async function checkDocs(repoRoot = process.cwd()) {
  const failures = [];
  const docs = new Map();
  for (const rel of REQUIRED_DOCS) {
    const full = join(repoRoot, rel);
    if (await exists(full)) docs.set(rel, await readFile(full, "utf8"));
    else failures.push(`Missing required documentation file: ${rel}`);
  }
  for (const [rel, md] of docs) {
    for (const target of extractLocalLinks(md)) {
      const resolved = resolve(dirname(join(repoRoot, rel)), target);
      if (!(await exists(resolved)))
        failures.push(
          `${rel}: broken local link -> ${target} (${relative(repoRoot, resolved)})`,
        );
    }
  }
  for (const rel of EVERGREEN_DOCS) {
    for (const leg of findLegacyReferences(docs.get(rel) ?? ""))
      failures.push(`${rel}: stale legacy reference "${leg}"`);
  }
  const flags = extractCliFlags(
    await readFile(join(repoRoot, "crates/ferryman-cli/src/main.rs"), "utf8"),
  );
  for (const f of flags)
    if (!(docs.get("docs/cli.md") ?? "").includes(f))
      failures.push(`docs/cli.md: missing CLI flag ${f}`);
  const envVars = new Set();
  for (const file of await listRustFiles(join(repoRoot, "crates"))) {
    for (const v of extractRuntimeEnvVars(await readFile(file, "utf8")))
      envVars.add(v);
  }
  const corpus = ["docs/cli.md", "docs/deployment.md", "docs/packaging.md"]
    .map((k) => docs.get(k) ?? "")
    .join("\n");
  for (const v of [...envVars].toSorted())
    if (!corpus.includes(v))
      failures.push(
        `Missing documentation for runtime environment variable ${v}`,
      );
  return {
    failures,
    checkedDocs: docs.size,
    checkedFlags: flags.length,
    checkedEnvVars: envVars.size,
  };
}

if (resolve(process.argv[1] ?? "") === fileURLToPath(import.meta.url)) {
  const res = await checkDocs();
  if (res.failures.length) {
    res.failures.forEach((f) => console.error(`ERROR: ${f}`));
    process.exit(1);
  }
  console.log(
    `Documentation check passed (${res.checkedDocs} docs, ${res.checkedFlags} CLI flags, ${res.checkedEnvVars} env vars).`,
  );
}
