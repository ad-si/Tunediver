// End-to-end tests of a server with accounts: real requests against the real
// routes, on a temporary music directory and database.

use std::fs;
use std::path::{Path, PathBuf};

use rocket::http::{ContentType, Cookie, Header, Status};
use rocket::local::blocking::{Client, LocalResponse};
use serde_json::{json, Value};

use crate::{build_rocket, db};

const TOKEN: &str = "test-token";
const PASSWORD: &str = "correct horse";

struct Server {
  client: Client,
  music: PathBuf,
}

// A server whose music directory holds the given files, each a copy of a
// different example song, with the first scan completed.
fn server(name: &str, files: &[&str]) -> Server {
  let dir = std::env::temp_dir().join(format!("tunediver-accounts-{name}"));
  let _ = fs::remove_dir_all(&dir);
  let music = dir.join("music");
  fs::create_dir_all(&music).unwrap();

  let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../example_music");
  let mut songs: Vec<PathBuf> = fs::read_dir(examples)
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .collect();
  songs.sort();
  for (file, song) in files.iter().zip(songs) {
    let target = music.join(file);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::copy(song, target).unwrap();
  }

  let figment = rocket::Config::figment()
    .merge(("music_path", music.to_str().unwrap()))
    .merge(("db_path", dir.join("test.db").to_str().unwrap()))
    .merge(("require_login", true))
    .merge(("api_token", TOKEN))
    .merge(("log_level", "off"));
  let client = Client::untracked(build_rocket(figment)).unwrap();
  let server = Server { client, music };
  server.wait_for_scan();
  server
}

fn bearer() -> Header<'static> {
  Header::new("Authorization", format!("Bearer {TOKEN}"))
}

fn json_of(response: LocalResponse<'_>) -> Value {
  assert_eq!(response.status(), Status::Ok);
  serde_json::from_str(&response.into_string().unwrap()).unwrap()
}

impl Server {
  fn conn(&self) -> db::Conn {
    let config = self.client.rocket().state::<crate::AppConfig>().unwrap();
    config.pool.get().unwrap()
  }

  fn wait_for_scan(&self) {
    loop {
      let status = self
        .client
        .get("/api/scan-status")
        .header(bearer())
        .dispatch();
      if json_of(status)["data"]["scanning"] == false {
        return;
      }
      std::thread::sleep(std::time::Duration::from_millis(20));
    }
  }

  fn rescan(&self) {
    let response = self.client.post("/api/reload").header(bearer()).dispatch();
    assert_eq!(response.status(), Status::Ok);
    self.wait_for_scan();
  }

  fn add_user(&self, name: &str) {
    let hash = crate::users::hash_password(PASSWORD).unwrap();
    db::create_user(&self.conn(), name, &hash, 1).unwrap();
  }

  fn try_login(&self, name: &str, password: &str) -> LocalResponse<'_> {
    self
      .client
      .post("/api/login")
      .header(ContentType::JSON)
      .body(json!({"name": name, "password": password}).to_string())
      .dispatch()
  }

  fn login(&self, name: &str) -> Cookie<'static> {
    let response = self.try_login(name, PASSWORD);
    assert_eq!(response.status(), Status::NoContent);
    let cookies = response.cookies();
    cookies
      .get("tunediver_session")
      .unwrap()
      .clone()
      .into_owned()
  }

  fn get(&self, session: &Cookie<'static>, url: &str) -> Value {
    let request = self.client.get(url.to_string()).cookie(session.clone());
    json_of(request.dispatch())["data"].take()
  }

  fn song_count(&self, session: &Cookie<'static>, url: &str) -> usize {
    self.get(session, url).as_array().unwrap().len()
  }
}

#[test]
fn every_api_route_requires_a_login() {
  let server = server("routes", &["a.mp3"]);
  let public = ["/api/session", "/api/login"];
  let mut checked = 0;
  for route in server.client.rocket().routes() {
    let uri = route.uri.path().to_string();
    if !uri.starts_with("/api") || public.contains(&uri.as_str()) {
      continue;
    }
    // Fill in parameters: "/api/playlists/<id>" -> "/api/playlists/0"
    let url: Vec<&str> = uri
      .split('/')
      .map(|part| if part.starts_with('<') { "0" } else { part })
      .collect();
    // Bodies are only parsed after the guards, so none is needed.
    let response = server.client.req(route.method, url.join("/")).dispatch();
    assert_eq!(
      response.status(),
      Status::Unauthorized,
      "{} {uri}",
      route.method
    );
    checked += 1;
  }
  assert!(checked > 25, "only {checked} routes checked");
}

#[test]
fn sessions_start_and_end() {
  let server = server("sessions", &["a.mp3"]);
  server.add_user("me");

  let session = json_of(server.client.get("/api/session").dispatch());
  assert_eq!(session["data"]["login_required"], true);
  assert_eq!(session["data"]["user"], Value::Null);

  assert_eq!(server.try_login("me", "wrong").status(), Status::Forbidden);
  assert_eq!(
    server.try_login("who", PASSWORD).status(),
    Status::Forbidden
  );

  let cookie = server.login("ME");
  assert_eq!(server.get(&cookie, "/api/session")["user"], "me");
  let forged = Cookie::new("tunediver_session", "0".repeat(64));
  let response = server.client.get("/api/songs").cookie(forged).dispatch();
  assert_eq!(response.status(), Status::Unauthorized);

  let logout = server.client.post("/api/logout").cookie(cookie.clone());
  assert_eq!(logout.dispatch().status(), Status::NoContent);
  let response = server.client.get("/api/songs").cookie(cookie).dispatch();
  assert_eq!(response.status(), Status::Unauthorized);
}

#[test]
fn changing_the_password_ends_other_sessions() {
  let server = server("password", &["a.mp3"]);
  server.add_user("me");
  let (here, elsewhere) = (server.login("me"), server.login("me"));
  let change = |current: &str, new: &str| {
    server
      .client
      .post("/api/password")
      .header(ContentType::JSON)
      .cookie(here.clone())
      .body(json!({"current": current, "new": new}).to_string())
      .dispatch()
      .status()
  };
  assert_eq!(change("wrong", "battery staple"), Status::Forbidden);
  assert_eq!(change(PASSWORD, "short"), Status::UnprocessableEntity);
  assert_eq!(change(PASSWORD, "battery staple"), Status::NoContent);

  assert_eq!(server.song_count(&here, "/api/songs"), 1);
  let response = server.client.get("/api/songs").cookie(elsewhere).dispatch();
  assert_eq!(response.status(), Status::Unauthorized);
  assert_eq!(server.try_login("me", PASSWORD).status(), Status::Forbidden);
}

#[test]
fn users_see_their_library_and_can_extend_it() {
  let server = server("library", &["a.mp3", "b.mp3", "c.mp3"]);
  server.add_user("me");
  server.add_user("dad");
  let (me, dad) = (server.login("me"), server.login("dad"));

  assert_eq!(server.song_count(&me, "/api/songs"), 3);
  assert_eq!(server.song_count(&dad, "/api/songs"), 0);
  assert_eq!(server.song_count(&dad, "/api/songs?scope=all"), 3);

  let all = server.get(&dad, "/api/songs?scope=all");
  let song = all
    .as_array()
    .unwrap()
    .iter()
    .find(|song| song["in_library"] == false)
    .unwrap();
  let song_path = format!(
    "artists/{}/songs/{}",
    song["artist_slug"].as_str().unwrap(),
    song["slug"].as_str().unwrap()
  );
  let library_url = format!("/api/library/{song_path}");
  let detail_url = format!("/api/{song_path}");

  // Songs outside the library can be looked at and played before adding them.
  assert_eq!(server.get(&dad, &detail_url)["in_library"], false);
  let src = song["src"].as_str().unwrap().to_string();
  let audio = server.client.get(src).cookie(dad.clone()).dispatch();
  assert_eq!(audio.status(), Status::Ok);

  let put = server.client.put(library_url.clone()).cookie(dad.clone());
  assert_eq!(json_of(put.dispatch())["data"]["changed"], 1);
  assert_eq!(server.get(&dad, &detail_url)["in_library"], true);
  assert_eq!(server.song_count(&dad, "/api/songs"), 1);

  // Removing it again affects nobody else.
  let delete = server.client.delete(library_url).cookie(dad.clone());
  assert_eq!(json_of(delete.dispatch())["data"]["changed"], 1);
  assert_eq!(server.song_count(&dad, "/api/songs"), 0);
  assert_eq!(server.song_count(&me, "/api/songs"), 3);

  // A whole artist at once, with the counts the UI offers it by.
  let artist = song["artist_slug"].as_str().unwrap();
  let info_url = format!("/api/artists/{artist}");
  let total = server.get(&dad, &info_url)["catalog_count"].clone();
  let put = server.client.put(format!("/api/library/artists/{artist}"));
  json_of(put.cookie(dad.clone()).dispatch());
  let info = server.get(&dad, &info_url);
  assert_eq!(info["library_count"], total);
  assert_eq!(info["song_count"], total);

  let unknown = server.client.put("/api/library/artists/Nobody").cookie(dad);
  assert_eq!(unknown.dispatch().status(), Status::NotFound);
}

#[test]
fn playlists_are_private() {
  let server = server("playlists", &["a.mp3"]);
  server.add_user("me");
  server.add_user("dad");
  let (me, dad) = (server.login("me"), server.login("dad"));

  let create = server
    .client
    .post("/api/playlists")
    .header(ContentType::JSON)
    .cookie(me.clone())
    .body(json!({"name": "Mine"}).to_string())
    .dispatch();
  assert_eq!(create.status(), Status::Created);
  let url = create.headers().get_one("Location").unwrap().to_string();

  assert_eq!(server.get(&me, "/api/playlists")[0]["name"], "Mine");
  assert_eq!(server.song_count(&dad, "/api/playlists"), 0);
  for request in [server.client.get(&url), server.client.delete(&url)] {
    let response = request.cookie(dad.clone()).dispatch();
    assert_eq!(response.status(), Status::NotFound);
  }
  assert_eq!(server.get(&me, &url)["name"], "Mine");
}

#[test]
fn scans_assign_new_files_and_follow_moved_ones() {
  let server = server("scan", &["a.mp3", "b.mp3"]);
  server.add_user("me");
  server.add_user("dad");
  let library = |name: &str| {
    let conn = server.conn();
    let (user, _) = db::find_user(&conn, name).unwrap().unwrap();
    let mut files: Vec<String> = db::load_library(&conn, user.id)
      .unwrap()
      .iter()
      .map(|path| {
        let path = Path::new(path).strip_prefix(&server.music).unwrap();
        path.to_str().unwrap().to_string()
      })
      .collect();
    files.sort();
    files
  };
  assert_eq!(library("me"), ["a.mp3", "b.mp3"]);

  assert!(library("dad").is_empty());

  // A new file goes to the first account; others pick it from the catalog.
  let new = server.music.join("new.mp3");
  fs::copy(server.music.join("a.mp3"), &new).unwrap();
  server.rescan();
  assert_eq!(library("me"), ["a.mp3", "b.mp3", "new.mp3"]);
  assert!(library("dad").is_empty());

  // A moved file stays in exactly the libraries it was in.
  let ids: Vec<i64> = ["me", "dad"]
    .iter()
    .map(|name| db::find_user(&server.conn(), name).unwrap().unwrap().0.id)
    .collect();
  let paths = [new.to_str().unwrap().to_string()];
  db::remove_from_library(&server.conn(), ids[0], &paths).unwrap();
  db::add_to_library(&server.conn(), ids[1], &paths).unwrap();
  fs::rename(&new, server.music.join("moved.mp3")).unwrap();
  server.rescan();
  assert_eq!(library("dad"), ["moved.mp3"]);
  assert_eq!(library("me"), ["a.mp3", "b.mp3"]);
}
