import { fileURLToPath } from "node:url";
import { resolve } from "node:path";
import tailwindcss from "@tailwindcss/vite";
import { defineConfig } from "vite";

const root = fileURLToPath(new URL(".", import.meta.url));

export default defineConfig({
  plugins: [tailwindcss()],
  resolve: { alias: { "@": resolve(root, "src") } },
  build: {
    rollupOptions: {
      input: {
        main: resolve(root, "index.html"),
        originalViewer: resolve(root, "original-viewer.html"),
      },
    },
  },
});
