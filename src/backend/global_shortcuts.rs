use std::{
  collections::{BTreeMap, HashMap},
  sync::Arc,
};

use anyhow::Result as AnyResult;
use ashpd::{
  MaybeAppID, PortalError, WindowIdentifierType,
  backend::{
    global_shortcuts::{GlobalShortcutsImpl, GlobalShortcutsSignalEmitter},
    request::RequestImpl,
    session::{CreateSessionResponse, SessionImpl},
  },
  desktop::{
    CreateSessionOptions, HandleToken,
    global_shortcuts::{
      BindShortcuts, BindShortcutsOptions, ConfigureShortcutsOptions, ListShortcuts, NewShortcut, Shortcut,
    },
  },
};
use async_trait::async_trait;
use futures_util::StreamExt;
use smol::{
  channel::{Receiver, Sender, unbounded},
  lock::Mutex,
  spawn,
};
use tracing::instrument;
use zbus::{Connection, OwnedVariant, Variant};

use crate::{
  backend::generated::org_gnome_shell::{AcceleratorActivatedStream, AcceleratorDeactivatedStream, ShellProxy},
  common::{GlobalShortcutBinding, GlobalShortcutsData, GlobalShortcutsResponse, PopupData, PopupType, ToUiMessage},
};

#[derive(Clone)]
struct ShortcutEntry {
  id: String,
  description: String,
  triggers: Vec<String>,
  action_ids: Vec<u32>,
}

impl From<ShortcutEntry> for Shortcut {
  fn from(value: ShortcutEntry) -> Self {
    Self::new(
      value.id.clone(),
      value.description.clone(),
      match value.triggers.as_slice() {
        [] => "None".into(),
        [trigger] => format!("Press {}", trigger),
        triggers => {
          let (last, rest) = triggers.split_last().unwrap();
          format!("Press {} or {}", rest.join(", "), last)
        }
      },
    )
  }
}

#[derive(Default)]
struct SessionState {
  app_id: Option<String>,
  request_token: Option<HandleToken>,
  shortcuts: Vec<ShortcutEntry>,
  bound: bool,
}

pub struct GlobalShortcutsBackend {
  ui_tx: Sender<ToUiMessage>,
  shell: ShellProxy<'static>,
  sessions: Arc<Mutex<HashMap<HandleToken, SessionState>>>,
  known: Arc<Mutex<BTreeMap<String, Vec<GlobalShortcutBinding>>>>,
  actions: Arc<Mutex<HashMap<u32, (HandleToken, String)>>>,
  emitter: Option<Arc<dyn GlobalShortcutsSignalEmitter>>,
  rebind_rx: Option<Receiver<String>>,
}

async fn activated_listener(
  mut stream: AcceleratorActivatedStream,
  actions: Arc<Mutex<HashMap<u32, (HandleToken, String)>>>,
  emitter: Arc<dyn GlobalShortcutsSignalEmitter>,
) {
  while let Some(signal) = stream.next().await {
    let Ok(args) = signal.args() else {
      continue;
    };
    let Some((session_token, shortcut_id)) = actions.lock().await.get(&args.action).cloned() else {
      continue;
    };
    let (timestamp, options) = signal_options(&args.parameters);
    if let Err(e) = emitter
      .emit_activated(session_token, &shortcut_id, timestamp, options)
      .await
    {
      tracing::warn!("failed to emit Activated: {}", e);
    }
  }
}

async fn deactivated_listener(
  mut stream: AcceleratorDeactivatedStream,
  actions: Arc<Mutex<HashMap<u32, (HandleToken, String)>>>,
  emitter: Arc<dyn GlobalShortcutsSignalEmitter>,
) {
  while let Some(signal) = stream.next().await {
    let Ok(args) = signal.args() else {
      continue;
    };
    let Some((session_token, shortcut_id)) = actions.lock().await.get(&args.action).cloned() else {
      continue;
    };
    let (timestamp, options) = signal_options(&args.parameters);
    if let Err(e) = emitter
      .emit_deactivated(session_token, &shortcut_id, timestamp, options)
      .await
    {
      tracing::warn!("failed to emit Deactivated: {}", e);
    }
  }
}

impl GlobalShortcutsBackend {
  pub async fn new(
    conn: &Connection,
    ui_tx: Sender<ToUiMessage>,
    known: Arc<Mutex<BTreeMap<String, Vec<GlobalShortcutBinding>>>>,
    rebind_rx: Receiver<String>,
  ) -> AnyResult<Self> {
    Ok(Self {
      ui_tx,
      shell: ShellProxy::new(conn).await?,
      sessions: Mutex::new(HashMap::new()).into(),
      known,
      actions: Mutex::new(HashMap::new()).into(),
      emitter: None,
      rebind_rx: Some(rebind_rx),
    })
  }
}

#[async_trait]
impl RequestImpl for GlobalShortcutsBackend {
  #[instrument(skip(self))]
  async fn close(&self, token: HandleToken) {
    tracing::info!("closing global shortcuts request {}", token);

    let session_token = {
      let mut sessions = self.sessions.lock().await;
      sessions
        .iter_mut()
        .find(|(_, s)| s.request_token.as_ref().is_some_and(|rt| rt == &token))
        .map(|(t, s)| {
          s.bound = false;
          t.clone()
        })
    };

    if let Some(s) = session_token
      && let Err(e) = self.ui_tx.try_send(ToUiMessage::RequestClosed(s))
    {
      tracing::warn!("failed to send close request to UI thread: {}", e);
    }
  }
}

#[async_trait]
impl SessionImpl for GlobalShortcutsBackend {
  #[instrument(skip(self))]
  async fn session_closed(&self, session_token: HandleToken) -> Result<(), PortalError> {
    let Some(session) = self.sessions.lock().await.remove(&session_token) else {
      return Ok(());
    };

    if let Err(e) = self.ui_tx.try_send(ToUiMessage::CloseSession(session_token)) {
      tracing::warn!("failed to send close request to UI thread: {}", e);
    }

    let action_ids = session
      .shortcuts
      .iter()
      .flat_map(|e| e.action_ids.iter().copied())
      .collect();
    ungrab(&self.shell, &self.actions, &action_ids).await;

    Ok(())
  }
}

#[async_trait]
impl GlobalShortcutsImpl for GlobalShortcutsBackend {
  async fn create_session(
    &self,
    _: HandleToken,
    session_token: HandleToken,
    app_id: Option<MaybeAppID>,
    _: CreateSessionOptions,
  ) -> Result<CreateSessionResponse, PortalError> {
    self.sessions.lock().await.insert(
      session_token.clone(),
      SessionState {
        app_id: app_id.map(|a| a.to_string()),
        ..Default::default()
      },
    );

    Ok(CreateSessionResponse::new(session_token))
  }

  async fn bind_shortcuts(
    &self,
    token: HandleToken,
    session_token: HandleToken,
    new_shortcuts: Vec<NewShortcut>,
    window_identifier: Option<WindowIdentifierType>,
    _: BindShortcutsOptions,
  ) -> Result<BindShortcuts, PortalError> {
    let app_id = {
      let mut sessions = self.sessions.lock().await;
      let session = sessions
        .get_mut(&session_token)
        .ok_or_else(|| PortalError::InvalidArgument("unknown session token".into()))?;
      if session.bound {
        return Err(PortalError::InvalidArgument(
          "session already has bound shortcuts".into(),
        ));
      }
      session.bound = true;
      session.request_token = Some(token);
      session.app_id.clone()
    };
    let saved = if let Some(id) = app_id.as_ref() {
      self.known.lock().await.get(id).cloned().unwrap_or_default()
    } else {
      Vec::new()
    };
    let has_new = app_id.is_none() || new_shortcuts.iter().any(|s| !saved.iter().any(|b| b.id == s.id()));

    let shortcuts = new_shortcuts
      .iter()
      .map(|s| GlobalShortcutBinding {
        id: s.id().to_string(),
        description: s.description().to_string(),
        trigger: saved
          .iter()
          .find(|b| b.id == s.id())
          .and_then(|b| b.trigger.clone())
          .or_else(|| {
            s.preferred_trigger_value().map(|t| {
              t.split('+').fold(String::new(), |mut acc, piece| {
                acc.push_str(match piece {
                  "CTRL" => "<ctrl>",
                  "SHIFT" => "<shift>",
                  "ALT" => "<alt>",
                  "NUM" => "<mod2>",
                  "LOGO" => "<super>",
                  other => other,
                });
                acc
              })
            })
          }),
      })
      .collect();

    let (tx, rx) = unbounded();
    if has_new {
      if let Err(e) = self
        .ui_tx
        .send(ToUiMessage::NewPopup(PopupData {
          session_token: session_token.clone(),
          popup_type: PopupType::GlobalShortcuts(
            GlobalShortcutsData {
              app_id: app_id.clone(),
              backend_tx: tx.clone(),
              shortcuts,
            },
            window_identifier.and_then(|ty| {
              if let WindowIdentifierType::Wayland(id) = ty {
                Some(id)
              } else {
                None
              }
            }),
          ),
        }))
        .await
      {
        tracing::warn!("failed to send UI message: {}", e);
        if let Some(s) = self.sessions.lock().await.get_mut(&session_token) {
          s.bound = false;
        }
        return Err(PortalError::Failed(format!("cannot start UI: {}", e)));
      }
    } else {
      let _ = tx.try_send(GlobalShortcutsResponse::Bind(shortcuts));
    }
    let bindings = match rx.recv().await {
      Ok(r) => match r {
        GlobalShortcutsResponse::Bind(b) => b,
        GlobalShortcutsResponse::Cancel => {
          if let Some(s) = self.sessions.lock().await.get_mut(&session_token) {
            s.bound = false;
          }
          return Err(PortalError::Cancelled("user cancelled".into()));
        }
      },
      Err(e) => {
        if let Some(s) = self.sessions.lock().await.get_mut(&session_token) {
          s.bound = false;
        }
        return Err(PortalError::Failed(format!("UI channel closed: {}", e)));
      }
    };

    let result = apply_bindings(
      &self.shell,
      &self.sessions,
      &self.actions,
      &self.known,
      self.emitter.as_deref(),
      &session_token,
      app_id,
      bindings,
    )
    .await;

    if result.is_err()
      && let Some(s) = self.sessions.lock().await.get_mut(&session_token)
    {
      s.bound = false;
    }

    result.map(BindShortcuts::new)
  }

  async fn list_shortcuts(&self, _: HandleToken, session_token: HandleToken) -> Result<ListShortcuts, PortalError> {
    let sessions = self.sessions.lock().await;
    Ok(ListShortcuts::new(
      sessions
        .get(&session_token)
        .ok_or_else(|| PortalError::InvalidArgument(format!("unknown session: {}", session_token)))?
        .shortcuts
        .iter()
        .cloned()
        .map(Into::into)
        .collect(),
    ))
  }

  async fn configure_shortcuts(
    &self,
    session_token: HandleToken,
    _: Option<WindowIdentifierType>,
    _: ConfigureShortcutsOptions,
  ) -> Result<(), PortalError> {
    if !self
      .sessions
      .lock()
      .await
      .get(&session_token)
      .map(|s| s.bound)
      .ok_or_else(|| PortalError::InvalidArgument("session not found".into()))?
    {
      return Err(PortalError::InvalidArgument("session not bound".into()));
    }

    if let Err(e) = self.ui_tx.send(ToUiMessage::OpenSettings).await {
      tracing::warn!("failed to send UI message: {}", e);
      return Err(PortalError::Failed(format!("cannot start UI: {}", e)));
    }

    Ok(())
  }

  fn set_signal_emitter(&mut self, signal_emitter: Arc<dyn GlobalShortcutsSignalEmitter>) {
    if let Some(rx) = self.rebind_rx.take() {
      let shell = self.shell.clone();
      let sessions = self.sessions.clone();
      let actions = self.actions.clone();
      let known = self.known.clone();
      let emitter = signal_emitter.clone();
      spawn(async move {
        while let Ok(app_id) = rx.recv().await {
          let bindings = known.lock().await.get(&app_id).cloned().unwrap_or_default();
          let sessions_ = sessions.lock().await;
          let tokens: Vec<_> = sessions_
            .iter()
            .filter(|(_, s)| s.app_id.as_deref().is_some_and(|s| s == app_id.as_str()))
            .map(|(t, _)| t.clone())
            .collect();

          for token in tokens {
            if let Err(e) = apply_bindings(
              &shell,
              &sessions,
              &actions,
              &known,
              Some(emitter.as_ref()),
              &token,
              Some(app_id.clone()),
              bindings.clone(),
            )
            .await
            {
              tracing::warn!("failed to rebind shortcuts for {}: {}", app_id, e);
            }
          }
        }
      })
      .detach();
    }

    let shell = self.shell.clone();
    let actions = self.actions.clone();
    let emitter = signal_emitter.clone();
    spawn(async move {
      match shell.receive_accelerator_activated().await {
        Ok(s) => activated_listener(s, actions, emitter).await,
        Err(e) => tracing::warn!("failed to subscribe to AcceleratorActivated: {}", e),
      }
    })
    .detach();

    let shell = self.shell.clone();
    let actions = self.actions.clone();
    let emitter = signal_emitter.clone();
    spawn(async move {
      match shell.receive_accelerator_deactivated().await {
        Ok(s) => deactivated_listener(s, actions, emitter).await,
        Err(e) => tracing::warn!("failed to subscribe to AcceleratorDeactivated: {}", e),
      }
    })
    .detach();

    self.emitter = Some(signal_emitter);
  }
}

#[allow(clippy::too_many_arguments)]
async fn apply_bindings(
  shell: &ShellProxy<'static>,
  sessions: &Mutex<HashMap<HandleToken, SessionState>>,
  actions: &Mutex<HashMap<u32, (HandleToken, String)>>,
  known: &Mutex<BTreeMap<String, Vec<GlobalShortcutBinding>>>,
  emitter: Option<&dyn GlobalShortcutsSignalEmitter>,
  session_token: &HandleToken,
  app_id: Option<String>,
  bindings: Vec<GlobalShortcutBinding>,
) -> Result<Vec<Shortcut>, PortalError> {
  let applied = bindings.clone();
  let mut entries: Vec<_> = bindings
    .into_iter()
    .map(|binding| ShortcutEntry {
      description: binding.description,
      id: binding.id,
      triggers: binding.trigger.into_iter().collect(),
      action_ids: Vec::new(),
    })
    .collect();

  let old_action_ids = {
    let mut sessions = sessions.lock().await;
    let session = sessions
      .get_mut(session_token)
      .ok_or_else(|| PortalError::InvalidArgument("unknown session token".into()))?;
    let action_ids = session
      .shortcuts
      .iter()
      .flat_map(|e| e.action_ids.iter().copied())
      .collect();
    session.shortcuts.clear();
    action_ids
  };

  ungrab(shell, actions, &old_action_ids).await;

  let accelerators: Vec<_> = entries
    .iter()
    .flat_map(|e| e.triggers.iter().map(|t| (t.as_str(), 1, 1 << 7)))
    .collect();
  let refs: Vec<_> = accelerators.iter().collect();
  let action_ids = shell.grab_accelerators(&refs).await?;

  {
    let mut actions = actions.lock().await;
    let mut action_ids = action_ids.iter().copied();
    for entry in &mut entries {
      for _ in 0..entry.triggers.len() {
        let Some(action) = action_ids.next() else { break };
        entry.action_ids.push(action);
        actions.insert(action, (session_token.clone(), entry.id.clone()));
      }
    }
  }

  let shortcuts: Vec<_> = entries.iter().cloned().map(Into::into).collect();
  let stored = {
    let mut sessions = sessions.lock().await;
    if let Some(s) = sessions.get_mut(session_token) {
      s.shortcuts = entries;
      true
    } else {
      false
    }
  };

  if !stored {
    tracing::warn!(
      "session {} closed while binding shortcuts, releasing grabs",
      session_token
    );
    ungrab(shell, actions, &action_ids).await;
    return Err(PortalError::InvalidArgument("unknown session token".into()));
  }

  if let Some(id) = app_id {
    known.lock().await.insert(id, applied);
  }

  if let Some(em) = emitter
    && let Err(e) = em
      .emit_shortcuts_changed(session_token.clone(), shortcuts.clone())
      .await
  {
    tracing::warn!("failed to emit ShortcutsChanged: {}", e);
  }

  Ok(shortcuts)
}

async fn ungrab(
  shell: &ShellProxy<'static>,
  actions: &Mutex<HashMap<u32, (HandleToken, String)>>,
  action_ids: &Vec<u32>,
) {
  if action_ids.is_empty() {
    return;
  }

  if let Err(e) = shell.ungrab_accelerators(action_ids).await {
    tracing::warn!("failed to ungrab accelerators: {}", e);
  }

  let mut actions = actions.lock().await;
  for action in action_ids {
    actions.remove(action);
  }
}

fn signal_options(parameters: &HashMap<&str, Variant<'_>>) -> (u64, HashMap<String, OwnedVariant>) {
  let timestamp = parameters
    .get("timestamp")
    .and_then(|v| v.downcast_ref::<u32>().ok())
    .map(u64::from)
    .unwrap_or(0);

  let mut options = HashMap::new();
  if let Some(token) = parameters.get("activation-token")
    && let Ok(token) = token.downcast_ref::<String>()
  {
    options.insert(
      "activation_token".into(),
      Variant::from(token).try_into_owned().unwrap(),
    );
  }

  (timestamp, options)
}
