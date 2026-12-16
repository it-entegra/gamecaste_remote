use super::voice_call;
use hbb_common::{
    config::{self, Config},
    log,
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        sync::mpsc::UnboundedReceiver,
        time::{sleep, timeout, Duration},
    },
};
#[cfg(windows)]
use parity_tokio_ipc::SecurityAttributes;
use parity_tokio_ipc::{Connection, Endpoint};
use serde_json::{json, Value};

const MAX_LINE: usize = 4096;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// A reader that stops reading is dropped rather than left behind; for the shell
// that ends any call, the safe side.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
// SYSTEM, administrators and the account that created the pipe. The shell
// queries as an administrator; the reply carries no secrets either way.
#[cfg(windows)]
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)";

/// `\\.\pipe\<app name>`, newline-delimited JSON: `{"cmd":"status"}` is answered
/// with `{"type":"status","id","version","online","server"}`. The shell also
/// subscribes here to voice call requests and answers them (`voice_call`).
pub async fn serve() {
    let path = format!(r"\\.\pipe\{}", crate::get_app_name());
    let mut endpoint = Endpoint::new(path.clone());
    #[cfg(windows)]
    match SecurityAttributes::from_sddl(PIPE_SDDL) {
        Ok(attributes) => endpoint.set_security_attributes(attributes),
        Err(err) => {
            log::error!("Failed to set status pipe security: {}", err);
            return;
        }
    }
    let mut incoming = match endpoint.incoming() {
        Ok(incoming) => incoming,
        Err(err) => {
            log::error!("Failed to start status pipe {}: {}", path, err);
            return;
        }
    };
    log::info!("Started status pipe {}", path);
    while let Some(connection) = incoming.next().await {
        match connection {
            Ok(connection) => {
                tokio::spawn(handle(connection));
            }
            Err(err) => {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    warn,
                    "Status pipe accept failed: {}",
                    err
                );
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn handle(mut connection: Connection) {
    let mut events = None;
    serve_lines(&mut connection, &mut events).await;
    if let Some(events) = events.take() {
        drop(events);
        voice_call::unsubscribed();
    }
}

async fn serve_lines(
    connection: &mut Connection,
    events: &mut Option<UnboundedReceiver<Value>>,
) {
    let mut line = Vec::new();
    let mut buffer = [0u8; 512];
    loop {
        let read = tokio::select! {
            read = connection.read(&mut buffer) => match read {
                Ok(read) if read > 0 => read,
                _ => return,
            },
            // A subscriber may wait for events as long as it likes.
            _ = sleep(IDLE_TIMEOUT), if events.is_none() => return,
            Some(event) = next_event(events) => {
                if write_line(connection, &event).await.is_err() {
                    return;
                }
                continue;
            }
        };
        for &byte in &buffer[..read] {
            if byte != b'\n' {
                if line.len() >= MAX_LINE {
                    return;
                }
                line.push(byte);
                continue;
            }
            if let Some(reply) = reply(&line, events) {
                if write_line(connection, &reply).await.is_err() {
                    return;
                }
            }
            line.clear();
        }
    }
}

async fn next_event(events: &mut Option<UnboundedReceiver<Value>>) -> Option<Value> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

async fn write_line(connection: &mut Connection, value: &Value) -> std::io::Result<()> {
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    timeout(WRITE_TIMEOUT, connection.write_all(&line))
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

fn reply(line: &[u8], events: &mut Option<UnboundedReceiver<Value>>) -> Option<Value> {
    let request = serde_json::from_slice::<Value>(line).ok()?;
    let cmd = request["cmd"].as_str()?;
    match cmd {
        "status" => Some(status()),
        "subscribe" => {
            if events.is_none() {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    info,
                    "Voice call subscriber from {} {}",
                    request["from"],
                    request["version"]
                );
                *events = Some(voice_call::subscribe());
            }
            Some(json!({"type": "subscribed"}))
        }
        "voice_call_answer" | "voice_call_end" => {
            let ok = match request["call"].as_u64() {
                Some(call) if cmd == "voice_call_answer" => {
                    voice_call::answer(call, request["accept"].as_bool() == Some(true))
                }
                Some(call) => voice_call::end(call),
                None => false,
            };
            let mut result = json!({
                "type": "result",
                "cmd": cmd,
                "call": request["call"],
                "ok": ok,
            });
            if !ok {
                result["error"] = "no_such_call".into();
            }
            Some(result)
        }
        _ => None,
    }
}

fn status() -> Value {
    json!({
        "type": "status",
        "id": Config::get_id(),
        "version": crate::VERSION,
        "online": config::get_online_state() > 0,
        "server": Config::get_rendezvous_server(),
    })
}
