import { fileURLToPath, URL } from 'node:url'
import { defineConfig, lazyPlugins } from 'vite-plus'
import { collectLucideIcons } from '../floppa-web-shared/vite/icons'

const localDev = process.env.FLOPPA_LOCAL_DEV === '1'

// https://vite.dev/config/
export default defineConfig({
  run: {
    tasks: {
      typecheck: {
        command: 'tsrs --build --force --runExternalCode',
        cache: {
          input: [{ auto: true }, '!node_modules/.tmp/**'],
          output: [{ auto: true }, '!node_modules/.tmp/**'],
        },
      },
      build: {
        command: 'vp build',
        cache: {
          env: ['FLOPPA_LOCAL_DEV'],
          input: [
            { auto: true },
            '!node_modules/.nuxt-ui/**',
            '!auto-imports.d.ts',
            '!components.d.ts',
          ],
          output: [
            { auto: true },
            '!node_modules/.nuxt-ui/**',
            '!auto-imports.d.ts',
            '!components.d.ts',
          ],
        },
        dependsOn: ['typecheck', { task: 'typecheck', from: ['dependencies', 'devDependencies'] }],
      },
    },
  },
  plugins: lazyPlugins(async () => {
    const [{ default: vize }, { default: ui }, { default: vueDevTools }] = await Promise.all([
      import('@vizejs/vite-plugin'),
      import('@nuxt/ui/vite'),
      import('vite-plugin-vue-devtools'),
    ])
    return [
      // The ordinary application and auth stay intact. Only the external Telegram SDK is
      // omitted in explicit local mode; the real API advertises credential login only.
      ...(localDev
        ? [
            {
              name: 'local-development',
              transformIndexHtml: (html: string) =>
                html
                  .replace(/<script src="https:\/\/telegram.org[^>]+><\/script>/, '')
                  .replace(
                    '<title>Floppa VPN</title>',
                    `<title>Floppa VPN · ${(process.env.FLOPPA_DEV_LABEL || 'Local').replace(/[&<>"']/g, '')}</title>`,
                  ),
            },
          ]
        : []),
      vize(),
      // WARNING: The autoImport config is critical! Nuxt UI's unplugin-auto-import registers
      // "options" from useResizable.js as an auto-importable name. Since "options" is used as a
      // parameter name everywhere in the generated SDK (and in node_modules like @vue/shared,
      // reka-ui), the plugin injects bogus `import { options } from 'useResizable.js'` causing
      // white screens and "can't access lexical declaration before initialization" errors.
      // `ignore` prevents "options" from being auto-imported. `exclude` skips transforming SDK files.
      ui({
        // Bundle every icon the app can render (offline, no runtime Iconify API calls): our
        // own literals from this app and floppa-web-shared, plus Nuxt UI's component defaults.
        // Unresolvable names fail the production build. See floppa-web-shared/vite/icons.ts.
        icon: {
          clientBundle: {
            icons: collectLucideIcons([
              fileURLToPath(new URL('./src', import.meta.url)),
              fileURLToPath(new URL('../floppa-web-shared/src', import.meta.url)),
            ]),
            sizeLimitKb: 512,
          },
        },
        autoImport: {
          ignore: ['options'],
          exclude: [/floppa-web-shared\/src\/client/, /node_modules/],
        },
      }),
      vueDevTools(),
    ]
  }),
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('./src', import.meta.url)),
      // @nuxt/icon (pulled in by @nuxt/ui) imports this Nuxt-only virtual; provide a
      // no-op stub so it resolves outside Nuxt. See the stub file for the full why.
      '#build/nuxt-icon-client-bundle': fileURLToPath(
        new URL('../floppa-web-shared/src/nuxt-icon-client-bundle.ts', import.meta.url),
      ),
    },
    dedupe: ['vue', 'pinia', 'vue-i18n', 'vue-router'],
  },
  build: {
    chunkSizeWarningLimit: 1000,
    rolldownOptions: {
      // Tauri-only modules used in shared views via dynamic import — mark external
      // so Rolldown doesn't try to resolve them in the admin panel build
      external: [
        'tauri-plugin-android-fs-api',
        '@tauri-apps/plugin-dialog',
        '@tauri-apps/plugin-fs',
      ],
      onLog(level, log, handler) {
        if (log.code === 'INVALID_ANNOTATION' && log.id?.includes('@vueuse/core/dist/index.js'))
          return
        if (
          log.code === 'SOURCEMAP_ERROR' &&
          log.message.includes("Can't resolve original location")
        )
          return
        if (log.code === 'INEFFECTIVE_DYNAMIC_IMPORT') return
        handler(level, log)
      },
    },
  },
  server: {
    host: '127.0.0.1',
    proxy: {
      // Defaults to a local backend on :3000. Set FLOPPA_DEV_API to proxy at a remote
      // backend instead, e.g. FLOPPA_DEV_API=https://floppa.okhsunrog.dev vp dev
      '/api': {
        target: process.env.FLOPPA_DEV_API || 'http://localhost:3000',
        changeOrigin: true,
        secure: true,
      },
    },
  },
})
