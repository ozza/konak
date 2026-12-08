// Unit tests of the panel's pure logic (`npm test`). No SvelteKit plugin: only `$lib` is needed.
import { defineConfig } from "vitest/config";
import { fileURLToPath } from "node:url";

export default defineConfig({
  resolve: { alias: { $lib: fileURLToPath(new URL("./src/lib", import.meta.url)) } },
  test: {
    include: ["src/**/*.test.ts"],
    environment: "node",
    setupFiles: ["./scripts/vitest-setup.js"],
  },
});
