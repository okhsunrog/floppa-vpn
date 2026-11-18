/**
 * Build-time configuration, read once.
 *
 * The client talks to the production server unless `VITE_API_URL` is set at build time, e.g. in
 * `floppa-client/.env` (see `.env.example`) to use staging, a local server or another deployment.
 */
const DEFAULT_API_URL = 'https://floppa.okhsunrog.dev/api'

function apiUrl(): string {
  const raw: unknown = import.meta.env.VITE_API_URL
  const url = typeof raw === 'string' && raw.trim() !== '' ? raw : DEFAULT_API_URL
  return url.trim().replace(/\/+$/, '')
}

/** Base URL of the server API, without a trailing slash (e.g. `https://host.example/api`). */
export const API_URL = apiUrl()

/**
 * Self-hosted update source: the server mirrors the latest release (binaries + metadata) at
 * `<origin>/downloads/`, so the update check, download and changelog are served from our own
 * origin instead of GitHub — insurance in case GitHub becomes unreachable for clients.
 */
export const DOWNLOADS_BASE = `${API_URL.replace(/\/api$/, '')}/downloads`
