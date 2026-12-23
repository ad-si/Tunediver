// Songs stored in the browser.
//
// A song's audio file is kept in IndexedDB for one of two reasons: the user
// downloaded it, or it is among the last RECENT_SONGS_LIMIT songs played.
// Downloads stay until they are removed, the others make room for newer ones.
// Stored songs play without the server.
//
// IndexedDB rather than the Cache API because the latter only exists in secure
// contexts, and Tunediver is often served over plain HTTP on a LAN. In secure
// contexts, the service worker (sw.ts) additionally keeps the app itself and
// the lists it has shown, so that stored songs can be reached offline.

type StoredSong = {
  // Path the server streams the song from. Identifies the song.
  src: string
  size: number
  downloaded: boolean
  // Unix time in milliseconds, 0 if it was never played.
  playedAt: number
}

// A song waiting to be fetched, or being fetched if it has a controller. The
// other fields are those its StoredSong is going to have.
type PendingSong = {
  src: string
  downloaded: boolean
  playedAt: number
  controller?: AbortController
}

// A song's audio as stored. Not a Blob, as Safari's private windows can't store
// those.
type StoredAudio = {
  data: ArrayBuffer
  type: string
}

type DownloadState = "none" | "cached" | "pending" | "downloaded" | "failed"

const RECENT_SONGS_LIMIT = 15
// Songs skipped before this position don't count as played.
const PLAYED_AFTER_SECONDS = 10
// Also cleared resp. read by sw.ts under these names.
const DATA_CACHE = "tunediver-data"
const COVER_CACHE = "tunediver-covers"
const OFFLINE_USER_KEY = "offlineUser"

let songDb: IDBDatabase | null = null
// What the database holds, without the audio.
let storedSongs: Record<string, StoredSong> = {}
// Fetched one at a time, in this order.
let pendingSongs: PendingSong[] = []
let failedDownloads: Record<string, boolean> = {}

// --- Database ---------------------------------------------------------------

// Open the database, then start the app, also if there is no database (as in
// some private windows). Each account has its own.
function openStoredSongs(start: () => void): void {
  if (!window.indexedDB) {
    start()
    return
  }
  const name = session.user === null ? "tunediver" : "tunediver-" + session.user
  const unavailable = (error: unknown): void => {
    console.error("Songs can't be stored in this browser:", error)
    start()
  }

  let request: IDBOpenDBRequest
  try {
    request = indexedDB.open(name, 1)
  } catch (error) {
    unavailable(error)
    return
  }
  request.onupgradeneeded = () => {
    request.result.createObjectStore("songs", { keyPath: "src" })
    // Separate, so that listing the songs doesn't load their audio.
    request.result.createObjectStore("audio")
  }
  request.onerror = () => unavailable(request.error)
  request.onsuccess = () => {
    songDb = request.result
    updateStoredSongs(() => []).then(start, (error) => {
      songDb = null
      unavailable(error)
    })
  }
}

// Change the stored songs in one transaction. `change` gets them as they are in
// the database (another tab may have changed them), may modify or delete
// entries, and returns the paths of those it modified. Afterwards, songs there
// is no more reason to keep are deleted.
function updateStoredSongs(
  change: (songs: Record<string, StoredSong>) => string[],
  audioFile?: { src: string, audio: StoredAudio },
): Promise<void> {
  return new Promise((resolve, reject) => {
    if (!songDb) {
      reject(new Error("No database"))
      return
    }
    const transaction = songDb.transaction(["songs", "audio"], "readwrite")
    const songStore = transaction.objectStore("songs")
    const audioStore = transaction.objectStore("audio")
    const songs: Record<string, StoredSong> = {}
    let removed: string[] = []

    const request = songStore.getAll()
    request.onsuccess = () => {
      const before = request.result as StoredSong[]
      before.forEach((song) => { songs[song.src] = song })

      const changed = change(songs)
      dropOldSongs(songs)

      changed.forEach((src) => {
        if (songs[src]) songStore.put(songs[src])
      })
      if (audioFile && songs[audioFile.src]) {
        audioStore.put(audioFile.audio, audioFile.src)
      }
      removed = before.map((song) => song.src).filter((src) => !songs[src])
      removed.forEach((src) => {
        songStore.delete(src)
        audioStore.delete(src)
      })
    }
    transaction.oncomplete = () => {
      storedSongs = songs
      removeCovers(removed)
      syncDownloads()
      resolve()
    }
    transaction.onabort = () => reject(transaction.error)
  })
}

// Delete all songs that are neither downloaded nor among the last played ones.
function dropOldSongs(songs: Record<string, StoredSong>): void {
  Object.keys(songs)
    .map((src) => songs[src])
    .sort((a, b) => b.playedAt - a.playedAt)
    .forEach((song, index) => {
      const recent = song.playedAt > 0 && index < RECENT_SONGS_LIMIT
      if (!song.downloaded && !recent) delete songs[song.src]
    })
}

// --- Playback ---------------------------------------------------------------

// Blob URL of the loaded song, if it is a stored one.
let audioObjectUrl: string | null = null

// Load a song into an audio element that has just become the current one: from
// the database if it is stored, otherwise by streaming it. `ready` isn't called
// if another song has taken over by then.
function loadAudio(
  element: HTMLAudioElement, src: string, ready: () => void,
): void {
  if (audioObjectUrl) {
    URL.revokeObjectURL(audioObjectUrl)
    audioObjectUrl = null
  }
  if (!songDb || !storedSongs[src]) {
    element.src = src
    ready()
    return
  }

  const load = (stored: StoredAudio | undefined): void => {
    if (audio !== element) return
    if (stored) {
      audioObjectUrl = URL.createObjectURL(
        new Blob([stored.data], { type: stored.type })
      )
    }
    element.src = audioObjectUrl || src
    ready()
  }
  const request = songDb.transaction("audio").objectStore("audio").get(src)
  request.onsuccess = () => load(request.result as StoredAudio | undefined)
  request.onerror = () => load(undefined)
}

// Stores the current song, if it has been played for long enough.
let storeIfPlayed: () => void = () => {}

// Store the song once it has been played for a while and the browser has loaded
// all of it. Then Chromium takes the file from its HTTP cache, while it would
// load a partly streamed one again from the start. (Safari always does.) If
// another song is played before that, store it anyway.
function storeWhenPlayed(element: HTMLAudioElement, src: string): void {
  storeIfPlayed()
  let played = false

  const store = (): void => {
    element.removeEventListener("timeupdate", check)
    element.removeEventListener("ended", check)
    storeIfPlayed = () => {}
    if (played) songPlayed(src)
  }
  const check = (e: Event): void => {
    const ended = e.type === "ended"
    if (ended || element.currentTime >= PLAYED_AFTER_SECONDS) played = true
    if (ended || (played && isFullyLoaded(element))) store()
  }
  storeIfPlayed = store
  element.addEventListener("timeupdate", check)
  element.addEventListener("ended", check)
}

// Whether an audio element has loaded its file up to the end.
function isFullyLoaded(element: HTMLAudioElement): boolean {
  const { buffered, duration } = element
  return buffered.length > 0
    // The two can differ by a fraction of a second.
    && buffered.end(buffered.length - 1) >= duration - 0.5
}

function songPlayed(src: string): void {
  if (!songDb) return
  const playedAt = Date.now()

  if (storedSongs[src]) {
    updateStoredSongs((songs) => {
      if (!songs[src]) return []
      songs[src].playedAt = playedAt
      return [src]
    }).catch((error) => console.error(error))
    return
  }

  const pending = pendingSong(src)
  if (pending) {
    pending.playedAt = playedAt
    return
  }
  // Ahead of the downloads, but behind the one in progress.
  pendingSongs.splice(
    pendingSongs.length && pendingSongs[0].controller ? 1 : 0, 0,
    { src, downloaded: false, playedAt }
  )
  fetchNextSong()
}

// --- Downloads --------------------------------------------------------------

// Without a cancelled one that is still in the list.
function pendingSong(src: string): PendingSong | undefined {
  return pendingSongs.filter((song) =>
    song.src === src && !(song.controller && song.controller.signal.aborted)
  )[0]
}

function downloadState(src: string): DownloadState {
  const stored = storedSongs[src]
  if (stored && stored.downloaded) return "downloaded"
  const pending = pendingSong(src)
  if (pending && pending.downloaded) return "pending"
  if (failedDownloads[src]) return "failed"
  return stored ? "cached" : "none"
}

function downloadSongs(srcs: string[]): void {
  // Ask the browser not to clear the songs when disk space gets low.
  if (navigator.storage && navigator.storage.persist) {
    navigator.storage.persist().catch(() => {})
  }

  const cached: string[] = []
  srcs.forEach((src) => {
    delete failedDownloads[src]
    const pending = pendingSong(src)
    if (storedSongs[src]) cached.push(src)
    else if (pending) pending.downloaded = true
    else pendingSongs.push({ src, downloaded: true, playedAt: 0 })
  })

  if (cached.length) {
    updateStoredSongs((songs) => {
      const kept = cached.filter((src) => songs[src])
      kept.forEach((src) => { songs[src].downloaded = true })
      return kept
    }).catch((error) => console.error(error))
  }
  syncDownloads()
  fetchNextSong()
}

function cancelDownloads(srcs: string[]): void {
  const cancelled: Record<string, boolean> = {}
  srcs.forEach((src) => { cancelled[src] = true })

  pendingSongs = pendingSongs.filter((song) => {
    if (!cancelled[song.src]) return true
    song.downloaded = false
    // Still wanted as a recently played song.
    if (song.playedAt) return true
    // The fetch in progress leaves the list when it has ended.
    if (!song.controller) return false
    song.controller.abort()
    return true
  })
  syncDownloads()
}

function removeDownloads(srcs: string[]): void {
  updateStoredSongs((songs) => {
    const present = srcs.filter((src) => songs[src])
    present.forEach((src) => { songs[src].downloaded = false })
    return present
  }).catch((error) => console.error(error))
}

function removeAllStoredSongs(): void {
  pendingSongs.forEach((song) => { song.playedAt = 0 })
  cancelDownloads(pendingSongs.map((song) => song.src))
  updateStoredSongs((songs) => {
    Object.keys(songs).forEach((src) => { delete songs[src] })
    return []
  }).catch((error) => console.error(error))
}

function fetchNextSong(): void {
  const song = pendingSongs[0]
  if (!song || song.controller) return
  const controller = new AbortController()
  song.controller = controller

  fetch(song.src, { signal: controller.signal })
    .then((response) => {
      if (response.status === 401) showLogin()
      if (!response.ok) throw new Error(`Http error ${response.status}`)
      const type = response.headers.get("Content-Type") || ""
      return response.arrayBuffer().then((data) => ({ data, type }))
    })
    .then((audio) => {
      if (controller.signal.aborted) return
      return updateStoredSongs((songs) => {
        songs[song.src] = {
          src: song.src,
          size: audio.data.byteLength,
          downloaded: song.downloaded,
          playedAt: song.playedAt,
        }
        return [song.src]
      }, { src: song.src, audio }).then(() => {
        if (storedSongs[song.src]) storeSongDetails(song.src)
      })
    })
    .catch((error) => {
      if (controller.signal.aborted) return
      console.error(`Could not store ${song.src}:`, error)
      if (!song.downloaded) return
      failedDownloads[song.src] = true
      if (error && error.name === "QuotaExceededError") {
        // The remaining ones won't fit either.
        cancelDownloads(pendingSongs.map((pending) => pending.src))
        alert("The download stopped because the browser's storage is full.")
      }
    })
    .then(() => {
      pendingSongs = pendingSongs.filter((pending) => pending !== song)
      syncDownloads()
      fetchNextSong()
    })
}

// --- What the app needs besides the audio -----------------------------------

// Path of the API's description of a song, from the path of its audio.
function songApiPath(src: string): string {
  const [artist, song] = src.split("/").slice(-2)
  return `${baseURL}/api/artists/${artist}/songs/${song}`
}

// Fetch what a song's detail view shows, for when it is opened offline.
function storeSongDetails(src: string): void {
  if (!window.caches || !navigator.serviceWorker
    || !navigator.serviceWorker.controller) return
  const path = songApiPath(src)
  const ignore = (): void => {}
  // The service worker keeps the response.
  fetch(path).catch(ignore)
  fetch(path + "/cover")
    .then((response) => {
      if (!response.ok) return
      return caches.open(COVER_CACHE)
        .then((cache) => cache.put(path + "/cover", response))
    })
    .catch(ignore)
}

function removeCovers(srcs: string[]): void {
  if (!window.caches || !srcs.length) return
  caches.open(COVER_CACHE)
    .then((cache) => Promise.all(
      srcs.map((src) => cache.delete(songApiPath(src) + "/cover"))
    ))
    .catch((error) => console.error(error))
}

function startOffline(start: () => void): void {
  if ("serviceWorker" in navigator) {
    navigator.serviceWorker.register(baseURL + "/sw.js")
      .catch((error) => console.error("No offline support:", error))
  }

  // Playlists and libraries kept for offline use belong to one account.
  const user = session.user || ""
  const changed = localStorage.getItem(OFFLINE_USER_KEY) !== user
  localStorage.setItem(OFFLINE_USER_KEY, user)
  const open = (): void => openStoredSongs(start)
  if (changed && window.caches) caches.delete(DATA_CACHE).then(open, open)
  else open()
}

// --- Buttons ----------------------------------------------------------------

const DOWNLOAD_LABELS: Record<DownloadState, string> = {
  none: "Download",
  cached: "Download",
  pending: "Cancel",
  downloaded: "Downloaded",
  failed: "Retry",
}

const DOWNLOAD_TITLES: Record<DownloadState, string> = {
  none: "Download to this browser",
  cached: "Recently played and cached. Download to keep it in this browser",
  pending: "Downloading. Click to cancel",
  downloaded: "Downloaded. Click to remove it from this browser",
  failed: "Download failed. Click to try again",
}

function renderDownloadButton(button: HTMLElement): void {
  const state = downloadState(button.getAttribute("data-download-src") || "")
  button.setAttribute("data-download-state", state)
  button.setAttribute("title", DOWNLOAD_TITLES[state])
  button.setAttribute("aria-label", DOWNLOAD_TITLES[state])
  const label = button.querySelector(".songActionLabel")
  if (label) label.textContent = DOWNLOAD_LABELS[state]
}

function toggleDownload(src: string): void {
  const state = downloadState(src)
  if (state === "downloaded") removeDownloads([src])
  else if (state === "pending") cancelDownloads([src])
  else downloadSongs([src])
}

function wireDownloadButton(button: HTMLElement, src: string): HTMLElement {
  button.setAttribute("data-download-src", src)
  renderDownloadButton(button)
  button.addEventListener("click", (e: Event) => {
    // Neither open nor play the song.
    e.preventDefault()
    e.stopPropagation()
    toggleDownload(src)
  })
  button.addEventListener("dblclick", (e: Event) => e.stopPropagation())
  return button
}

// A song row's download button, in a list to splice into the row.
function downloadButtons(song: { src: string }): HTMLElement[] {
  if (!songDb || !song.src) return []
  return [wireDownloadButton(shaven(["button#.download"]).rootElement, song.src)]
}

// The same for the toolbar of the song's detail view.
function downloadActionNodes(song: Song): HTMLElement[] {
  if (!songDb || !song.src) return []
  return [wireDownloadButton(shaven(
    ["button#downloadSong.songAction", ["span.songActionLabel", ""]]
  ).rootElement, song.src)]
}

// Buttons for all songs of a list, updated while they are on the page.
let downloadAllViews: { container: HTMLElement, srcs: string[] }[] = []

// Buttons to download all songs of an artist, genre or playlist, or to remove
// them, in a list to splice into its detail view. `withSongs` passes on the
// songs once it has them.
function downloadAllNodes(
  withSongs: (use: (songs: { src: string }[]) => void) => void,
): HTMLElement[] {
  if (!songDb) return []
  const container = document.createElement("div")
  container.className = "libraryActions"
  withSongs((songs) => {
    // Playlists can contain a song twice, and songs without a file.
    const srcs = songs
      .map((song) => song.src)
      .filter((src, index, all) => src && all.indexOf(src) === index)
    const view = { container, srcs }
    downloadAllViews.push(view)
    renderDownloadAll(view)
  })
  return [container]
}

function renderDownloadAll(
  { container, srcs }: { container: HTMLElement, srcs: string[] },
): void {
  const withState = (state: DownloadState): string[] =>
    srcs.filter((src) => downloadState(src) === state)
  const downloaded = withState("downloaded")
  const pending = withState("pending")
  const count = (songs: string[]): string =>
    songs.length === 1 ? "1 song" : `${songs.length} songs`

  const addButton = (label: string, action: () => void): void => {
    const button = shaven(
      ["button.formButton", { "type": "button" }, label]
    ).rootElement
    button.addEventListener("click", (e: Event) => {
      e.stopPropagation()
      action()
    })
    container.appendChild(button)
  }

  container.innerHTML = ""
  if (pending.length) {
    addButton(
      `Cancel download (${downloaded.length} of ${srcs.length} done)`,
      () => cancelDownloads(pending)
    )
    return
  }
  const missing = srcs.filter((src) => downloaded.indexOf(src) === -1)
  if (missing.length) {
    addButton(`Download ${count(missing)}`, () => downloadSongs(missing))
  }
  if (downloaded.length) {
    const label = `Remove ${count(downloaded)} from this browser`
    addButton(label, () => {
      if (confirm(`${label}?`)) removeDownloads(downloaded)
    })
  }
}

// Show the current state on all buttons on the page.
function syncDownloads(): void {
  document.querySelectorAll<HTMLElement>("[data-download-src]")
    .forEach(renderDownloadButton)
  downloadAllViews = downloadAllViews.filter((view) =>
    document.body.contains(view.container)
  )
  downloadAllViews.forEach(renderDownloadAll)
  renderStorageInfo()
}

// --- Settings ---------------------------------------------------------------

function storageSettingsNodes(): any[] {
  if (!songDb) return []
  return [
    ["section.settingsSection",
      ["h3", "Songs in this browser"],
      ["p.settingsHint",
        "Downloaded songs, and the last " + RECENT_SONGS_LIMIT +
        " songs played, are stored in this browser."],
      ["p#storageInfo.settingsHint"],
      ["button#removeStoredSongs.formButton", "Remove all"],
    ],
  ]
}

function wireStorageSettings(): void {
  if (!songDb) return
  $("removeStoredSongs").addEventListener("click", () => {
    if (confirm("Remove all songs from this browser?")) removeAllStoredSongs()
  })
  renderStorageInfo()
}

function renderStorageInfo(): void {
  const info = document.getElementById("storageInfo")
  if (!info) return
  const songs = Object.keys(storedSongs).map((src) => storedSongs[src])
  const summary = (label: string, group: StoredSong[]): string =>
    `${group.length} ${label} (${formatFileSize(
      group.reduce((sum, song) => sum + song.size, 0)
    )})`
  info.textContent =
    summary("downloaded", songs.filter((song) => song.downloaded)) + ", " +
    summary("recently played", songs.filter((song) => !song.downloaded))
}
