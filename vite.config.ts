import { defineConfig, type Plugin } from "vite";
import vue from "@vitejs/plugin-vue";
import { readdir, readFile, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { brotliCompressSync, constants, gzipSync } from "node:zlib";

function precompressAssets(): Plugin {
  let assetsDir = join(process.cwd(), "dist/web/assets");
  return {
    name: "ferryman-precompress-assets",
    apply: "build",
    configResolved(config) {
      assetsDir = resolve(config.root, config.build.outDir, "assets");
    },
    async closeBundle() {
      let entries: string[];
      try {
        entries = await readdir(assetsDir);
      } catch {
        return;
      }
      await Promise.all(
        entries
          .filter((name) => /\.(?:js|css|svg)$/.test(name))
          .map(async (name) => {
            const fullPath = join(assetsDir, name);
            const raw = await readFile(fullPath);
            if (raw.byteLength < 1024) return;
            await Promise.all([
              writeFile(`${fullPath}.gz`, gzipSync(raw, { level: 9 })),
              writeFile(
                `${fullPath}.br`,
                brotliCompressSync(raw, {
                  params: { [constants.BROTLI_PARAM_QUALITY]: 11 },
                }),
              ),
            ]);
          }),
      );
    },
  };
}

export default defineConfig({
  root: "web",
  plugins: [vue(), precompressAssets()],
  build: { outDir: "../dist/web", emptyOutDir: true },
  server: { proxy: { "/api": "http://127.0.0.1:8080" } },
});
