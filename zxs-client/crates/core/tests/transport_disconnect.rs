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
