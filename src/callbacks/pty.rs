use futures::{SinkExt, StreamExt};
use log::{error, info};
use miniserde::{Deserialize, json};
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use tokio::{sync::mpsc, task};
use tokio_tungstenite::tungstenite::{Bytes, Utf8Bytes};
use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Message};
use url::Url;

#[derive(Deserialize, Debug, Clone)]
pub struct TerminalEvent {
    request_id: String,
}

pub fn get_pty_ws_link(utf8_str: &str, ws_terminal_url: &str) -> Result<String, String> {
    let event: TerminalEvent =
        json::from_str(utf8_str).map_err(|_| "Failed to parse TerminalEvent".to_string())?;
    let mut url =
        Url::parse(ws_terminal_url).map_err(|e| format!("Failed to parse terminal URL: {e}"))?;
    url.query_pairs_mut().append_pair("id", &event.request_id);
    Ok(url.into())
}

pub async fn handle_pty_session<S>(ws_stream: WebSocketStream<S>, cmd: &str) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let pty_system = NativePtySystem::default();

    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("Failed to create PTY: {e}"))?;

    let mut cmd = CommandBuilder::new(cmd);

    if !cfg!(windows) {
        cmd.env("TERM", "xterm-256color");
        cmd.env("LANG", "C.UTF-8");
        cmd.env("LC_ALL", "C.UTF-8");
    }

    let mut pty_reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("Failed to get PTY Reader: {e}"))?;
    let pty_writer = Arc::new(Mutex::new(
        pair.master
            .take_writer()
            .map_err(|e| format!("Failed to get PTY Writer: {e}"))?,
    ));

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("Failed to spawn process: {e}"))?;

    info!("Terminal started in PTY, PID: {:?}", child.process_id());

    let (ws_sender, mut ws_receiver) = ws_stream.split();
    let ws_sender = Arc::new(AsyncMutex::new(ws_sender));
    let (pty_to_ws_tx, mut pty_to_ws_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    task::spawn_blocking(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match pty_reader.read(&mut buffer) {
                Ok(count) if count > 0 => {
                    if pty_to_ws_tx.send(buffer[..count].to_vec()).is_err() {
                        info!("PTY reader: WebSocket side closed, stopping read.");
                        break;
                    }
                }
                Ok(_) | Err(_) => {
                    info!("PTY reader: PTY closed, stopping read.");
                    break;
                }
            }
        }
    });

    let pty_ws_sender = ws_sender.clone();
    let mut pty_to_ws_task = tokio::spawn(async move {
        while let Some(data) = pty_to_ws_rx.recv().await {
            let mut ws_sender = pty_ws_sender.lock().await;
            if ws_sender
                .send(Message::Binary(Bytes::from(data)))
                .await
                .is_err()
            {
                error!("Failed to send data to WebSocket");
                break;
            }
        }

        // Tell the server that this terminal is finished (for example, after
        // the shell exited) instead of making it wait for a reconnect.
        let mut ws_sender = pty_ws_sender.lock().await;
        let _ = ws_sender
            .send(Message::Text(Utf8Bytes::from(
                "{\"type\":\"terminate\"}".to_string(),
            )))
            .await;
    });

    let control_ws_sender = ws_sender.clone();
    let mut ws_to_pty_task = tokio::spawn(async move {
        while let Some(result) = ws_receiver.next().await {
            match result {
                Ok(Message::Ping(payload)) => {
                    let mut ws_sender = control_ws_sender.lock().await;
                    if ws_sender.send(Message::Pong(payload)).await.is_err() {
                        error!("Failed to send WebSocket pong");
                        break;
                    }
                }
                Ok(msg) => match handle_ws_message(msg, &pty_writer) {
                    Ok(WsAction::None) => {}
                    Ok(WsAction::Resize { cols, rows }) => {
                        if let Err(e) = pair.master.resize(PtySize {
                            rows,
                            cols,
                            pixel_width: 0,
                            pixel_height: 0,
                        }) {
                            error!("Failed to resize PTY: {e}");
                        }
                    }
                    Ok(WsAction::Heartbeat(id)) => {
                        if let Some(id) = id {
                            let payload = format!(
                                "{{\"type\":\"heartbeat\",\"id\":{}}}",
                                json::to_string(&id)
                            );
                            let mut ws_sender = control_ws_sender.lock().await;
                            if ws_sender
                                .send(Message::Text(Utf8Bytes::from(payload)))
                                .await
                                .is_err()
                            {
                                error!("Failed to echo terminal heartbeat");
                                break;
                            }
                        }
                    }
                    Ok(WsAction::Terminate) => break,
                    Err(e) => {
                        error!("Failed to handle WebSocket message: {e}");
                        break;
                    }
                },
                Err(e) => {
                    error!("Error receiving message from WebSocket: {e}");
                    break;
                }
            }
        }
    });

    let pty_finished = tokio::select! {
        _ = &mut pty_to_ws_task => {
            info!("PTY -> WebSocket task finished.");
            true
        }
        _ = &mut ws_to_pty_task => {
            info!("WebSocket -> PTY task finished.");
            false
        }
    };

    if pty_finished {
        ws_to_pty_task.abort();
        let _ = ws_to_pty_task.await;
    } else {
        pty_to_ws_task.abort();
        let _ = pty_to_ws_task.await;
    }

    info!("Closing session, terminating child process...");
    if let Err(e) = child.kill() {
        error!("Failed to terminate child process: {e}");
    }
    child
        .wait()
        .map_err(|e| format!("Failed to wait for child process: {e}"))?;
    info!("Session successfully closed.");

    Ok(())
}

enum WsAction {
    None,
    Resize { cols: u16, rows: u16 },
    Heartbeat(Option<String>),
    Terminate,
}

fn value_string(object: &json::Object, key: &str) -> Option<String> {
    match object.get(key) {
        Some(json::Value::String(value)) => Some(value.clone()),
        _ => None,
    }
}

fn value_u16(object: &json::Object, key: &str) -> Option<u16> {
    match object.get(key) {
        Some(json::Value::Number(json::Number::U64(value))) => u16::try_from(*value).ok(),
        Some(json::Value::Number(json::Number::I64(value))) => u16::try_from(*value).ok(),
        _ => None,
    }
}

fn parse_control(text: &str) -> Option<(String, json::Object)> {
    let value: json::Value = json::from_str(text).ok()?;
    let json::Value::Object(object) = value else {
        return None;
    };
    let kind = match object.get("type") {
        Some(json::Value::String(kind)) if !kind.is_empty() => kind.clone(),
        _ => return None,
    };
    Some((kind, object))
}

fn handle_ws_message(
    msg: Message,
    pty_writer: &Arc<Mutex<Box<dyn Write + Send>>>,
) -> Result<WsAction, String> {
    match msg {
        Message::Text(text) => {
            if let Some((kind, object)) = parse_control(text.as_str()) {
                return match kind.as_str() {
                    "resize" => {
                        let cols = value_u16(&object, "cols").unwrap_or(0);
                        let rows = value_u16(&object, "rows").unwrap_or(0);
                        if cols > 0 && rows > 0 {
                            Ok(WsAction::Resize { cols, rows })
                        } else {
                            Ok(WsAction::None)
                        }
                    }
                    "heartbeat" => Ok(WsAction::Heartbeat(
                        value_string(&object, "id").filter(|id| !id.is_empty()),
                    )),
                    "input" => {
                        if let Some(input) = value_string(&object, "input") {
                            if !input.is_empty() {
                                pty_writer
                                    .lock()
                                    .unwrap()
                                    .write_all(input.as_bytes())
                                    .map_err(|e| format!("Failed to write to PTY: {e}"))?;
                            }
                        }
                        Ok(WsAction::None)
                    }
                    "terminate" | "close" => Ok(WsAction::Terminate),
                    _ => Ok(WsAction::None),
                };
            }
            pty_writer
                .lock()
                .unwrap()
                .write_all(text.as_bytes())
                .map_err(|e| format!("Failed to write to PTY: {e}"))?;
        }
        Message::Binary(data) => {
            pty_writer
                .lock()
                .unwrap()
                .write_all(&data)
                .map_err(|e| format!("Failed to write to PTY: {e}"))?;
        }
        Message::Close(_) => {
            return Ok(WsAction::Terminate);
        }
        _ => {}
    }
    Ok(WsAction::None)
}
