import { build } from "vite";
import react from "@vitejs/plugin-react";

const isDebug = Boolean(process.env.TAURI_ENV_DEBUG);
const isWindows =
  process.env.TAURI_ENV_PLATFORM === "windows" || process.platform === "win32";

// Programmatic Vite build avoids Vite's esbuild config bundler stripping leading
// backslashes on Windows WSL/UNC symlinked workspaces (e.g. \\wsl.localhost\...).
await build({
  configFile: false,
  root: process.cwd(),
  plugins: [react()],
  envPrefix: ["VITE_", "TAURI_ENV_*"],
  resolve: {
    preserveSymlinks: true,
  },
  build: {
    target: isWindows ? "chrome105" : "safari13",
    minify: !isDebug ? "esbuild" : false,
    sourcemap: isDebug,
  },
});
