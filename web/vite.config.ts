import { defineConfig } from 'vite'
import { svelte } from '@sveltejs/vite-plugin-svelte'

export default defineConfig({
  plugins: [svelte()],
  server: {
    proxy: {
      '/api': 'http://127.0.0.1:8080',
      '/v1/exports': 'http://127.0.0.1:8080',
      '/exports': 'http://127.0.0.1:8080',
      '/auth/callback': 'http://127.0.0.1:8080',
    },
  },
})
