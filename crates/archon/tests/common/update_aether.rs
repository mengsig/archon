use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

pub const TOKEN: &str = "test-token-for-the-fake-aether-server";
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct UpdateAether {
    stop: Arc<AtomicBool>,
    refreshes: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl UpdateAether {
    pub fn unix(path: &Path, drop_first_hello: bool) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let drop_next = AtomicBool::new(drop_first_hello);
        Self::start(move |count| {
            let (stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(IO_TIMEOUT))?;
            session(stream, None, Some(&drop_next), count)
        })
    }

    pub fn tcp() -> (Self, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = Self::start(move |count| {
            let (stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(IO_TIMEOUT))?;
            session(stream, Some(TOKEN), None, count)
        });
        (server, address)
    }

    fn start(accept: impl Fn(&AtomicUsize) -> io::Result<()> + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let refreshes = Arc::new(AtomicUsize::new(0));
        let closed = stop.clone();
        let count = refreshes.clone();
        let thread = thread::spawn(move || {
            while !closed.load(Ordering::Relaxed) {
                match accept(&count) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("serving the update's Aether connection: {error}"),
                }
            }
        });
        Self {
            stop,
            refreshes,
            thread: Some(thread),
        }
    }

    pub fn refresh_count(&self) -> usize {
        self.refreshes.load(Ordering::Relaxed)
    }
}

impl Drop for UpdateAether {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self.thread.take().unwrap().join();
        assert!(
            result.is_ok() || thread::panicking(),
            "the fake Aether thread failed"
        );
    }
}

fn session(
    stream: impl Read + Write,
    token: Option<&str>,
    drop_next: Option<&AtomicBool>,
    count: &AtomicUsize,
) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let Some(hello) = request(&mut stream)? else {
        return Ok(()); // A dedicated socket's listening probe sends no hello.
    };
    assert_eq!(hello["cmd"], "hello");
    assert_eq!(hello.get("token").and_then(Value::as_str), token);
    if drop_next.is_some_and(|drop_next| drop_next.swap(false, Ordering::Relaxed)) {
        return Ok(());
    }
    let welcome = json!({
        "protocol_version": hello["protocol_version"],
        "daemon_version": "0.9.0",
        "instance_id": "update-aether-test",
        "schema_version": 1,
        "pid": std::process::id()
    });
    reply(stream.get_mut(), &hello, "welcome", welcome)?;
    if let Some(refresh) = request(&mut stream)? {
        assert_eq!(refresh["cmd"], "mcp_servers");
        assert_eq!(refresh["server"], "archon");
        assert_eq!(refresh["refresh"], true);
        count.fetch_add(1, Ordering::Relaxed);
        let health = json!([{"name": "archon", "state": "ready", "tools": [{}]}]);
        reply(stream.get_mut(), &refresh, "mcp_servers", health)?;
    }
    Ok(())
}

fn request(stream: &mut impl io::BufRead) -> io::Result<Option<Value>> {
    let mut line = String::new();
    if stream.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&line)?))
}

fn reply(stream: &mut impl Write, request: &Value, kind: &str, data: Value) -> io::Result<()> {
    assert!(request["req"].as_u64().is_some_and(|id| id > 0));
    assert!(!kind.is_empty());
    writeln!(
        stream,
        "{}",
        json!({
            "frame": "reply", "id": request["req"], "result": {"Ok": {"reply": kind, "data": data}}
        })
    )
}
