// Service worker: lets the app start and show the lists it has shown before
// when the server can't be reached. As long as it can be, everything comes from
// the server, so there is no outdated app or data to worry about.
//
// The songs themselves are none of its business: they are in IndexedDB, see
// js/offline.ts. That also stores covers in a cache this reads from.

interface WorkerEvent extends Event {
  waitUntil(promise: Promise<unknown>): void
}

interface WorkerFetchEvent extends WorkerEvent {
  request: Request
  respondWith(response: Promise<Response>): void
}

interface Worker {
  addEventListener(
    type: "install" | "activate", listener: (event: WorkerEvent) => void
  ): void
  addEventListener(
    type: "fetch", listener: (event: WorkerFetchEvent) => void
  ): void
  skipWaiting(): Promise<void>
  clients: { claim(): Promise<void> }
}

// In a function, as the app's scripts share one global scope for tsc.
(() => {
  const worker = self as unknown as Worker

  const APP_CACHE = "tunediver-app"
  const DATA_CACHE = "tunediver-data"

  const APP_FILES = [
    "/",
    "/css/screen.css",
    "/css/player.css",
    "/js/shaven.js",
    "/js/store.js",
    "/js/account.js",
    "/js/offline.js",
    "/js/player.js",
    "/js/tunediver.js",
    "/img/cover-placeholder.svg",
    "/img/favicon.png",
  ]

  // Useless or misleading when they aren't current.
  const NEVER_CACHED = ["/api/scan-status", "/api/playlists/export"]

  worker.addEventListener("install", (event) => {
    event.waitUntil(
      caches.open(APP_CACHE)
        .then((cache) => cache.addAll(APP_FILES))
        .then(() => worker.skipWaiting())
    )
  })

  worker.addEventListener("activate", (event) => {
    event.waitUntil(worker.clients.claim())
  })

  function hasType(response: Response, type: string): boolean {
    return (response.headers.get("Content-Type") || "").indexOf(type) === 0
  }

  worker.addEventListener("fetch", (event) => {
    const request = event.request
    const url = new URL(request.url)
    if (request.method !== "GET"
      || url.origin !== location.origin
      // Streamed audio.
      || request.destination === "audio"
      || request.headers.has("Range")
      || NEVER_CACHED.indexOf(url.pathname) !== -1) return

    const isApi = url.pathname.indexOf("/api/") === 0
    // Every page of the app is the same document.
    const isPage = request.mode === "navigate" && !isApi
    const key = isPage ? "/" : request.url

    event.respondWith(fetch(request).then(
      (response) => {
        const keep = response.ok && (
          isApi ? hasType(response, "application/json")
            : !isPage || hasType(response, "text/html")
        )
        if (keep) {
          const copy = response.clone()
          event.waitUntil(
            caches.open(isApi ? DATA_CACHE : APP_CACHE)
              .then((cache) => cache.put(key, copy))
              // Nothing depends on it, for example if the storage is full.
              .catch((error) => console.error(error))
          )
        }
        return response
      },
      () => caches.match(key).then((cached) => cached || Response.error())
    ))
  })
})()
