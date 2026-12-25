import { DevToolsVite } from "@effect/ui-devtools/node"
import { defineConfig } from "vite"

/** `fleet ui` owns `/api` (snapshot + SSE) and serves `dist/` in production. */
const proxy = {
  "/api": { target: "http://127.0.0.1:4173", changeOrigin: true }
}

export default defineConfig({
  plugins: [
    // Effect UI DevTools; only active during `vite dev`.
    DevToolsVite.plugin({ overlay: { position: "BottomLeft" } })
  ],
  // `vite preview` defaults to 4173, which belongs to `fleet ui`.
  server: { port: 5173, proxy },
  preview: { port: 5174, proxy },
  build: { target: "es2023" }
})
