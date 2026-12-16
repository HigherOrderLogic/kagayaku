use std::{
  io::{BufReader, Write},
  os::unix::net::UnixStream,
};

use anyhow::{Context, Result as AnyResult};
use kagayaku::common::{IpcMessage, ipc_socket_path};
use serde_json::to_string;

fn main() -> AnyResult<()> {
  let mut socket = BufReader::new(UnixStream::connect(ipc_socket_path()).context("failed to connect to ipc socket")?);
  let mut msg = to_string(&IpcMessage {}).unwrap();
  msg.push('\0');

  if let Err(e) = socket.get_mut().write_all(msg.as_bytes()) {
    tracing::error!("failed to send message to server: {}", e);
  }

  Ok(())
}
