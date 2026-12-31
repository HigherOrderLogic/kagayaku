use std::{
  collections::{BTreeMap, HashMap},
  env::{temp_dir, var_os},
  fs::File,
  io,
  path::PathBuf,
};

use ashpd::desktop::{HandleToken, PersistMode, screencast::SourceType};
use serde::{Deserialize, Serialize};
use serde_json::{from_reader, to_vec};
use smol::{channel::Sender, fs, lock::Mutex};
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

#[derive(Clone, Serialize, Deserialize)]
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

pub fn global_shortcuts_save_path() -> PathBuf {
  let mut file_path = BaseDirectories::new().get_data_home().unwrap_or_else(temp_dir);
  file_path.push(env!("CARGO_PKG_NAME"));
  file_path.push("global-shortcuts.json");

  file_path
}

pub struct ShortcutStore {
  path: PathBuf,
  known: Mutex<BTreeMap<String, Vec<GlobalShortcutBinding>>>,
}

impl ShortcutStore {
  pub fn load() -> Self {
    let path = global_shortcuts_save_path();
    let known = match File::open(&path) {
      Ok(f) => from_reader(&f)
        .inspect_err(|e| tracing::warn!("failed to parse {}: {}", path.display(), e))
        .unwrap_or_default(),
      Err(e) => {
        if !matches!(e.kind(), io::ErrorKind::NotFound) {
          tracing::warn!("failed to read {}: {}", path.display(), e);
        }
        BTreeMap::new()
      }
    }
    .into();
    Self { path, known }
  }

  pub async fn get(&self, app_id: &str) -> Vec<GlobalShortcutBinding> {
    self.known.lock().await.get(app_id).cloned().unwrap_or_default()
  }

  pub async fn set(&self, app_id: String, bindings: Vec<GlobalShortcutBinding>) {
    let data = {
      let mut known = self.known.lock().await;
      known.insert(app_id, bindings);
      to_vec(&*known).unwrap()
    };
    if let Err(e) = self.write(data).await {
      tracing::warn!("failed to write data: {}", e)
    }
  }

  pub async fn set_trigger(&self, app_id: &str, shortcut_id: &str, trigger: Option<String>) -> bool {
    let mut known = self.known.lock().await;
    let Some(shortcut) = known
      .get_mut(app_id)
      .and_then(|s| s.iter_mut().find(|s| s.id == shortcut_id))
    else {
      return false;
    };
    shortcut.trigger = trigger;
    let data = to_vec(&*known).unwrap();
    drop(known);
    if let Err(e) = self.write(data).await {
      tracing::warn!("failed to write data: {}", e)
    }
    true
  }

  pub async fn apps(&self) -> Vec<(String, Vec<GlobalShortcutBinding>)> {
    self
      .known
      .lock()
      .await
      .iter()
      .map(|(id, s)| (id.clone(), s.clone()))
      .collect()
  }

  async fn write(&self, data: Vec<u8>) -> Result<(), io::Error> {
    if let Some(dir) = self.path.parent() {
      fs::create_dir_all(dir).await?;
    }

    let tmp = self.path.with_extension("json.tmp");
    fs::write(&tmp, data).await?;
    fs::rename(&tmp, &self.path).await
  }
}
