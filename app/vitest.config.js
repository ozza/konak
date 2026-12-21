// Unit tests of the panel's pure logic (`npm test`). No SvelteKit plugin: `#lib` comes from package.json "imports".
import { defineConfig } from "vitest/config";

export default defineConfig({
  test: {
    include: ["src/**/*.test.ts"],
    environment: "node",
    setupFiles: ["./scripts/vitest-setup.js"],
  },
});
