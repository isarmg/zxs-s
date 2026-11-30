use std::{
    io::{self, BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use zxs_core::{Filter, Remote, Result, invalid};

fn request(listener: &TcpListener) -> io::Result<(TcpStream, String)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    };
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&mut socket);
    let mut head = String::new();
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 && line != "\r\n" {
        head.push_str(&line);
        line.clear();
    }
    Ok((socket, head))
}

fn fixture() -> Result<(TcpListener, Remote)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let remote = Remote::connect(&format!("http://{}", listener.local_addr()?))?;
    remote.use_password("fixture-password".into())?;
    Ok((listener, remote))
}

#[test]
fn disconnect_cancels_catalog_login_before_the_reply() -> Result<()> {
    let (listener, remote) = fixture()?;
    thread::scope(|scope| {
        let remote = &remote;
        let (catalog, cancelled) = mpsc::channel();
        scope.spawn(move || catalog.send(remote.list(&Filter::default())));
        let (pending, head) = request(&listener)?;
        assert!(head.starts_with("POST /sessions HTTP/1.1\r\n"));

        let (done, finished) = mpsc::channel();
        scope.spawn(move || done.send(remote.logout()));
        let outcome = finished.recv_timeout(Duration::from_secs(3));
        let cancellation = cancelled.recv_timeout(Duration::from_secs(2));

        // Release the fixture even when the old behavior never finished disconnecting.
        drop(pending);
        outcome.map_err(|_| invalid("disconnect waited on the pending login reply"))??;
        assert!(
            cancellation
                .map_err(|_| invalid("catalog remained blocked"))?
                .is_err()
        );
        assert!(
            listener
                .accept()
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );
        assert!(remote.needs_credentials());
        Ok(())
    })
}

#[test]
fn disconnect_revokes_an_established_session() -> Result<()> {
    let (listener, remote) = fixture()?;
    let token = "a".repeat(64);
    thread::scope(|scope| {
        let server = scope.spawn(|| -> io::Result<()> {
            let (mut login, head) = request(&listener)?;
            assert!(head.starts_with("POST /sessions HTTP/1.1\r\n"));
            let body = format!(r#"{{"token":"{token}"}}"#);
            write!(
                login,
                "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
            drop(login);

            let (mut logout, head) = request(&listener)?;
            assert!(head.starts_with("DELETE /sessions/current HTTP/1.1\r\n"));
            assert!(head.lines().any(|line| {
                line.split_once(": ").is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization")
                        && value.strip_prefix("Bearer ") == Some(token.as_str())
                })
            }));
            logout.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
            Ok(())
        });
        remote.authenticate()?;
        remote.logout()?;
        server
            .join()
            .map_err(|_| invalid("logout fixture panicked"))??;
        assert!(remote.needs_credentials());
        Ok(())
    })
}

#[test]
fn diagnostic_plain_socket_and_ureq_shutdown() -> Result<()> {
    use std::{io::Read, net::Shutdown};

    const WAIT: Duration = Duration::from_secs(2);
    let (raw_listener, _) = fixture()?;
    let raw = TcpStream::connect(raw_listener.local_addr()?)?;
    raw.set_read_timeout(Some(Duration::from_secs(10)))?;
    let bare = thread::scope(|scope| -> Result<_> {
        let (result, received) = mpsc::channel();
        let mut stream = &raw;
        scope.spawn(move || {
            stream.write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
            let _ = result.send(stream.read(&mut [0]));
            Ok::<_, io::Error>(())
        });
        let (peer, head) = request(&raw_listener)?;
        assert!(head.starts_with("GET /status HTTP/1.1\r\n"));
        thread::sleep(Duration::from_millis(50));
        let shutdown = raw.shutdown(Shutdown::Both);
        let client = received.recv_timeout(WAIT);
        drop(peer);
        Ok((shutdown, client))
    })?;

    let (http_listener, _) = fixture()?;
    let uri = format!("http://{}/sessions", http_listener.local_addr()?);
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_per_read(Some(Duration::from_secs(10)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let through_agent = thread::scope(|scope| -> Result<_> {
        let (result, received) = mpsc::channel();
        let request_agent = agent.clone();
        scope.spawn(move || result.send(request_agent.post(uri).send("fixture").map(|_| ())));
        let (peer, head) = request(&http_listener)?;
        assert!(head.starts_with("POST /sessions HTTP/1.1\r\n"));
        thread::sleep(Duration::from_millis(50));
        let (returned, shutdown_done) = mpsc::channel();
        scope.spawn(move || {
            agent.shutdown();
            returned.send(())
        });
        let shutdown = shutdown_done.recv_timeout(WAIT);
        let client = received.recv_timeout(WAIT);
        drop(peer);
        Ok((shutdown, client))
    })?;

    eprintln!("raw TCP shutdown/read: {bare:?}");
    eprintln!("ureq shutdown/read: {through_agent:?}");
    assert!(matches!(bare, (Ok(()), Ok(Ok(0) | Err(_)))));
    assert!(matches!(through_agent, (Ok(()), Ok(Err(_)))));
    Ok(())
}
