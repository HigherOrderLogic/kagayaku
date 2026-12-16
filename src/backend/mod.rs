pub mod display_tracker;
pub mod global_shortcuts;
pub mod window_tracker;

use std::{
  collections::{BTreeMap, HashMap},
  fs::exists,
  io::ErrorKind as IoErrorKind,
  sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
  },
  time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Error as AnyError, Result as AnyResult};
use ashpd::{
  MaybeAppID, PortalError, WindowIdentifierType,
  backend::{
    Builder,
    request::RequestImpl,
    screencast::{ScreencastImpl, SelectSourcesResponse},
    session::{CreateSessionResponse, SessionImpl},
  },
  desktop::{
    CreateSessionOptions, HandleToken, PersistMode,
    screencast::{
      CursorMode, SelectSourcesOptions, SourceType, StartCastOptions, StreamBuilder, Streams, StreamsBuilder,
    },
  },
};
use futures_util::{
  AsyncBufReadExt, AsyncReadExt, StreamExt,
  io::BufReader,
  task::{FutureObj, Spawn, SpawnError},
};
use smol::{
  channel::{Receiver, Sender, unbounded},
  fs::{create_dir, remove_file},
  lock::Mutex,
  net::unix::{UnixListener, UnixStream},
  spawn, unblock,
};
use tracing::instrument;
use zbus::{
  Array, Connection, Error as ZbusError, OwnedObjectPath, OwnedVariant, Signature, Structure, Variant,
  fdo::RequestNameFlags,
};

use crate::{
  backend::{
    display_tracker::DisplayStateTracker,
    generated::{
      org_gnome_mutter_screencast::ScreenCastProxy,
      org_gnome_mutter_screencast_session::SessionProxy,
      org_gnome_mutter_screencast_stream::{PipeWireStreamAddedStream, StreamProxy},
    },
    global_shortcuts::GlobalShortcutsBackend,
    window_tracker::WindowStateTracker,
  },
  common::{
    GlobalShortcutBinding, IpcMessage, PopupData, PopupType, ScreencastData, ScreencastResponse,
    ScreencastStreamChoice, ToUiMessage, ipc_socket_path,
  },
};

mod generated {
  include!(concat!(env!("OUT_DIR"), "/dbus.rs"));
}

const RESTORE_DATA_PROVIDER: &str = "Kagayaku";
const RESTORE_DATA_VERSION: u32 = 1;

struct GlobalExecutorSpawner;

impl Spawn for GlobalExecutorSpawner {
  fn spawn_obj(&self, future: FutureObj<'static, ()>) -> Result<(), SpawnError> {
    spawn(future).detach();
    Ok(())
  }
}

async fn handle_client(stream: UnixStream, tx: Sender<ToUiMessage>) -> AnyResult<()> {
  let (r, _) = stream.split();
  let mut reader = BufReader::new(r);

  loop {
    let mut buf = Vec::new();

    match reader.read_until(b'\0', &mut buf).await {
      Ok(n) => {
        if n == 0 {
          break;
        }
      }
      Err(e) => {
        if matches!(e.kind(), IoErrorKind::BrokenPipe) {
          break;
        } else {
          return Err(e).context("failed to read message from client");
        }
      }
    }

    buf.pop();

    if let Err(e) = serde_json::from_slice::<IpcMessage>(&buf) {
      return Err(e).context("failed to deserialize message from client");
    } else {
      let _ = tx.try_send(ToUiMessage::OpenSettings);
    }
  }

  Ok(())
}

pub async fn backend_main(
  tx: Sender<ToUiMessage>,
  known: Arc<Mutex<BTreeMap<String, Vec<GlobalShortcutBinding>>>>,
  rebind_rx: Receiver<String>,
) -> AnyResult<()> {
  let conn = Connection::session().await?;
  let screencast = ScreencastBackend::new(&conn, tx.clone()).await?;
  let global_shortcuts = GlobalShortcutsBackend::new(&conn, tx.clone(), known, rebind_rx).await?;

  tracing::info!("starting backend loop");

  spawn(async move {
    if let Err(e) = ipc_server(tx).await {
      tracing::error!("ipc server stopped: {}", e);
    }
  })
  .detach();

  Builder::new("org.freedesktop.impl.portal.desktop.kagayaku")
    .context("failed to create builder")?
    .with_flags(
      RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE | RequestNameFlags::REPLACE_EXISTING,
    )
    .with_spawn(GlobalExecutorSpawner)
    .screencast(screencast)
    .global_shortcuts(global_shortcuts)
    .build_with_connection(conn)
    .await
    .context("failed to build DBus backend")
}

async fn ipc_server(tx: Sender<ToUiMessage>) -> AnyResult<()> {
  let socket_path = ipc_socket_path();
  let socket_path_clone = socket_path.to_path_buf();

  tracing::info!("starting ipc server at {:?}", socket_path);

  if let Some(dir) = socket_path.parent()
    && let Err(e) = create_dir(dir).await
    && !matches!(e.kind(), IoErrorKind::AlreadyExists)
  {
    return Err(e).context("failed to create ipc socket directory");
  }

  if unblock(|| exists(socket_path_clone).is_ok_and(|e| e)).await
    && let Err(e) = remove_file(&socket_path).await
  {
    tracing::warn!("failed to remove pre-existing socket file at {:?}: {}", socket_path, e);
  }

  let socket = UnixListener::bind(socket_path)?;

  loop {
    let (stream, addr) = match socket.accept().await {
      Ok((s, a)) => (s, a),
      Err(e) => {
        tracing::warn!("error accepting new stream: {}", e);
        continue;
      }
    };

    tracing::info!("accepted new connection at {:?}", addr);

    let tx_clone = tx.clone();
    spawn(async move {
      if let Err(e) = handle_client(stream, tx_clone).await {
        tracing::warn!("error while handling client at {:?}: {}", addr, e);
      }
    })
    .detach();
  }
}

fn mutter_cursor_mode(cursor_mode: CursorMode) -> u32 {
  match cursor_mode {
    CursorMode::HIDDEN => 0,
    CursorMode::EMBEDDED => 1,
    CursorMode::METADATA => 2,
    _ => 0,
  }
}

pub enum GnomeStreamRestoreData {
  Monitor { match_string: String },
  Window { app_id: String, title: String },
}

struct GnomeStream {
  id: u32,
  pipewire_node_id: Option<u32>,
  source_type: SourceType,
  position: Option<(i32, i32)>,
  size: Option<(i32, i32)>,
  mapping_id: Option<String>,
  added_stream: PipeWireStreamAddedStream,
  restore_data: GnomeStreamRestoreData,
}

pub struct GnomeSession {
  proxy: SessionProxy<'static>,
  streams: Vec<GnomeStream>,
}

impl GnomeSession {
  pub async fn new(connection: &Connection, object_path: OwnedObjectPath) -> Result<Self, ZbusError> {
    let proxy = SessionProxy::new(connection, object_path).await?;

    Ok(Self {
      proxy,
      streams: Vec::new(),
    })
  }

  pub async fn start(&mut self) -> Result<(), ZbusError> {
    self.proxy.start().await?;

    for stream in self.streams.iter_mut() {
      if let Some(a) = stream.added_stream.next().await
        && let Ok(args) = a.args()
      {
        stream.pipewire_node_id = Some(args.node_id);
      };
    }

    Ok(())
  }

  pub async fn stop(&self) -> Result<(), ZbusError> {
    self.proxy.stop().await
  }

  pub async fn record_monitor(
    &mut self,
    connection: &Connection,
    id: u32,
    connector: String,
    match_string: String,
    cursor_mode: CursorMode,
  ) -> Result<(), ZbusError> {
    let mut props = HashMap::new();
    let cursor_mode_value = mutter_cursor_mode(cursor_mode).into();
    props.insert("cursor-mode", &cursor_mode_value);

    let object_path = self.proxy.record_monitor(&connector, props).await?;
    self
      .new_stream(
        connection,
        id,
        SourceType::MONITOR,
        object_path,
        GnomeStreamRestoreData::Monitor { match_string },
      )
      .await?;

    Ok(())
  }

  pub async fn record_window(
    &mut self,
    connection: &Connection,
    id: u32,
    window_id: u64,
    app_id: String,
    title: String,
    cursor_mode: CursorMode,
  ) -> Result<(), ZbusError> {
    let mut props = HashMap::new();
    let window_id_value = window_id.into();
    let cursor_mode_value = mutter_cursor_mode(cursor_mode).into();
    props.insert("window-id", &window_id_value);
    props.insert("cursor-mode", &cursor_mode_value);

    let object_path = self.proxy.record_window(props).await?;
    self
      .new_stream(
        connection,
        id,
        SourceType::WINDOW,
        object_path,
        GnomeStreamRestoreData::Window { app_id, title },
      )
      .await?;

    Ok(())
  }

  async fn new_stream(
    &mut self,
    connection: &Connection,
    id: u32,
    source_type: SourceType,
    object_path: OwnedObjectPath,
    restore_data: GnomeStreamRestoreData,
  ) -> Result<(), ZbusError> {
    let proxy = StreamProxy::new(connection, object_path).await?;
    let added_stream = proxy.receive_pipe_wire_stream_added().await?;
    let (position, size, mapping_id) = match proxy.parameters().await {
      Ok(parameters) => {
        let position = parameters
          .get("position")
          .and_then(|v| v.downcast_ref::<(i32, i32)>().ok());
        let size = parameters.get("size").and_then(|v| v.downcast_ref::<(i32, i32)>().ok());
        let mapping_id = parameters
          .get("mapping-id")
          .and_then(|v| v.downcast_ref::<&str>().ok())
          .map(|s| s.to_string())
          .or_else(|| {
            parameters
              .get("mapping-id")
              .and_then(|v| v.downcast_ref::<String>().ok())
          });
        (position, size, mapping_id)
      }
      Err(e) => {
        tracing::warn!("failed to fetch stream parameters: {}", e);
        (None, None, None)
      }
    };

    self.streams.push(GnomeStream {
      id,
      pipewire_node_id: None,
      source_type,
      position,
      size,
      mapping_id,
      added_stream,
      restore_data,
    });

    Ok(())
  }
}

#[derive(Clone)]
pub enum ScreencastStream {
  Monitor {
    id: u32,
    connector: String,
    match_string: String,
  },
  Window {
    id: u32,
    window_id: u64,
    app_id: String,
    title: String,
  },
}

// TODO: rename to `SessionState` in separate screencast module
struct ScreencastSession {
  multiple: bool,
  cursor_mode: CursorMode,
  source_type: SourceType,
  persist_mode: PersistMode,
  gnome_session: Option<GnomeSession>,
  restore_data: Option<OwnedVariant>,
  request_token: Option<HandleToken>,
}

impl Default for ScreencastSession {
  fn default() -> Self {
    Self {
      multiple: false,
      cursor_mode: CursorMode::HIDDEN,
      source_type: SourceType::MONITOR,
      persist_mode: PersistMode::DoNot,
      gnome_session: None,
      restore_data: None,
      request_token: None,
    }
  }
}

pub struct ScreencastBackend {
  ui_tx: Sender<ToUiMessage>,
  connection: Connection,
  display_state_tracker: Arc<Mutex<DisplayStateTracker>>,
  window_state_tracker: Arc<Mutex<WindowStateTracker>>,
  sessions: Arc<Mutex<HashMap<HandleToken, ScreencastSession>>>,
  mutter_screencast_proxy: ScreenCastProxy<'static>,
  counter: AtomicU32,
}

impl ScreencastBackend {
  pub async fn new(conn: &Connection, ui_tx: Sender<ToUiMessage>) -> Result<Self, AnyError> {
    let display_state_tracker = Mutex::new(DisplayStateTracker::new(conn).await?).into();
    let window_state_tracker = Mutex::new(WindowStateTracker::new(conn).await?).into();
    let sessions = Mutex::new(HashMap::new()).into();
    let mutter_screencast_proxy = ScreenCastProxy::new(conn).await?;

    Ok(Self {
      ui_tx,
      connection: conn.clone(),
      display_state_tracker,
      window_state_tracker,
      sessions,
      mutter_screencast_proxy,
      counter: AtomicU32::new(0),
    })
  }
}

#[async_trait::async_trait]
impl RequestImpl for ScreencastBackend {
  #[instrument(skip(self))]
  async fn close(&self, token: HandleToken) {
    tracing::info!("closing request");

    let Some(session_token) = ({
      let sessions = self.sessions.lock().await;
      sessions
        .iter()
        .find_map(|(t, s)| s.request_token.as_ref().is_some_and(|t| t == &token).then(|| t.clone()))
    }) else {
      return;
    };

    if let Err(e) = self.ui_tx.try_send(ToUiMessage::RequestClosed(session_token)) {
      tracing::warn!("failed to send close request to UI thread: {}", e);
    }
  }
}

#[async_trait::async_trait]
impl SessionImpl for ScreencastBackend {
  #[instrument(skip(self))]
  async fn session_closed(&self, session_token: HandleToken) -> Result<(), PortalError> {
    let mut sessions = self.sessions.lock().await;
    if let Some(session) = sessions.remove(&session_token) {
      tracing::info!("closing session");
      drop(sessions);
      if let Err(e) = self.ui_tx.try_send(ToUiMessage::CloseSession(session_token)) {
        tracing::warn!("failed to send close request to UI thread: {}", e);
      }
      if let Some(gnome_session) = session.gnome_session {
        gnome_session.stop().await?
      }
    }

    Ok(())
  }
}

#[async_trait::async_trait]
impl ScreencastImpl for ScreencastBackend {
  fn available_source_types(&self) -> SourceType {
    SourceType::MONITOR | SourceType::WINDOW
  }

  fn available_cursor_mode(&self) -> CursorMode {
    CursorMode::HIDDEN | CursorMode::EMBEDDED | CursorMode::METADATA
  }

  async fn create_session(
    &self,
    _: HandleToken,
    session_token: HandleToken,
    _: Option<MaybeAppID>,
    _: CreateSessionOptions,
  ) -> Result<CreateSessionResponse, PortalError> {
    let mut sessions = self.sessions.lock().await;
    sessions.insert(session_token.clone(), Default::default());

    Ok(CreateSessionResponse::new(session_token))
  }

  // TODO: support remote desktop session
  async fn select_sources(
    &self,
    _: HandleToken,
    session_token: HandleToken,
    _: Option<MaybeAppID>,
    options: SelectSourcesOptions,
  ) -> Result<SelectSourcesResponse, PortalError> {
    let mut sessions = self.sessions.lock().await;
    let Some(session) = sessions.get_mut(&session_token) else {
      return Err(PortalError::InvalidArgument("unknown session token".into()));
    };

    if let Some(m) = options.is_multiple() {
      session.multiple = m;
    }
    if let Some(c) = options.cursor_mode() {
      session.cursor_mode = c;
    }
    if let Some(p) = options.persist_mode() {
      session.persist_mode = p;
    }
    if let Some(s) = options.sources() {
      session.source_type = if s.is_empty() { SourceType::MONITOR } else { s };
    }

    if session.persist_mode != PersistMode::DoNot
      && let Some((provider, version, data)) = options.restore_data()
      && provider == RESTORE_DATA_PROVIDER
      && version == RESTORE_DATA_VERSION
    {
      session.restore_data = Some(data.try_to_owned().unwrap());
    }

    Ok(SelectSourcesResponse {})
  }

  #[instrument(skip(self), fields(app_id = ?client_app_id))]
  async fn start_cast(
    &self,
    token: HandleToken,
    session_token: HandleToken,
    client_app_id: Option<MaybeAppID>,
    window_identifier: Option<WindowIdentifierType>,
    _: StartCastOptions,
  ) -> Result<Streams, PortalError> {
    tracing::info!("starting screencast session");

    let (source_type, cursor_mode, multiple, persist_mode, stored_restore_data) = {
      let mut sessions = self.sessions.lock().await;
      let Some(session) = sessions.get_mut(&session_token) else {
        return Err(PortalError::InvalidArgument("unknown session token".into()));
      };
      session.request_token = Some(token);
      (
        session.source_type,
        session.cursor_mode,
        session.multiple,
        session.persist_mode,
        session.restore_data.clone(),
      )
    };

    let session_path = self.mutter_screencast_proxy.create_session(HashMap::new()).await?;
    let mut gnome_session = GnomeSession::new(&self.connection, session_path).await?;

    let restored_streams = if persist_mode != PersistMode::DoNot
      && let Some(d) = stored_restore_data.as_ref()
    {
      if let Ok((_, _, a)) = d.downcast_ref::<(i64, i64, Array)>() {
        self.restore_streams(a.iter(), source_type).await
      } else {
        tracing::debug!("unknown restore data");
        None
      }
    } else {
      None
    };

    let (remember, prompted_streams) = if restored_streams.is_none() {
      let (tx, rx) = unbounded();
      let (monitors, windows) = {
        let mut display_state = self.display_state_tracker.lock().await;
        let mut window_state = self.window_state_tracker.lock().await;

        if let Err(e) = display_state.refresh().await {
          tracing::warn!("failed to refresh display state: {}", e);
        }
        if let Err(e) = window_state.refresh().await {
          tracing::warn!("failed to refresh window state: {}", e);
        }

        (display_state.monitors().clone(), window_state.windows().clone())
      };

      let popup_data = PopupData {
        session_token: session_token.clone(),
        popup_type: PopupType::Screencast(
          ScreencastData {
            app_id: client_app_id.map(|i| i.to_string()),
            backend_tx: tx,
            multiple,
            source_type,
            persist_mode,
            monitors,
            windows,
          },
          window_identifier.and_then(|ty| {
            if let WindowIdentifierType::Wayland(id) = ty {
              Some(id)
            } else {
              None
            }
          }),
        ),
      };

      if let Err(e) = self.ui_tx.send(ToUiMessage::NewPopup(popup_data)).await {
        tracing::warn!("failed to send UI message: {}", e);
        return Err(PortalError::Failed(format!("cannot start UI: {}", e)));
      }
      let backend_msg = rx.recv().await;

      match backend_msg {
        Ok(r) => match r {
          ScreencastResponse::Success((b, v)) => {
            tracing::info!(selected_sources = v.len(), "ui accepted screencast");
            let mut res = Vec::new();
            for choice in v {
              let id = self.counter.fetch_add(1, Ordering::Relaxed);
              match choice {
                ScreencastStreamChoice::Monitor {
                  connector,
                  match_string,
                } => res.push(ScreencastStream::Monitor {
                  id,
                  connector,
                  match_string,
                }),
                ScreencastStreamChoice::Window {
                  window_id,
                  app_id,
                  title,
                } => res.push(ScreencastStream::Window {
                  id,
                  window_id,
                  app_id,
                  title,
                }),
              }
            }
            (b, res)
          }
          ScreencastResponse::Cancel => {
            tracing::info!("ui cancelled screencast");
            return Err(PortalError::Cancelled("user cancelled".into()));
          }
        },
        Err(e) => {
          tracing::warn!("failed to receive data from UI: {}", e);
          return Err(PortalError::Failed(format!("failed to receive data from UI: {}", e)));
        }
      }
    } else {
      (false, Vec::new())
    };

    let streams_iter = if let Some(s) = restored_streams.as_ref() {
      s.iter()
    } else {
      prompted_streams.iter()
    };
    let should_return_restore_data = persist_mode != PersistMode::DoNot && (restored_streams.is_some() || remember);

    for stream in streams_iter {
      match stream {
        ScreencastStream::Monitor {
          id,
          connector,
          match_string,
        } => {
          if source_type.contains(SourceType::MONITOR) {
            gnome_session
              .record_monitor(
                &self.connection,
                *id,
                connector.to_string(),
                match_string.to_string(),
                cursor_mode,
              )
              .await?;
          }
        }
        ScreencastStream::Window {
          id,
          window_id,
          app_id,
          title,
        } => {
          if source_type.contains(SourceType::WINDOW) {
            gnome_session
              .record_window(
                &self.connection,
                *id,
                *window_id,
                app_id.to_string(),
                title.to_string(),
                cursor_mode,
              )
              .await?;
          }
        }
      }
    }

    gnome_session.start().await?;

    let mut streams = Vec::new();
    let mut restore_data = Array::new(&Signature::try_from("uuv").unwrap());
    let last_used_time = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |d| d.as_micros().try_into().unwrap_or(i64::MAX));
    let creation_time = stored_restore_data
      .as_ref()
      .and_then(|d| d.downcast_ref::<(i64, i64, Array)>().ok())
      .map_or(last_used_time, |(t, _, _)| t);

    for stream in gnome_session.streams.iter() {
      if let Some(node_id) = stream.pipewire_node_id {
        let mut stream_builder = StreamBuilder::new(node_id)
          .id(Some(stream.id.to_string()))
          .source_type(stream.source_type);

        stream_builder = stream_builder.position(stream.position);
        stream_builder = stream_builder.size(stream.size);
        stream_builder = stream_builder.mapping_id(stream.mapping_id.clone());

        streams.push(stream_builder.build());

        if should_return_restore_data {
          let stream_data = match &stream.restore_data {
            GnomeStreamRestoreData::Monitor { match_string } => Variant::from(match_string.to_string()),
            GnomeStreamRestoreData::Window { app_id, title } => Variant::from((app_id.to_string(), title.to_string())),
          };

          restore_data
            .append((stream.id, stream.source_type.bits(), stream_data).into())
            .unwrap();
        }
      }
    }

    let mut resp = StreamsBuilder::new(streams);

    if should_return_restore_data {
      resp = resp.persist_mode(Some(persist_mode)).restore_data(Some((
        RESTORE_DATA_PROVIDER.to_string(),
        RESTORE_DATA_VERSION,
        Variant::from((creation_time, last_used_time, restore_data))
          .try_into_owned()
          .unwrap(),
      )));
    }

    let mut sessions = self.sessions.lock().await;
    if let Some(s) = sessions.get_mut(&session_token) {
      s.gnome_session = Some(gnome_session)
    } else {
      gnome_session.stop().await?
    }

    Ok(resp.build())
  }
}

impl ScreencastBackend {
  async fn restore_streams<'a>(
    &'a self,
    iter: impl Iterator<Item = &'a Variant<'a>>,
    source_types: SourceType,
  ) -> Option<Vec<ScreencastStream>> {
    let mut streams = Vec::new();
    let mut display_state = self.display_state_tracker.lock().await;
    let mut window_state = self.window_state_tracker.lock().await;

    if let Err(e) = display_state.refresh().await {
      tracing::warn!("failed to refresh display state: {}", e);
    }
    if let Err(e) = window_state.refresh().await {
      tracing::warn!("failed to refresh window state: {}", e);
    }

    for stream in iter {
      let Ok((id, source_type, data)) = stream.to_owned().downcast::<(u32, u32, OwnedVariant)>() else {
        tracing::debug!("failed to decode stream restore data");
        return None;
      };

      match source_type {
        v if v == SourceType::MONITOR.bits() => {
          if !source_types.contains(SourceType::MONITOR) {
            return None;
          }

          let monitor = display_state.find_monitor(data.downcast_ref().ok()?)?;
          streams.push(ScreencastStream::Monitor {
            id,
            connector: monitor.connector.to_string(),
            match_string: monitor.match_string(),
          });
        }
        v if v == SourceType::WINDOW.bits() => {
          if !source_types.contains(SourceType::WINDOW) {
            return None;
          }

          let (app_id, title): (String, String) = data.downcast_ref::<Structure>().ok()?.try_into().ok()?;
          let mut matched = false;
          for (wid, window) in window_state.windows() {
            if window.app_id != app_id {
              continue;
            }

            // TODO: levenshtein distance search
            if title == window.title {
              streams.push(ScreencastStream::Window {
                id,
                window_id: *wid,
                app_id,
                title,
              });
              matched = true;
              break;
            }
          }

          if !matched {
            return None;
          }
        }
        v if v == SourceType::VIRTUAL.bits() => {
          return None;
        }
        v => {
          tracing::debug!("unknown source type: {}", v);
          return None;
        }
      }
    }

    if streams.is_empty() { None } else { Some(streams) }
  }
}
