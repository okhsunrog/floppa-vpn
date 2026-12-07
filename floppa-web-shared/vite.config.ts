import { defineConfig } from 'vite-plus'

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
      test: {
        command: 'vp test',
        cache: {
          output: [],
        },
        dependsOn: ['typecheck'],
      },
    },
  },
  test: {
    include: ['src/**/*.test.ts', 'vite/**/*.test.ts'],
  },
})
