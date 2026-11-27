use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

pub fn socket_path() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(dir).join("cay.sock")
}

pub fn serve<F>(handler: F) -> std::io::Result<()>
where
    F: Fn(String) + Send + Sync + 'static,
{
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let handler = Arc::new(handler);

    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let h = handler.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    h(line.trim().to_string());
                }
            });
        }
    });
    Ok(())
}

pub fn send(cmd: &str) -> std::io::Result<()> {
    let mut conn = UnixStream::connect(socket_path())?;
    writeln!(conn, "{}", cmd)?;
    Ok(())
}
