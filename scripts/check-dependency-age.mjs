import { resolve } from "node:path";

export const minimumAgeMs = 7 * 24 * 60 * 60 * 1000;

export function checkPublishedAt(label, publishedAt, cutoff) {
  const timestamp = Date.parse(publishedAt);
  if (!Number.isFinite(timestamp)) {
    throw new Error(
      `${label}: registry did not provide a valid publication date`,
    );
  }
  if (timestamp > cutoff) {
    throw new Error(
      `${label}: published ${publishedAt}, less than seven days ago`,
    );
  }
}

export function registryPath(name) {
  const lower = name.toLowerCase();
  if (lower.length === 1) return `1/${lower}`;
  if (lower.length === 2) return `2/${lower}`;
  if (lower.length === 3) return `3/${lower[0]}/${lower}`;
  return `${lower.slice(0, 2)}/${lower.slice(2, 4)}/${lower}`;
}

const CARGO_INDEX_BASE = (
  process.env.CARGO_INDEX_URL || "https://index.crates.io"
).replace(/\/+$/, "");
const CARGO_API_BASE = (
  process.env.CARGO_API_URL || "https://crates.io/api/v1/crates"
).replace(/\/+$/, "");
const NPM_REGISTRY_BASE = (
  process.env.NPM_REGISTRY_URL || "https://registry.npmjs.org"
).replace(/\/+$/, "");

const FETCH_CONCURRENCY = 20;
const FETCH_TIMEOUT_MS = 60_000;
const FETCH_MAX_ATTEMPTS = 3;

async function fetchText(url) {
  let lastError;
  for (let attempt = 1; attempt <= FETCH_MAX_ATTEMPTS; attempt++) {
    let response;
    try {
      response = await fetch(url, {
        headers: { "user-agent": "ferryman-dependency-audit" },
        redirect: "follow",
        signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
      });
    } catch (error) {
      lastError = error;
      if (attempt < FETCH_MAX_ATTEMPTS) {
        await Bun.sleep(500 * attempt);
      }
      continue;
    }
    if (!response.ok) {
      const retryable = response.status === 429 || response.status >= 500;
      const err = new Error(`${url}: HTTP ${response.status}`);
      if (!retryable) throw err;
      lastError = err;
    } else {
      try {
        return await response.text();
      } catch (error) {
        lastError = error;
      }
    }
    if (attempt < FETCH_MAX_ATTEMPTS) {
      await Bun.sleep(500 * attempt);
    }
  }
  throw lastError instanceof Error
    ? lastError
    : new Error(`${url}: ${String(lastError)}`);
}

export async function checkLocks(now = Date.now()) {
  const cutoff = now - minimumAgeMs;
  if (!Number.isFinite(cutoff)) throw new Error("Invalid audit date");
  const cargo = Bun.TOML.parse(await Bun.file("Cargo.lock").text());
  const bun = Bun.JSONC.parse(await Bun.file("bun.lock").text());
  const groups = new Map();
  const failures = [];
  let count = 0;
  function add(ecosystem, name, version, integrity) {
    const key = `${ecosystem}:${name}`;
    if (!groups.has(key))
      groups.set(key, { ecosystem, name, versions: new Map() });
    groups.get(key).versions.set(version, integrity);
    count++;
  }
  for (const entry of cargo.package) {
    if (!entry.source) continue;
    if (
      entry.source !== "registry+https://github.com/rust-lang/crates.io-index"
    ) {
      throw new Error(`Cannot verify publication date for ${entry.source}`);
    }
    add("cargo", entry.name, entry.version, entry.checksum);
  }
  for (const entry of Object.values(bun.packages)) {
    const match = /^(@[^/]+\/[^@]+|[^@]+)@([0-9][^]*)$/.exec(entry[0]);
    if (!match)
      throw new Error(`Cannot verify publication date for ${entry[0]}`);
    add("bun", match[1], match[2], entry.at(-1));
  }
  const queue = [...groups.values()];
  let completed = 0;
  console.log(
    `Checking ${count} locked dependencies in ${queue.length} registry packages…`,
  );
  await Promise.all(
    Array.from({ length: FETCH_CONCURRENCY }, async () => {
      while (queue.length) {
        const { ecosystem, name, versions } = queue.shift();
        try {
          if (ecosystem === "cargo") {
            const lines = await fetchText(
              `${CARGO_INDEX_BASE}/${registryPath(name)}`,
            );
            const releases = new Map(
              lines
                .trim()
                .split("\n")
                .map((line) => {
                  const entry = JSON.parse(line);
                  return [entry.vers, entry];
                }),
            );
            let dates;
            for (const [version, checksum] of versions) {
              const label = `${name}@${version}`;
              const entry = releases.get(version);
              if (!entry || entry.yanked)
                throw new Error(`${label}: missing or yanked`);
              if (entry.cksum !== checksum)
                throw new Error(`${label}: checksum mismatch`);
              let publishedAt = entry.pubtime;
              if (!publishedAt) {
                dates ??= JSON.parse(
                  await fetchText(`${CARGO_API_BASE}/${name}`),
                );
                publishedAt = dates.versions.find(
                  (release) => release.num === version,
                )?.created_at;
              }
              checkPublishedAt(label, publishedAt, cutoff);
            }
          } else {
            const releases = JSON.parse(
              await fetchText(
                `${NPM_REGISTRY_BASE}/${name.replace("/", "%2f")}`,
              ),
            );
            for (const [version, integrity] of versions) {
              const label = `${name}@${version}`;
              const entry = releases.versions[version];
              if (!entry || entry.dist.integrity !== integrity) {
                throw new Error(`${label}: missing or integrity mismatch`);
              }
              checkPublishedAt(label, releases.time?.[version], cutoff);
            }
          }
        } catch (error) {
          failures.push(`${ecosystem}:${name}: ${error.message}`);
          console.error(failures.at(-1));
        } finally {
          completed++;
          if (completed % 100 === 0)
            console.log(
              `Checked ${completed}/${groups.size} registry packages.`,
            );
        }
      }
    }),
  );
  if (failures.length) throw new Error(failures.toSorted().join("\n"));
  console.log(
    `Verified ${count} locked dependencies: published on or before ${new Date(cutoff).toISOString()}, checksums match registries.`,
  );
}

if (resolve(process.argv[1] ?? "") === import.meta.filename) {
  await checkLocks(process.argv[2] ? Date.parse(process.argv[2]) : Date.now());
}
