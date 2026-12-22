// Accounts: who is asking, logging in and out, and the `user` command.
//
// With `require_login` off (the default) there are no accounts: whoever can
// reach the server sees the whole catalog. With it on, every API route except
// `/api/session` and `/api/login` answers 401 without a session cookie, and
// each user has their own playlists and their own library: the part of the
// shared catalog that is theirs.
//
// Accounts are managed on the server with `tunediver-api user …`, so there is
// no privileged account that could be taken over via the web.

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Duration;

use argon2::password_hash::rand_core::{OsRng, RngCore};
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use rocket::http::{Cookie, CookieJar, SameSite, Status};
use rocket::request::{FromRequest, Outcome, Request};
use rocket::response::status::NoContent;
use rocket::serde::{json::Json, Deserialize, Serialize};
use rocket::tokio;
use rocket::State;
use sha2::{Digest, Sha256};

use crate::{db, now_unix_secs, AppConfig, Track};

const SESSION_COOKIE: &str = "tunediver_session";
const SESSION_MAX_AGE_SECS: i64 = 365 * 86_400;
const MIN_PASSWORD_LENGTH: usize = 8;

// Passwords ------------------------------------------------------------------

pub fn hash_password(password: &str) -> Result<String, String> {
  Argon2::default()
    .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
    .map(|hash| hash.to_string())
    .map_err(|e| format!("Could not hash the password: {e}"))
}

fn password_matches(password: &str, hash: &str) -> bool {
  PasswordHash::new(hash).is_ok_and(|hash| {
    Argon2::default()
      .verify_password(password.as_bytes(), &hash)
      .is_ok()
  })
}

// Check credentials. An unknown name costs as much time as a wrong password,
// so the response time doesn't tell which names exist. Blocking and slow on
// purpose.
fn authenticate(
  pool: &db::Pool,
  name: &str,
  password: &str,
) -> Result<Option<db::User>, Status> {
  static DUMMY_HASH: OnceLock<String> = OnceLock::new();
  let conn = pool.get().map_err(|_| Status::ServiceUnavailable)?;
  let found =
    db::find_user(&conn, name).map_err(|_| Status::ServiceUnavailable)?;
  drop(conn);
  Ok(match found {
    Some((user, hash)) => password_matches(password, &hash).then_some(user),
    None => {
      let dummy = DUMMY_HASH
        .get_or_init(|| hash_password("no such user").unwrap_or_default());
      password_matches(password, dummy);
      None
    }
  })
}

// Limits password guessing: few checks run at a time, and a failed one holds
// its place for a second. Unlike locking an account after failed attempts,
// this gives nobody a way to lock its owner out.
pub struct LoginThrottle(tokio::sync::Semaphore);

impl LoginThrottle {
  pub fn new() -> Self {
    LoginThrottle(tokio::sync::Semaphore::new(4))
  }

  async fn authenticate(
    &self,
    pool: &db::Pool,
    name: &str,
    password: &str,
  ) -> Result<db::User, Status> {
    let _permit = self
      .0
      .acquire()
      .await
      .map_err(|_| Status::ServiceUnavailable)?;
    let (pool, name, password) =
      (pool.clone(), name.to_string(), password.to_string());
    let user = tokio::task::spawn_blocking(move || {
      authenticate(&pool, &name, &password)
    })
    .await
    .map_err(|_| Status::InternalServerError)??;
    match user {
      Some(user) => Ok(user),
      None => {
        tokio::time::sleep(Duration::from_secs(1)).await;
        Err(Status::Forbidden)
      }
    }
  }
}

// Sessions -------------------------------------------------------------------

fn hex(bytes: &[u8]) -> String {
  bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// The database only stores hashes of session tokens, so a leaked copy of it
// (a backup, say) can't be used to log in. The tokens are random, so a plain
// fast hash is enough.
fn token_hash(token: &str) -> String {
  hex(&Sha256::digest(token.as_bytes()))
}

fn oldest_valid_session() -> i64 {
  now_unix_secs() - SESSION_MAX_AGE_SECS
}

fn session_token_hash(cookies: &CookieJar<'_>) -> Option<String> {
  cookies.get(SESSION_COOKIE).map(|c| token_hash(c.value()))
}

fn session_cookie(token: String, secure: bool) -> Cookie<'static> {
  Cookie::build((SESSION_COOKIE, token))
    .path("/")
    .http_only(true)
    .same_site(SameSite::Strict)
    .secure(secure)
    .max_age(rocket::time::Duration::seconds(SESSION_MAX_AGE_SECS))
    .build()
}

// Whether the browser talks HTTPS, to the reverse proxy in front of the server.
pub struct IsHttps(bool);

#[rocket::async_trait]
impl<'r> FromRequest<'r> for IsHttps {
  type Error = std::convert::Infallible;

  async fn from_request(req: &'r Request<'_>) -> Outcome<Self, Self::Error> {
    let proto = req.headers().get_one("X-Forwarded-Proto");
    Outcome::Success(IsHttps(proto == Some("https")))
  }
}

// Request guards -------------------------------------------------------------

// Whoever sent the request: a logged-in user, or `None` when the server has no
// accounts. Every API route needs this guard, or one built on it; a test makes
// sure that none is left out.
pub struct Viewer(pub Option<db::User>);

impl Viewer {
  // Owner of the playlists the request works on.
  pub fn id(&self) -> Option<i64> {
    self.0.as_ref().map(|user| user.id)
  }
}

fn identify(req: &Request<'_>) -> Result<Viewer, Status> {
  let config = req
    .rocket()
    .state::<AppConfig>()
    .ok_or(Status::InternalServerError)?;
  if !config.require_login {
    return Ok(Viewer(None));
  }
  let hash = session_token_hash(req.cookies()).ok_or(Status::Unauthorized)?;
  let conn = config.pool.get().map_err(|_| Status::ServiceUnavailable)?;
  match db::session_user(&conn, &hash, oldest_valid_session()) {
    Ok(Some(user)) => Ok(Viewer(Some(user))),
    Ok(None) => Err(Status::Unauthorized),
    Err(_) => Err(Status::ServiceUnavailable),
  }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Viewer {
  type Error = ();

  async fn from_request(req: &'r Request<'_>) -> Outcome<Self, ()> {
    match identify(req) {
      Ok(viewer) => Outcome::Success(viewer),
      Err(status) => Outcome::Error((status, ())),
    }
  }
}

// The part of the catalog a request is about: the user's library, or with
// `?scope=all` (and always when there are no accounts) all of it.
pub struct View {
  library: Option<HashSet<String>>,
  show_all: bool,
}

impl View {
  pub fn everything() -> Self {
    View {
      library: None,
      show_all: true,
    }
  }

  pub fn shows(&self, track: &Track) -> bool {
    self.show_all || self.in_library(track) != Some(false)
  }

  // `None` when there are no accounts, and thus no libraries.
  pub fn in_library(&self, track: &Track) -> Option<bool> {
    self
      .library
      .as_ref()
      .map(|library| library.contains(&*track.path.to_string_lossy()))
  }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for View {
  type Error = ();

  async fn from_request(req: &'r Request<'_>) -> Outcome<Self, ()> {
    let viewer = match identify(req) {
      Ok(viewer) => viewer,
      Err(status) => return Outcome::Error((status, ())),
    };
    let Some(user_id) = viewer.id() else {
      return Outcome::Success(View::everything());
    };
    let library = req
      .rocket()
      .state::<AppConfig>()
      .and_then(|config| config.pool.get().ok())
      .and_then(|conn| db::load_library(&conn, user_id).ok());
    let Some(library) = library else {
      return Outcome::Error((Status::ServiceUnavailable, ()));
    };
    Outcome::Success(View {
      library: Some(library),
      show_all: req.query_value::<&str>("scope") == Some(Ok("all")),
    })
  }
}

// Whoever may start and watch library scans: any viewer, or a script on the
// server that sends the configured `api_token` as a bearer token.
pub struct Maintainer;

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Maintainer {
  type Error = ();

  async fn from_request(req: &'r Request<'_>) -> Outcome<Self, ()> {
    let expected = req
      .rocket()
      .state::<AppConfig>()
      .and_then(|config| config.api_token.as_deref());
    let sent = req
      .headers()
      .get_one("Authorization")
      .and_then(|value| value.strip_prefix("Bearer "));
    if let (Some(expected), Some(sent)) = (expected, sent) {
      // Comparing hashes keeps the timing independent of the token.
      if token_hash(expected) == token_hash(sent) {
        return Outcome::Success(Maintainer);
      }
    }
    match identify(req) {
      Ok(_) => Outcome::Success(Maintainer),
      Err(status) => Outcome::Error((status, ())),
    }
  }
}

// Endpoints ------------------------------------------------------------------

#[derive(Serialize)]
#[serde(crate = "rocket::serde")]
pub struct Session {
  // Whether the server has accounts at all.
  login_required: bool,
  // Name of the logged-in user.
  user: Option<String>,
}

#[derive(Serialize)]
#[serde(crate = "rocket::serde")]
pub struct SessionResponse {
  data: Session,
}

// Tells the frontend whether to show the login form. Reachable without login.
#[get("/session")]
pub fn get_session(
  viewer: Option<Viewer>,
  config: &State<AppConfig>,
) -> Json<SessionResponse> {
  Json(SessionResponse {
    data: Session {
      login_required: config.require_login,
      user: viewer.and_then(|v| v.0).map(|user| user.name),
    },
  })
}

#[derive(Deserialize)]
#[serde(crate = "rocket::serde")]
pub struct LoginInput {
  name: String,
  password: String,
}

// Start a session. 403 for wrong credentials, as 401 means "log in first".
#[post("/login", data = "<input>")]
pub async fn login(
  input: Json<LoginInput>,
  cookies: &CookieJar<'_>,
  is_https: IsHttps,
  throttle: &State<LoginThrottle>,
  config: &State<AppConfig>,
) -> Result<NoContent, Status> {
  if !config.require_login {
    return Err(Status::NotFound);
  }
  let user = throttle
    .authenticate(&config.pool, input.name.trim(), &input.password)
    .await?;

  let mut bytes = [0u8; 32];
  OsRng.fill_bytes(&mut bytes);
  let token = hex(&bytes);
  let conn = config.pool.get().map_err(|_| Status::ServiceUnavailable)?;
  db::create_session(
    &conn,
    &token_hash(&token),
    user.id,
    now_unix_secs(),
    oldest_valid_session(),
  )
  .map_err(|_| Status::ServiceUnavailable)?;
  cookies.add(session_cookie(token, is_https.0));
  Ok(NoContent)
}

#[post("/logout")]
pub fn logout(
  _viewer: Viewer,
  cookies: &CookieJar<'_>,
  config: &State<AppConfig>,
) -> Result<NoContent, Status> {
  if let Some(hash) = session_token_hash(cookies) {
    let conn = config.pool.get().map_err(|_| Status::ServiceUnavailable)?;
    db::delete_session(&conn, &hash).map_err(|_| Status::ServiceUnavailable)?;
  }
  cookies.remove(Cookie::build(SESSION_COOKIE).path("/"));
  Ok(NoContent)
}

#[derive(Deserialize)]
#[serde(crate = "rocket::serde")]
pub struct PasswordInput {
  current: String,
  new: String,
}

// Change one's own password, which logs out all other devices. 403 when the
// current password is wrong, 422 when the new one is too short.
#[post("/password", data = "<input>")]
pub async fn change_password(
  viewer: Viewer,
  input: Json<PasswordInput>,
  cookies: &CookieJar<'_>,
  throttle: &State<LoginThrottle>,
  config: &State<AppConfig>,
) -> Result<NoContent, Status> {
  let user = viewer.0.ok_or(Status::NotFound)?;
  check_password_length(&input.new).map_err(|_| Status::UnprocessableEntity)?;
  throttle
    .authenticate(&config.pool, &user.name, &input.current)
    .await?;
  let new = input.new.clone();
  let hash = tokio::task::spawn_blocking(move || hash_password(&new))
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or(Status::InternalServerError)?;
  let conn = config.pool.get().map_err(|_| Status::ServiceUnavailable)?;
  let session = session_token_hash(cookies);
  db::set_password(&conn, user.id, &hash, session.as_deref())
    .map_err(|_| Status::ServiceUnavailable)?;
  Ok(NoContent)
}

#[derive(Serialize)]
#[serde(crate = "rocket::serde")]
pub struct LibraryChange {
  // How many songs were actually added or removed.
  changed: usize,
}

#[derive(Serialize)]
#[serde(crate = "rocket::serde")]
pub struct LibraryChangeResponse {
  data: LibraryChange,
}

type LibraryResult = Result<Json<LibraryChangeResponse>, Status>;

fn change_library(
  viewer: &Viewer,
  config: &AppConfig,
  tracks: Vec<&Track>,
  add: bool,
) -> LibraryResult {
  let user_id = viewer.id().ok_or(Status::NotFound)?;
  if tracks.is_empty() {
    return Err(Status::NotFound);
  }
  let paths: Vec<String> = tracks
    .iter()
    .map(|track| track.path.to_string_lossy().into_owned())
    .collect();
  let conn = config.pool.get().map_err(|_| Status::ServiceUnavailable)?;
  let changed = if add {
    db::add_to_library(&conn, user_id, &paths)
  } else {
    db::remove_from_library(&conn, user_id, &paths)
  }
  .map_err(|_| Status::ServiceUnavailable)?;
  Ok(Json(LibraryChangeResponse {
    data: LibraryChange { changed },
  }))
}

fn decode(segment: &str) -> String {
  urlencoding::decode(segment)
    .map(|s| s.into_owned())
    .unwrap_or_else(|_| segment.to_string())
}

fn change_artist(
  viewer: Viewer,
  config: &AppConfig,
  artist: &str,
  add: bool,
) -> LibraryResult {
  let catalog = config.catalog.read().unwrap();
  let tracks = catalog.tracks_by_artist(&decode(artist), &View::everything());
  change_library(&viewer, config, tracks, add)
}

fn change_genre(
  viewer: Viewer,
  config: &AppConfig,
  genre: &str,
  add: bool,
) -> LibraryResult {
  let catalog = config.catalog.read().unwrap();
  let tracks = catalog.tracks_by_genre(&decode(genre), &View::everything());
  change_library(&viewer, config, tracks, add)
}

fn change_song(
  viewer: Viewer,
  config: &AppConfig,
  artist: &str,
  song: &str,
  add: bool,
) -> LibraryResult {
  let catalog = config.catalog.read().unwrap();
  let track = catalog.find_track(&decode(artist), song);
  change_library(&viewer, config, track.into_iter().collect(), add)
}

// Add songs of the catalog to one's library, or remove them from it: a single
// one, or all of an artist or genre.
#[put("/library/artists/<artist>")]
pub fn add_artist(
  artist: &str,
  viewer: Viewer,
  config: &State<AppConfig>,
) -> LibraryResult {
  change_artist(viewer, config, artist, true)
}

#[delete("/library/artists/<artist>")]
pub fn remove_artist(
  artist: &str,
  viewer: Viewer,
  config: &State<AppConfig>,
) -> LibraryResult {
  change_artist(viewer, config, artist, false)
}

#[put("/library/genres/<genre>")]
pub fn add_genre(
  genre: &str,
  viewer: Viewer,
  config: &State<AppConfig>,
) -> LibraryResult {
  change_genre(viewer, config, genre, true)
}

#[delete("/library/genres/<genre>")]
pub fn remove_genre(
  genre: &str,
  viewer: Viewer,
  config: &State<AppConfig>,
) -> LibraryResult {
  change_genre(viewer, config, genre, false)
}

#[put("/library/artists/<artist>/songs/<song>")]
pub fn add_song(
  artist: &str,
  song: &str,
  viewer: Viewer,
  config: &State<AppConfig>,
) -> LibraryResult {
  change_song(viewer, config, artist, song, true)
}

#[delete("/library/artists/<artist>/songs/<song>")]
pub fn remove_song(
  artist: &str,
  song: &str,
  viewer: Viewer,
  config: &State<AppConfig>,
) -> LibraryResult {
  change_song(viewer, config, artist, song, false)
}

pub fn routes() -> Vec<rocket::Route> {
  routes![
    get_session,
    login,
    logout,
    change_password,
    add_artist,
    remove_artist,
    add_genre,
    remove_genre,
    add_song,
    remove_song,
  ]
}

// Command line ---------------------------------------------------------------

const USAGE: &str = "\
Usage: tunediver-api user <command>

  list                       List the accounts
  add NAME                   Create an account
  passwd NAME                Set a new password, ending all sessions
  remove NAME --yes          Delete an account with its library and playlists

`add` and `passwd` read the password from the first line of standard input.

The first account gets the existing playlists and all songs, including those
added to the music directory later. Others pick theirs from the catalog.

The database is that of the server's configuration (ROCKET_DB_PATH). Changes
apply to a running server.";

fn check_password_length(password: &str) -> Result<(), String> {
  if password.chars().count() < MIN_PASSWORD_LENGTH {
    return Err(format!(
      "The password needs at least {MIN_PASSWORD_LENGTH} characters"
    ));
  }
  Ok(())
}

fn read_password() -> Result<String, String> {
  let mut line = String::new();
  std::io::stdin()
    .read_line(&mut line)
    .map_err(|e| format!("Could not read the password: {e}"))?;
  let password = line.trim_end_matches(['\r', '\n']).to_string();
  check_password_length(&password)?;
  Ok(password)
}

pub fn run_command(args: &[String], pool: &db::Pool) -> Result<(), String> {
  let conn = pool.get().map_err(|e| e.to_string())?;
  let db_error = |e: rusqlite::Error| format!("Database error: {e}");
  let find = |name: &str| {
    db::find_user(&conn, name)
      .map_err(db_error)?
      .map(|(user, _)| user)
      .ok_or_else(|| format!("There is no account named {name}"))
  };
  let args: Vec<&str> = args.iter().map(String::as_str).collect();
  match args[..] {
    ["list"] => {
      for user in db::list_users(&conn).map_err(db_error)? {
        println!(
          "{}\t{} song(s)\t{} playlist(s){}",
          user.name,
          user.songs,
          user.playlists,
          if user.gets_new_songs {
            "\tgets new songs"
          } else {
            ""
          }
        );
      }
      Ok(())
    }
    ["add", name] => {
      let name = name.trim();
      if name.is_empty() || name.starts_with('-') {
        return Err(format!("Invalid account name: {name:?}"));
      }
      if db::find_user(&conn, name).map_err(db_error)?.is_some() {
        return Err(format!("There already is an account named {name}"));
      }
      let hash = hash_password(&read_password()?)?;
      db::create_user(&conn, name, &hash, now_unix_secs())
        .map(|_| ())
        .map_err(db_error)
    }
    ["passwd", name] => {
      let user = find(name)?;
      let hash = hash_password(&read_password()?)?;
      db::set_password(&conn, user.id, &hash, None).map_err(db_error)
    }
    ["remove", name, "--yes"] => {
      let user = find(name)?;
      db::delete_user(&conn, user.id).map_err(db_error)
    }
    _ => Err(USAGE.to_string()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn passwords_verify_only_against_their_own_hash() {
    let hash = hash_password("correct horse").unwrap();
    assert!(password_matches("correct horse", &hash));
    assert!(!password_matches("wrong horse", &hash));
    assert!(!password_matches("correct horse", "not a hash"));
  }
}
