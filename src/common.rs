use std::{
  collections::HashMap,
  env::{temp_dir, var_os},
  path::PathBuf,
};

use ashpd::desktop::{HandleToken, PersistMode, screencast::SourceType};
use serde::{Deserialize, Serialize};
use smol::channel::Sender;
use xdg::BaseDirectories;

use crate::backend::{display_tracker::Monitor, window_tracker::Window};

#[derive(Clone)]
pub enum ScreencastStreamChoice {
  Monitor {
    connector: String,
    match_string: String,
  },
  Window {
    window_id: u64,
    app_id: String,
    title: String,
  },
}

#[derive(Clone)]
pub struct GlobalShortcutBinding {
  pub id: String,
  pub description: String,
  pub trigger: Option<String>,
}

#[derive(Clone)]
pub enum ScreencastResponse {
  Success((bool, Vec<ScreencastStreamChoice>)),
  Cancel,
}

#[derive(Clone)]
pub enum GlobalShortcutsResponse {
  Bind(Vec<GlobalShortcutBinding>),
  Cancel,
}

pub enum ToUiMessage {
  NewPopup(PopupData),
  // TODO: rename to `SessionClosed`
  CloseSession(HandleToken),
  RequestClosed(HandleToken),
  OpenSettings,
}

pub struct PopupData {
  pub session_token: HandleToken,
  pub popup_type: PopupType,
}

pub enum PopupType {
  Screencast(ScreencastData, Option<String>),
  GlobalShortcuts(GlobalShortcutsData, Option<String>),
}

pub struct ScreencastData {
  pub app_id: Option<String>,
  pub backend_tx: Sender<ScreencastResponse>,
  pub multiple: bool,
  pub source_type: SourceType,
  pub persist_mode: PersistMode,
  pub monitors: HashMap<String, Monitor>,
  pub windows: HashMap<u64, Window>,
}

pub struct GlobalShortcutsData {
  pub app_id: Option<String>,
  pub backend_tx: Sender<GlobalShortcutsResponse>,
  pub shortcuts: Vec<GlobalShortcutBinding>,
}

#[derive(Serialize, Deserialize)]
pub struct IpcMessage {}

pub fn ipc_socket_path() -> PathBuf {
  if let Some(p) = var_os(format!("{}_SOCKET_PATH", env!("CARGO_PKG_NAME"))) {
    p.into()
  } else {
    let mut socket_path = BaseDirectories::new()
      .get_runtime_directory()
      .map_or_else(|_| temp_dir(), |p| p.to_path_buf());
    socket_path.push(env!("CARGO_PKG_NAME"));
    socket_path.push("daemon.sock");

    socket_path
  }
}
