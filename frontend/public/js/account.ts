// Accounts and libraries.
//
// On a server with accounts, the catalog is shared by all users, and each has
// a library: the part of it that is theirs. Lists show the library unless the
// switch in the sidebar is set to the whole catalog, where songs can be added
// to the library or removed from it. On a server without accounts none of this
// appears.

type Session = {
  login_required: boolean
  // Name of the logged-in user.
  user: string | null
}

let session: Session = { login_required: false, user: null }

const SCOPE_KEY = "libraryScope"

function hasLibrary(): boolean {
  return session.user !== null
}

function showsWholeCatalog(): boolean {
  return hasLibrary() && store.libraryScope === "all"
}

// Request path of a catalog list, for the part of the catalog being shown.
function scoped(path: string): string {
  return showsWholeCatalog() ? path + "?scope=all" : path
}

// Find out who is logged in, then start the app or ask for a login.
function withSession(start: () => void): void {
  ajax<Session>("/session", (data) => {
    session = data
    if (session.login_required && session.user === null) {
      showLogin()
      return
    }
    if (hasLibrary() && localStorage.getItem(SCOPE_KEY) === "all") {
      store.libraryScope = "all"
    }
    startOffline(start)
  })
}

// Keep the page's keyboard shortcuts from reacting to typing in a form.
function shieldShortcuts(form: HTMLElement): void {
  form.addEventListener("keyup", (e: Event) => e.stopPropagation())
}

function inputValue(id: string): string {
  return ($(id) as HTMLInputElement).value
}

// Cover the page with the login form. Also called when a session ends while
// the app is open; a successful login reloads the page, keeping its URL.
function showLogin(): void {
  if (document.getElementById("login")) return
  document.body.appendChild(shaven(
    ["div#login",
      ["form#loginForm.modalDialog",
        ["h1", "Tunediver"],
        ["label", { "for": "loginName" }, "Name"],
        ["input#loginName", {
          "type": "text",
          "autocomplete": "username",
          "autocapitalize": "none",
          "required": "required",
        }],
        ["label", { "for": "loginPassword" }, "Password"],
        ["input#loginPassword", {
          "type": "password",
          "autocomplete": "current-password",
          "required": "required",
        }],
        ["p#loginError.formMessage", { "role": "alert" }],
        ["button#loginSubmit.formButton", { "type": "submit" }, "Log in"],
      ],
    ]
  ).rootElement)

  const form = $("loginForm")
  const submit = $("loginSubmit") as HTMLButtonElement
  shieldShortcuts(form)
  form.addEventListener("submit", (e: Event) => {
    e.preventDefault()
    submit.disabled = true
    $("loginError").textContent = ""
    ajaxMutate<void>(
      "POST",
      "/login",
      { name: inputValue("loginName"), password: inputValue("loginPassword") },
      () => location.reload(),
      (status) => {
        submit.disabled = false
        $("loginError").textContent = status === 403
          ? "Wrong name or password"
          : `Login failed (error ${status})`
      }
    )
  })
  $("loginName").focus()
}

// The account's part of the settings dialog, empty without accounts.
function accountSettingsNodes(): any[] {
  if (!hasLibrary()) return []
  return [
    ["section.settingsSection",
      ["h3", "Account"],
      ["p.settingsHint", `Logged in as ${session.user}`],
      ["button#logout.formButton", "Log out"],
    ],
    ["section.settingsSection",
      ["h3", "Change password"],
      ["p.settingsHint", "This logs you out on all other devices."],
      ["form#passwordForm",
        // Tells password managers which account the new password belongs to.
        ["input", {
          "type": "text",
          "autocomplete": "username",
          "value": session.user || "",
          "style": "display:none",
        }],
        ["label", { "for": "currentPassword" }, "Current password"],
        ["input#currentPassword", {
          "type": "password",
          "autocomplete": "current-password",
          "required": "required",
        }],
        ["label", { "for": "newPassword" },
          "New password (at least 8 characters)"],
        ["input#newPassword", {
          "type": "password",
          "autocomplete": "new-password",
          "minlength": "8",
          "required": "required",
        }],
        ["p#passwordMessage.formMessage", { "role": "status" }],
        ["button.formButton", { "type": "submit" }, "Change password"],
      ],
    ],
  ]
}

function wireAccountSettings(): void {
  if (!hasLibrary()) return

  $("logout").addEventListener("click", () => {
    ajaxMutate<void>("POST", "/logout", null, () => location.reload())
  })

  const form = $("passwordForm") as HTMLFormElement
  shieldShortcuts(form)
  form.addEventListener("submit", (e: Event) => {
    e.preventDefault()
    const message = $("passwordMessage")
    message.textContent = ""
    ajaxMutate<void>(
      "POST",
      "/password",
      {
        current: inputValue("currentPassword"),
        new: inputValue("newPassword"),
      },
      () => {
        form.reset()
        message.textContent = "Password changed"
      },
      (status) => {
        message.textContent = status === 403
          ? "The current password is wrong"
          : status === 422
            ? "The new password is too short"
            : `Changing the password failed (error ${status})`
      }
    )
  })
}

// The sidebar's switch between the library and the whole catalog.
function scopeSwitchNodes(): any[] {
  if (!hasLibrary()) return []
  return [
    ["div#scope", { "role": "group", "aria-label": "Songs to show" },
      ["button", { "data-scope": "library", "title": "Show only my songs" },
        "Mine"],
      ["button", {
        "data-scope": "all",
        "title": "Show everybody's songs, to add some to mine",
      },
        "All"],
    ],
  ]
}

function wireScopeSwitch(): void {
  if (!hasLibrary()) return

  $("scope").addEventListener("click", (e: Event) => {
    const scope = (e.target as HTMLElement).getAttribute("data-scope")
    if (scope !== "library" && scope !== "all") return
    if (scope === store.libraryScope) return
    localStorage.setItem(SCOPE_KEY, scope)
    store.libraryScope = scope
    refreshLists()
  })

  effect(["libraryScope"], () => {
    $("wrapper").classList.toggle("wholeCatalog", showsWholeCatalog())
    $("scope").querySelectorAll("button").forEach((button) => {
      const selected =
        button.getAttribute("data-scope") === store.libraryScope
      button.classList.toggle("selected", selected)
      button.setAttribute("aria-pressed", String(selected))
    })
  })
}

// Render the current view (or search) again after the lists' content changed.
function refreshLists(): void {
  invalidateSearchCatalog()
  if (currentSearchQuery()) {
    fetchSearchCatalog()
    return
  }
  // A song opened from these tabs has a URL that belongs to the artists tab.
  if (store.currentTab === "songs") printObj.allSongs()
  else if (store.currentTab === "genres"
    && !/^\/genres\//.test(location.pathname)) printObj.genres()
  else route(location.pathname.slice(baseURL.length + 1))
}

// Add or remove what a path below /library stands for: a song, an artist or a
// genre.
function changeLibrary(path: string, add: boolean, done: () => void): void {
  ajaxMutate<{ changed: number }>(
    add ? "PUT" : "DELETE",
    "/library" + path,
    null,
    () => {
      invalidateSearchCatalog()
      done()
    }
  )
}

function changeSongInLibrary(song: Song, artistSlug: string): void {
  const add = !song.in_library
  changeLibrary(`/artists/${artistSlug}/songs/${song.slug}`, add, () => {
    song.in_library = add
    syncLibraryButtons(song)
  })
}

// Show a song's new state wherever it is on the page: in list rows and in the
// detail view. Each has its own copy of the song, so match them by `src`.
function syncLibraryButtons(changed: Song): void {
  document.querySelectorAll("[data-song-id]").forEach((element) => {
    const entry = songRegistry[element.getAttribute("data-song-id") || ""]
    if (!entry || entry.song.src !== changed.src) return
    entry.song.in_library = changed.in_library
    const row = element.querySelector<HTMLElement>("button.library")
    if (row) renderLibraryButton(row, entry.song)
    const detail = element.querySelector<HTMLElement>("#librarySong")
    if (detail) {
      detail.classList.toggle("inLibrary", entry.song.in_library === true)
      const label = detail.querySelector(".songActionLabel")
      if (label) label.textContent = librarySongLabel(entry.song)
    }
  })
}

function renderLibraryButton(button: HTMLElement, song: Song): void {
  button.classList.toggle("inLibrary", song.in_library === true)
  button.setAttribute("title", librarySongLabel(song))
  button.setAttribute("aria-label", librarySongLabel(song))
}

// A song row's button to add it to the library or remove it, in a list to
// splice into the row. Only shown along with the whole catalog, where it also
// tells which songs are in the library.
function libraryButtons(song: Song, artistSlug: string): HTMLElement[] {
  if (!showsWholeCatalog()) return []
  const button = shaven(["button#.library"]).rootElement
  renderLibraryButton(button, song)
  button.addEventListener("click", (e: Event) => {
    // Neither open nor play the song.
    e.preventDefault()
    e.stopPropagation()
    changeSongInLibrary(song, artistSlug)
  })
  button.addEventListener("dblclick", (e: Event) => e.stopPropagation())
  return [button]
}

function librarySongLabel(song: Song): string {
  return song.in_library ? "Remove from mine" : "Add to mine"
}

// Buttons to add or remove all songs of an artist or genre, in a list to
// splice into its detail view.
function libraryBulkNodes(
  path: string,
  inLibrary: number,
  inCatalog: number,
): HTMLElement[] {
  if (!hasLibrary()) return []
  const button = (label: string, add: boolean): HTMLElement => {
    const element = shaven(
      ["button.formButton", { "type": "button" }, label]
    ).rootElement
    element.addEventListener("click", (e: Event) => {
      e.stopPropagation()
      if (!add && !confirm(`${label}?`)) return
      changeLibrary(path, add, refreshLists)
    })
    return element
  }
  const songs = (count: number): string =>
    count === 1 ? "1 song" : `${count} songs`

  const buttons: HTMLElement[] = []
  if (inLibrary < inCatalog) {
    buttons.push(button(`Add ${songs(inCatalog - inLibrary)} to mine`, true))
  }
  if (inLibrary > 0) {
    buttons.push(button(`Remove ${songs(inLibrary)} from mine`, false))
  }
  const container = document.createElement("div")
  container.className = "libraryActions"
  buttons.forEach((element) => container.appendChild(element))
  return [container]
}

// Explain an empty list to somebody whose library has nothing to show there.
function showEmptyLibraryHint(container: HTMLElement): void {
  if (!hasLibrary() || showsWholeCatalog()) return
  container.appendChild(shaven(
    ["p#.searchEmpty",
      "None of your songs are here. " +
      "Switch to “All” to find songs and add them to yours."]
  ).rootElement)
}
