mod actions;
mod progress;
mod session;

use std::{
    borrow::Cow,
    fs,
    hash::{BuildHasher, RandomState},
    io::{self, Cursor, ErrorKind, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use zxs_core::{Error, METADATA_LIMIT, Profile, Remote, Result, invalid};

use self::session::Access;

const CSS_MIME: &str = "text/css; charset=utf-8";
const JS_MIME: &str = "text/javascript; charset=utf-8";
const JSON_MIME: &str = "application/json; charset=utf-8";
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

fn asset(url: &str) -> Option<Reply> {
    let (data, mime): (&[u8], &str) = match url {
        "/" => (include_bytes!("ui/index.html"), "text/html; charset=utf-8"),
        "/app-icon.png" => (include_bytes!("ui/app-icon.png"), "image/png"),
        "/style.css" => (include_bytes!("ui/style.css"), CSS_MIME),
        "/components.css" => (include_bytes!("ui/components.css"), CSS_MIME),
        "/app.js" => (include_bytes!("ui/app.js"), JS_MIME),
        "/api.js" => (include_bytes!("ui/api.js"), JS_MIME),
        "/requests.js" => (include_bytes!("ui/requests.js"), JS_MIME),
        "/progress.js" => (include_bytes!("ui/progress.js"), JS_MIME),
        "/view.js" => (include_bytes!("ui/view.js"), JS_MIME),
        "/widgets.js" => (include_bytes!("ui/widgets.js"), JS_MIME),
        _ => return None,
    };
    Some(file(data, mime))
}

struct Ui {
    root: RwLock<PathBuf>,
    authority: String,
    access: Access,
    auth: Mutex<Auth>,
    targets: RandomState,
    target_generation: AtomicU64,
    transfers: progress::Transfers,
}

#[derive(Default)]
struct Auth {
    connected: Option<(Profile, Remote)>,
    pending: Option<Arc<()>>,
}

pub fn run(root: &Path) -> Result<()> {
    let root = match fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => std::path::absolute(root)?,
        Err(error) => return Err(error.into()),
    };
    let server = Server::http("127.0.0.1:0").map_err(|error| invalid(error.to_string()))?;
    let address = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| invalid("loopback address required"))?;
    let (access, secret) = Access::new(address.port())?;
    let state = Ui {
        root: RwLock::new(root),
        authority: address.to_string(),
        access,
        auth: Mutex::default(),
        targets: RandomState::new(),
        target_generation: AtomicU64::new(0),
        transfers: progress::Transfers::default(),
    };
    let url = format!("http://{}/#{secret}", state.authority);
    writeln!(io::stdout().lock(), "{url}")?;
    if let Err(error) = open_browser(&url) {
        eprintln!("Could not open the browser: {error}");
    }
    std::thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| {
                for incoming in server.incoming_requests() {
                    if let Err(error) = dispatch(&state, incoming) {
                        eprintln!("local UI: {error}");
                    }
                }
            });
        }
    });
    Ok(())
}

fn dispatch(state: &Ui, mut request: Request) -> Result<()> {
    let mut response = route(state, &mut request).unwrap_or_else(|error| error_response(&error));
    for (name, value) in [
        ("Content-Security-Policy", CSP),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        ("Cache-Control", "private, no-store"),
    ] {
        response.add_header(header(name, value)?);
    }
    request.respond(response)?;
    Ok(())
}

type Reply = Response<Box<dyn std::io::Read + Send>>;

fn route(state: &Ui, request: &mut Request) -> Result<Reply> {
    if read_header(request, "host") != Some(&state.authority) {
        return Err(http_error(403, "invalid loopback host"));
    }
    if request.method() == &Method::Post
        && read_header(request, "origin").and_then(|origin| origin.strip_prefix("http://"))
            != Some(&state.authority)
    {
        return Err(http_error(403, "invalid loopback origin"));
    }
    if request.method() == &Method::Get
        && let Some(response) = asset(request.url())
    {
        return Ok(response);
    }
    match (request.method(), request.url()) {
        (Method::Post, "/access") => state.access.authorize(request),
        _ if !state.access.valid(request) => {
            Err(http_error(401, "open the one-time URL from zxs-cli ui"))
        }
        (Method::Post, "/api") => {
            let id = read_header(request, "x-zxs-transfer").map(str::to_owned);
            let observer = state.transfers.start(id.as_deref())?;
            let response = actions::api(state, request, observer);
            state.transfers.finish(id.as_deref());
            response
        }
        (Method::Get, path) if path.starts_with("/transfer/") => state.transfers.read(&path[10..]),
        _ => Err(http_error(404, "route not found")),
    }
}

impl Ui {
    fn target(&self, root: &Path, profile: Option<&Profile>) -> String {
        let key = (
            root,
            profile,
            self.target_generation.load(Ordering::Relaxed),
        );
        format!("{:016x}", self.targets.hash_one(key))
    }

    fn targeted_profile(&self, root: &Path, target: Option<&str>) -> Result<Option<Profile>> {
        let profile = Profile::load()?;
        if target != Some(self.target(root, profile.as_ref()).as_str()) {
            return Err(target_changed());
        }
        Ok(profile)
    }

    fn lock_root(&self) -> Result<RwLockReadGuard<'_, PathBuf>> {
        self.root.read().map_err(|error| invalid(error.to_string()))
    }

    fn lock_root_mut(&self) -> Result<RwLockWriteGuard<'_, PathBuf>> {
        self.root
            .write()
            .map_err(|error| invalid(error.to_string()))
    }

    fn retire_target(&self) {
        self.target_generation.fetch_add(1, Ordering::Relaxed);
    }

    fn lock_auth(&self) -> Result<MutexGuard<'_, Auth>> {
        self.auth.lock().map_err(|error| invalid(error.to_string()))
    }

    fn remote(&self, profile: Option<Profile>) -> Result<Remote> {
        let mut auth = self.lock_auth()?;
        if let Some((cached, remote)) = &auth.connected
            && Some(cached) == profile.as_ref()
            && !remote.needs_credentials()
        {
            return Ok(remote.clone());
        }
        check_current_profile(profile.as_ref())?;
        let retired = auth.connected.take().map(|(_, remote)| remote);
        let result = match profile {
            Some(profile) => profile.remote().inspect(|remote| {
                auth.connected = Some((profile, remote.clone()));
            }),
            None => Err(http_error(401, "connect to a zxs-s server")),
        };
        drop(auth);
        revoke(retired);
        result
    }
}

fn revoke(remote: Option<Remote>) {
    if let Some(remote) = remote {
        let _ = remote.logout();
    }
}

fn check_current_profile(expected: Option<&Profile>) -> Result<()> {
    if Profile::load()?.as_ref() != expected {
        return Err(target_changed());
    }
    Ok(())
}

fn target_changed() -> Error {
    Error::LocalConflict("工作区或服务器已切换，请刷新后重试。".into())
}

fn open_browser(url: &str) -> Result<()> {
    if cfg!(windows) {
        start_opener(Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", url]))
    } else {
        open_target(Path::new(url))
    }
}

fn open_target(target: &Path) -> Result<()> {
    let opener = match std::env::consts::OS {
        "macos" => "open",
        "windows" => "explorer.exe",
        _ => "xdg-open",
    };
    start_opener(Command::new(opener).arg(shell_compatible_path(target).as_os_str()))
}

fn shell_compatible_path(target: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    return shell_path(target).map_or(Cow::Borrowed(target), Cow::Owned);
    #[cfg(not(windows))]
    Cow::Borrowed(target)
}

#[cfg(any(windows, test))]
fn shell_path(target: &Path) -> Option<PathBuf> {
    let raw = target.to_str()?.strip_prefix(r"\\?\")?;
    let ordinary = if let Some(unc) = raw.strip_prefix(r"UNC\") {
        format!(r"\\{unc}")
    } else if matches!(raw.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\', ..]) {
        raw.into()
    } else {
        return None;
    };
    // Extended paths can name files which a plain Win32 path would resolve differently.
    (ordinary.encode_utf16().count() < 260
        && !ordinary.split('\\').any(|part| part.ends_with(['.', ' '])))
    .then(|| PathBuf::from(ordinary))
}

fn start_opener(command: &mut Command) -> Result<()> {
    #[cfg(target_os = "linux")]
    std::os::unix::process::CommandExt::process_group(command, 0);
    let mut child = command.stdin(Stdio::null()).spawn()?;
    std::thread::Builder::new().spawn(move || child.wait())?;
    Ok(())
}

fn read_header<'a>(request: &'a Request, key: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(key))
        .map(|header| header.value.as_str())
}

fn header(name: &str, value: &str) -> Result<Header> {
    Header::from_bytes(name.as_bytes(), value.as_bytes())
        .map_err(|()| invalid("invalid response header"))
}

fn json_input<T: serde::de::DeserializeOwned>(request: &mut Request, limit: usize) -> Result<T> {
    use std::io::Read;
    if read_header(request, "content-type") != Some("application/json") {
        return Err(invalid("application/json required"));
    }
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid(format!("request body exceeds {limit} bytes")));
    }
    serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))
}

fn file(data: impl AsRef<[u8]> + Send + 'static, mime: &str) -> Reply {
    let size = data.as_ref().len();
    let reader = Cursor::new(data);
    let mut reply = Response::new(StatusCode(200), Vec::new(), reader, Some(size), None);
    if let Ok(content_type) = header("Content-Type", mime) {
        reply.add_header(content_type);
    }
    reply.boxed()
}

fn json_response(value: &serde_json::Value) -> Reply {
    file(value.to_string(), JSON_MIME)
}

fn serialize(value: impl serde::Serialize) -> Result<Reply> {
    Ok(file(serde_json::to_vec(&value)?, JSON_MIME))
}

fn error_response(error: &Error) -> Reply {
    let (code, expected) = match error {
        Error::CommitConflict(_, target) => (Some("commit_conflict"), Some(target)),
        Error::CheckoutConflict => (Some("checkout_conflict"), None),
        Error::CheckoutInterrupted => (Some("checkout_interrupted"), None),
        Error::RemoteConflict { .. } | Error::Remote { status: 409, .. } => {
            (Some("remote_conflict"), None)
        }
        _ => (None, None),
    };
    json_response(&serde_json::json!({
        "message": error.to_string(),
        "code": code,
        "reason": error.conflict_reason(),
        "expected_container": expected,
    }))
    .with_status_code(StatusCode(error.status()))
}

fn http_error(status: u16, message: &str) -> Error {
    Error::Remote {
        status,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_paths_preserve_drive_unc_and_special_names() {
        for (input, expected) in [
            (r"\\?\C:\工作区\A.txt", r"C:\工作区\A.txt"),
            (r"\\?\UNC\nas\共享\A.txt", r"\\nas\共享\A.txt"),
        ] {
            assert_eq!(
                shell_path(Path::new(input)).as_deref(),
                Some(Path::new(expected))
            );
        }
        for input in [
            r"\\?\Volume{abc}\A.txt",
            r"\\?\C:\trailing.\a",
            r"C:\already-normal",
        ] {
            assert!(shell_path(Path::new(input)).is_none());
        }
        assert!(shell_path(Path::new(&format!(r"\\?\C:\{}", "a".repeat(257)))).is_none());
    }
}
