import { fileURLToPath, URL } from "node:url";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

// On Vercel the browser calls the API directly (VITE_API_BASE, e.g.
// https://mangapi.losingsanity.com). Without it the build would fall back to
// "/api", which nothing serves in production, so refuse to build instead.
if (process.env.VERCEL && !process.env.VITE_API_BASE) {
  throw new Error("VITE_API_BASE must be set in the Vercel project's environment variables");
}

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: { "@": fileURLToPath(new URL("./src", import.meta.url)) },
  },
  server: {
    proxy: {
      "/api": {
        target: process.env.VITE_API_TARGET ?? "http://localhost:8000",
        changeOrigin: true,
        rewrite: (path) => path.replace(/^\/api/, ""),
      },
    },
  },
  preview: {
    proxy: {
      "/api": {
        target: process.env.VITE_API_TARGET ?? "http://localhost:8000",
        changeOrigin: true,
        rewrite: (path) => path.replace(/^\/api/, ""),
      },
    },
  },
  build: {
    rollupOptions: {
      output: {
        manualChunks: {
          react: ["react", "react-dom"],
          radix: ["radix-ui"],
          motion: ["motion"],
        },
      },
    },
  },
});
