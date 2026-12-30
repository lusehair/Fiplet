//! Likes sent to a fip-server, which adds them to the favorites of a Radio
//! France account and, from there, to a YouTube Music playlist.

use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use ureq::http::{Response, Uri};
use ureq::{Body, RequestBuilder};

use crate::config;
use crate::i18n::tr;
use crate::likes;
use crate::model::{AppEvent, EventSender, NowPlaying};
use crate::stations::STATIONS;

/// Whether the app was built with `./bundle.sh -ytmusic`. A constant rather than
/// conditional compilation, so that every build checks this code.
pub const ENABLED: bool = cfg!(feature = "ytmusic");

/// Port of the server when only its IP or name is given.
const DEFAULT_PORT: u16 = 3000;

/// Seconds to wait before each attempt at sending a like. The server looks for
/// the track among the last ten of its station: no point in insisting for long.
const ATTEMPTS: [u64; 6] = [0, 5, 30, 120, 300, 600];

/// Why the likes don't get through.
#[derive(Debug, PartialEq)]
pub enum Error {
    BadAddress,
    /// No answer, or a temporary failure: worth another try.
    Unreachable(String),
    BadToken,
    /// Not a fip-server, or one that refuses this like.
    Unexpected(u16),
    /// The server works, but its session on this site is missing or expired.
    Session(&'static str),
}

impl Error {
    /// In a few words, for the menu.
    pub fn summary(&self) -> String {
        match self {
            Error::BadAddress => tr("adresse du serveur invalide", "invalid server address").into(),
            Error::Unreachable(_) => tr("serveur injoignable", "server unreachable").into(),
            Error::BadToken => {
                tr("token refusé par le serveur", "token refused by the server").into()
            }
            Error::Unexpected(code) => format!(
                "{} (HTTP {code})",
                tr("réponse inattendue du serveur", "unexpected server answer")
            ),
            Error::Session(site) => {
                format!(
                    "{} {site}",
                    tr("session à renouveler :", "session to renew:")
                )
            }
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary())?;
        match self {
            Error::Unreachable(why) => write!(f, " ({why})"),
            _ => Ok(()),
        }
    }
}

/// True if there is a server to send the likes to.
pub fn is_configured() -> bool {
    ENABLED && !config::load_settings().server_address.trim().is_empty()
}

/// Sends a like in the background, and reports how it went after each attempt.
/// Does nothing if there is no server.
pub fn send_like(np: NowPlaying, events: EventSender) {
    if !is_configured() {
        return;
    }
    spawn(move || {
        for delay in ATTEMPTS {
            std::thread::sleep(Duration::from_secs(delay));
            // Removed from the favorites in the meantime, or no more server.
            if !likes::contains(&np) || !is_configured() {
                return;
            }
            // The server takes likes even if it cannot do anything with them.
            let result = Server::from_settings().and_then(|server| {
                server.like(&np)?;
                server.check()
            });
            if let Err(e) = &result {
                log!("server: like not sent: {e}");
            }
            let retry = matches!(result, Err(Error::Unreachable(_)));
            events.send(AppEvent::LikeSent(result));
            if !retry {
                return;
            }
        }
    });
}

/// Checks in the background that the server can be used. `id` is sent back with
/// the result.
pub fn check(id: u32, events: EventSender) {
    spawn(move || {
        let result = Server::from_settings().and_then(|server| server.check());
        events.send(AppEvent::ServerChecked { id, result });
    });
}

fn spawn(work: impl FnOnce() + Send + 'static) {
    let thread = std::thread::Builder::new().name("server".into());
    if let Err(e) = thread.spawn(work) {
        log!("server: cannot start a thread: {e}");
    }
}

struct Server {
    /// Without a trailing slash.
    url: String,
    token: String,
}

/// What we need from `GET /api/status`.
#[derive(Deserialize)]
struct Status {
    rf: Session,
    yt: Session,
    config: SessionFiles,
}

#[derive(Deserialize)]
struct Session {
    /// Unknown until the server has used it.
    valid: Option<bool>,
}

#[derive(Deserialize)]
struct SessionFiles {
    rf_present: bool,
    yt_present: bool,
}

impl Server {
    fn from_settings() -> Result<Self, Error> {
        let settings = config::load_settings();
        Self::new(&settings.server_address, &settings.server_token)
    }

    fn new(address: &str, token: &str) -> Result<Self, Error> {
        Ok(Self {
            url: base_url(address).ok_or(Error::BadAddress)?,
            token: token.trim().into(),
        })
    }

    fn like(&self, np: &NowPlaying) -> Result<(), Error> {
        let like = serde_json::json!({
            "title": np.title,
            "artist": np.artist,
            // Tells the server on which page to look for the track.
            "station": STATIONS[np.station_index].name,
        });
        let request = http().post(format!("{}/api/likes", self.url));
        match answer(self.authorize(request).send_json(like)) {
            // Already a favorite, or sent by an attempt whose answer got lost.
            Err(Error::Unexpected(409)) => Ok(()),
            result => result.map(|_| ()),
        }
    }

    /// Checks the address, the token, and the sessions that the server needs.
    fn check(&self) -> Result<(), Error> {
        let request = http().get(format!("{}/api/status", self.url));
        let mut response = answer(self.authorize(request).call())?;
        let code = response.status().as_u16();
        let status: Status = response
            .body_mut()
            .read_json()
            .map_err(|_| Error::Unexpected(code))?;
        let usable = |present: bool, session: Session| present && session.valid != Some(false);
        if !usable(status.config.rf_present, status.rf) {
            return Err(Error::Session("Radio France"));
        }
        if !usable(status.config.yt_present, status.yt) {
            return Err(Error::Session("YouTube Music"));
        }
        Ok(())
    }

    fn authorize<B>(&self, request: RequestBuilder<B>) -> RequestBuilder<B> {
        if self.token.is_empty() {
            return request;
        }
        request.header("Authorization", format!("Bearer {}", self.token))
    }
}

/// Base URL for what the user typed: an IP or a name, with or without a port, or
/// a full URL (needed for HTTPS).
fn base_url(address: &str) -> Option<String> {
    let address = address.trim();
    let is_url = address.contains("://");
    let uri: Uri = if is_url {
        address.parse().ok()?
    } else {
        format!("http://{address}").parse().ok()?
    };
    let scheme = uri
        .scheme_str()
        .filter(|s| matches!(*s, "http" | "https"))?;
    let host = uri.host().filter(|h| !h.is_empty())?;
    let port = match uri.port_u16() {
        Some(port) => format!(":{port}"),
        // There is something else than a port next to the host.
        None if uri.authority()?.as_str() != host => return None,
        None if is_url => String::new(),
        None => format!(":{DEFAULT_PORT}"),
    };
    let path = uri.path().trim_end_matches('/');
    Some(format!("{scheme}://{host}{port}{path}"))
}

fn answer(result: Result<Response<Body>, ureq::Error>) -> Result<Response<Body>, Error> {
    match result {
        Ok(response) => match response.status().as_u16() {
            200..=299 => Ok(response),
            401 | 403 => Err(Error::BadToken),
            code @ 500.. => Err(Error::Unreachable(format!("HTTP {code}"))),
            code => Err(Error::Unexpected(code)),
        },
        // Characters that a header cannot hold: only the token may have some.
        Err(ureq::Error::Http(_)) => Err(Error::BadToken),
        Err(e) => Err(Error::Unreachable(e.to_string())),
    }
}

fn http() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(15)))
            .max_idle_connections(0)
            // Following one would turn the POST into a GET without the token.
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(crate::USER_AGENT)
            .build()
            .new_agent()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    /// A server that answers a single request, which the thread returns.
    fn serve(status: &str, body: &str) -> (Server, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nLocation: http://{address}/\r\n\r\n{body}",
            body.len()
        );
        let thread = std::thread::spawn(move || {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                stream.read_line(&mut request).unwrap();
            }
            let length = request
                .to_lowercase()
                .split_once("content-length: ")
                .map_or(0, |(_, l)| l.lines().next().unwrap().parse().unwrap());
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            stream.get_mut().write_all(response.as_bytes()).unwrap();
            request + &String::from_utf8(body).unwrap()
        });
        (Server::new(&address, " secret ").unwrap(), thread)
    }

    #[test]
    fn addresses_are_completed_or_refused() {
        for (typed, url) in [
            ("192.168.1.50", "http://192.168.1.50:3000"),
            (" nas.local:8080 ", "http://nas.local:8080"),
            ("[fe80::1]", "http://[fe80::1]:3000"),
            ("http://192.168.1.50:3000/", "http://192.168.1.50:3000"),
            ("https://fip.example.org", "https://fip.example.org"),
            ("https://example.org/fip/", "https://example.org/fip"),
        ] {
            assert_eq!(base_url(typed).as_deref(), Some(url), "{typed}");
        }
        for typed in [
            "",
            "a b",
            "ftp://nas",
            "https:/nas",
            "nas:",
            "nas:99999",
            "http://",
        ] {
            assert_eq!(base_url(typed), None, "{typed}");
        }
    }

    #[test]
    fn a_like_is_sent_with_its_station_and_the_token() {
        let (server, request) = serve("201 Created", "{}");
        let np = NowPlaying {
            title: "L'éternité".into(),
            artist: "A & B".into(),
            station_index: 1,
            cover_url: None,
        };
        assert_eq!(server.like(&np), Ok(()));
        let request = request.join().unwrap();
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("POST /api/likes HTTP/1.1\r\n"));
        assert!(
            headers
                .to_lowercase()
                .contains("authorization: bearer secret")
        );
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"title": "L'éternité", "artist": "A & B", "station": "FIP Rock"})
        );
    }

    #[test]
    fn only_temporary_failures_are_worth_another_try() {
        let unreachable = |why: &str| Err(Error::Unreachable(why.into()));
        for (status, expected) in [
            ("409 Conflict", Ok(())),
            ("400 Bad Request", Err(Error::Unexpected(400))),
            ("401 Unauthorized", Err(Error::BadToken)),
            // Not followed: it would list the likes instead of adding one.
            ("301 Moved Permanently", Err(Error::Unexpected(301))),
            ("502 Bad Gateway", unreachable("HTTP 502")),
        ] {
            let (server, request) = serve(status, "{}");
            assert_eq!(server.like(&NowPlaying::default()), expected, "{status}");
            request.join().unwrap();
        }

        let mut server = Server::new("127.0.0.1:1", "").unwrap();
        let refused = server.like(&NowPlaying::default());
        assert!(matches!(refused, Err(Error::Unreachable(_))));
        server.token = "a\nb".into();
        assert_eq!(server.like(&NowPlaying::default()), Err(Error::BadToken));
    }

    #[test]
    fn a_check_covers_the_sessions_of_the_server() {
        let status = |rf: &str, yt: &str, yt_present: bool| {
            format!(
                r#"{{"now":1,"rf":{{"valid":{rf},"error":null}},"yt":{{"valid":{yt}}},
                "config":{{"rf_present":true,"yt_present":{yt_present}}},"failures":[]}}"#
            )
        };
        for (body, expected) in [
            (status("true", "true", true), Ok(())),
            (status("null", "null", true), Ok(())),
            (
                status("false", "false", true),
                Err(Error::Session("Radio France")),
            ),
            (
                status("true", "null", false),
                Err(Error::Session("YouTube Music")),
            ),
            // Some other web server.
            ("<html>".into(), Err(Error::Unexpected(200))),
        ] {
            let (server, request) = serve("200 OK", &body);
            assert_eq!(server.check(), expected, "{body}");
            assert!(request.join().unwrap().starts_with("GET /api/status "));
        }
    }
}
