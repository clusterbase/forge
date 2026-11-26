import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

export function forgeViteConfig(devServer = process.env.FORGE_DEV_SERVER) {
  return defineConfig({
    build: { license: { fileName: "assets/licenses/bundled-dependencies.md" } },
    plugins: [react(), tailwindcss()],
    resolve: {
      alias: { "@": new URL("./src", import.meta.url).pathname },
    },
    server: {
      proxy: devServer
        ? {
            "/forge.v1": { target: devServer, changeOrigin: true },
            "/app-config.json": { target: devServer, changeOrigin: true },
          }
        : undefined,
    },
    test: {
      environment: "jsdom",
      globals: true,
      setupFiles: "./src/test/setup.ts",
      css: false,
    },
  });
}

export default forgeViteConfig();
