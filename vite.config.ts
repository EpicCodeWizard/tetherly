import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

const host = process.env.TAURI_DEV_HOST;
const debug = !!process.env.TAURI_ENV_DEBUG;

export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host ? { protocol: "ws", host, port: 1421 } : undefined,
    watch: { ignored: ["**/src-tauri/**"] },
  },
  envPrefix: ["VITE_", "TAURI_ENV_"],
  // imported JSON (en.json) parses as one JSON.parse string, faster than an object literal
  json: { stringify: true },
  build: {
    target: "chrome120",
    sourcemap: debug,
    minify: !debug,
    modulePreload: { polyfill: false },
    reportCompressedSize: false,
  },
});
