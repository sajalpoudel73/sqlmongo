import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

export default defineConfig(({ mode }) => ({
  plugins: [react()],
  build: {
    outDir: mode === 'desktop' ? 'dist-desktop' : '../backend/static',
    emptyOutDir: true,
  },
  server: {
    proxy: {
      '/api': mode === 'desktop' ? 'http://127.0.0.1:18080' : 'http://127.0.0.1:8080',
    },
  },
}))
