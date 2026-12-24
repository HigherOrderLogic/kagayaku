mod accelerator;
mod global_shortcuts;
mod screencast;
mod settings;
mod wayland;

use std::{
  collections::{HashMap, VecDeque},
  sync::Arc,
  thread::Builder as ThreadBuilder,
};

use ashpd::desktop::HandleToken;
use futures_util::SinkExt;
use iced::{
  Element, Settings as IcedSettings, Size, Subscription, Task, daemon, exit, keyboard, stream,
  wgpu::rwh::{RawDisplayHandle, RawWindowHandle},
  widget::space,
  window::{self, Level, UserAttention, close_requests, request_user_attention, settings::PlatformSpecific},
};
use sctk::reexports::{
  calloop::channel::{Sender as CalloopSender, channel as calloop_channel},
  client::{
    Connection, Proxy,
    backend::{Backend, ObjectId},
    protocol::wl_surface::WlSurface,
  },
};
use smol::{
  channel::{Receiver, Sender, unbounded},
  lock::RwLock,
};
use tracing::instrument;

use crate::{
  common::{GlobalShortcutsData, PopupData, PopupType, ScreencastData, ShortcutStore, ToUiMessage},
  ui::{
    global_shortcuts::{GlobalShortcuts as GlobalShortcutsContent, Message as GlobalShortcutsMessage},
    screencast::{Icon, Message as ScreencastMessage, Screencast, icon_tasks},
    settings::{Message as SettingsMessage, Settings},
    wayland::{ToWaylandMessage, run_wayland_loop},
  },
};

const APP_ID: &str = "com.hol.kagayaku";

#[derive(Clone)]
enum WaylandMessage {
  ParentDestroyed(window::Id),
}

pub enum PopupMessage {
  Screencast(ScreencastMessage),
  GlobalShortcuts(GlobalShortcutsMessage),
}

enum Message {
  PopupReceived(Option<PopupData>),
  WindowCloseRequested(window::Id),
  PopupSessionClosed(HandleToken),
  PopupRequestClosed(HandleToken),
  Popup(PopupMessage),
  Settings(SettingsMessage),
  SettingsRequested,
  WaylandReady(Connection, WlSurface, Option<String>, window::Id),
  Wayland(WaylandMessage),
  Exit,
  None,
}

enum ActivePopupContent {
  Screencast(Screencast),
  GlobalShortcuts(GlobalShortcutsContent),
}

impl ActivePopupContent {
  fn cancel(&self) {
    match self {
      Self::Screencast(content) => content.cancel(),
      Self::GlobalShortcuts(content) => content.cancel(),
    }
  }
}

struct ActivePopup {
  session_token: HandleToken,
  app_id: Option<String>,
  window_id: window::Id,
  wayland_tx: Option<CalloopSender<ToWaylandMessage>>,
  content: ActivePopupContent,
}

struct Daemon {
  settings: Option<Settings>,
  store: Arc<ShortcutStore>,
  rebind_tx: Sender<String>,
  active_popup: Option<ActivePopup>,
  queued_popups: VecDeque<PopupData>,
  icons_cache: Arc<RwLock<HashMap<String, Option<Icon>>>>,
}

impl Daemon {
  fn activate_popup(&mut self, popup_data: PopupData) -> Task<Message> {
    let PopupData {
      session_token,
      popup_type,
    } = popup_data;

    match popup_type {
      PopupType::Screencast(d, w) => self.activate_screencast(session_token, d, w),
      PopupType::GlobalShortcuts(d, w) => self.activate_global_shortcuts(session_token, d, w),
    }
  }

  fn activate_screencast(
    &mut self,
    session_token: HandleToken,
    data: ScreencastData,
    parent_window: Option<String>,
  ) -> Task<Message> {
    let app_id = data.app_id.clone();

    tracing::info!("starting ui popup for {}", session_token);

    let (window_id, open_task) = window::open(window::Settings {
      platform_specific: PlatformSpecific {
        application_id: APP_ID.into(),
        ..Default::default()
      },
      size: Size::new(640., 540.),
      position: window::Position::Centered,
      level: Level::AlwaysOnTop,
      exit_on_close_request: false,
      ..Default::default()
    });

    let icon_task = Task::batch(icon_tasks(&data.windows, self.icons_cache.clone()));
    let content = Screencast::new(data);

    self.active_popup = Some(ActivePopup {
      session_token,
      app_id,
      window_id,
      wayland_tx: None,
      content: ActivePopupContent::Screencast(content),
    });

    Task::batch([
      icon_task.map(|m| Message::Popup(PopupMessage::Screencast(m))),
      wayland_ready(open_task, parent_window),
    ])
  }

  fn activate_global_shortcuts(
    &mut self,
    session_token: HandleToken,
    data: GlobalShortcutsData,
    parent_window: Option<String>,
  ) -> Task<Message> {
    let app_id = data.app_id.clone();

    tracing::info!("starting global shortcuts popup for {}", session_token);

    let (window_id, open_task) = window::open(window::Settings {
      platform_specific: PlatformSpecific {
        application_id: APP_ID.into(),
        ..Default::default()
      },
      size: Size::new(480., 400.),
      position: window::Position::Centered,
      level: Level::AlwaysOnTop,
      exit_on_close_request: false,
      ..Default::default()
    });

    let content = GlobalShortcutsContent::new(data);

    self.active_popup = Some(ActivePopup {
      session_token,
      app_id,
      window_id,
      wayland_tx: None,
      content: ActivePopupContent::GlobalShortcuts(content),
    });

    wayland_ready(open_task, parent_window)
  }

  fn close_active(&mut self) -> Task<Message> {
    let Some(mut active_popup) = self.active_popup.take() else {
      tracing::warn!("there's no popup to close");
      return Task::none();
    };

    active_popup.wayland_tx.take();

    let close_task = window::close(active_popup.window_id);

    if let Some(next_popup) = self.queued_popups.pop_front() {
      tracing::info!("opening queued popup request");
      Task::batch([close_task, self.activate_popup(next_popup)])
    } else {
      close_task
    }
  }

  fn close_active_with_cancel(&mut self) -> Task<Message> {
    if let Some(active_popup) = self.active_popup.as_ref() {
      active_popup.content.cancel();
    }

    self.close_active()
  }

  #[instrument(skip_all)]
  fn update(&mut self, msg: Message) -> Task<Message> {
    match msg {
      Message::PopupReceived(Some(popup_data)) => {
        if self.active_popup.is_some() {
          tracing::info!("other popup already running, queueing request");
          self.queued_popups.push_back(popup_data);
          return Task::none();
        }
        self.activate_popup(popup_data)
      }
      Message::PopupReceived(None) => {
        tracing::info!("ui request channel closed; exiting ui loop");
        exit()
      }
      Message::WindowCloseRequested(window_id) => {
        if self.settings.as_ref().is_some_and(|s| s.window_id() == window_id) {
          self.settings = None;
          return window::close(window_id);
        }

        let Some(active_popup) = self.active_popup.as_ref() else {
          return Task::none();
        };
        if active_popup.window_id != window_id {
          return Task::none();
        }
        tracing::info!("popup close requested, cancelling request");
        self.close_active_with_cancel()
      }
      Message::PopupSessionClosed(session_token) => {
        if self
          .active_popup
          .as_ref()
          .is_some_and(|p| p.session_token == session_token)
        {
          tracing::info!("popup cancelled by backend for session {}", session_token);
          self.close_active_with_cancel()
        } else {
          self.queued_popups.retain(|p| p.session_token != session_token);
          Task::none()
        }
      }
      Message::PopupRequestClosed(session_token) => {
        if self
          .active_popup
          .as_ref()
          .is_some_and(|p| p.session_token == session_token)
        {
          tracing::info!("popup closed by request for session {}", session_token);
          self.close_active_with_cancel()
        } else {
          self.queued_popups.retain(|p| p.session_token != session_token);
          Task::none()
        }
      }
      Message::Popup(message) => {
        if let Some(active_popup) = self.active_popup.as_mut() {
          match (message, &mut active_popup.content) {
            (PopupMessage::Screencast(msg), ActivePopupContent::Screencast(c)) => match msg {
              ScreencastMessage::Close(response) => {
                c.send(response);
                self.close_active()
              }
              other => c.update(other).map(|m| Message::Popup(PopupMessage::Screencast(m))),
            },
            (PopupMessage::GlobalShortcuts(msg), ActivePopupContent::GlobalShortcuts(c)) => match msg {
              GlobalShortcutsMessage::Close(r) => {
                c.send(r);
                self.close_active()
              }
              other => c
                .update(other)
                .map(|m| Message::Popup(PopupMessage::GlobalShortcuts(m))),
            },
            _ => unreachable!(),
          }
        } else {
          Task::none()
        }
      }
      Message::Settings(message) => {
        if let Some(settings) = self.settings.as_mut() {
          settings.update(message).map(Message::Settings)
        } else {
          Task::none()
        }
      }
      Message::SettingsRequested => {
        if let Some(s) = self.settings.as_ref() {
          tracing::info!("focusing pre-existing settings window");
          return request_user_attention(s.window_id(), UserAttention::Informational.into());
        }

        tracing::info!("opening settings window");

        let (window_id, open_task) = window::open(window::Settings {
          platform_specific: PlatformSpecific {
            application_id: format!("{}.settings", APP_ID),
            ..Default::default()
          },
          exit_on_close_request: false,
          ..Default::default()
        });
        let settings = Settings::new(window_id, self.store.clone(), self.rebind_tx.clone());
        let load_task = settings.reload();
        self.settings = settings.into();

        Task::batch([open_task.discard(), load_task.map(Message::Settings)])
      }
      Message::WaylandReady(conn, surface, parent, wid) => {
        if let Some(p) = self.active_popup.as_mut()
          && p.window_id == wid
          && p.wayland_tx.is_none()
        {
          let (tx, channel) = calloop_channel();
          let (to_ui, to_ui_rx) = unbounded();

          p.wayland_tx = tx.clone().into();

          if let Some(p) = parent
            && let Err(e) = tx.send(ToWaylandMessage::SetParent(surface, p, wid))
          {
            tracing::warn!("failed to send message to wayland thread: {}", e)
          };

          ThreadBuilder::new()
            .spawn(|| {
              if let Err(e) = run_wayland_loop(conn, channel, to_ui) {
                tracing::error!("wayland event loop stopped: {}", e);
              }
            })
            .expect("failed to spawn wayland thread");

          Task::stream(to_ui_rx).map(Message::Wayland)
        } else {
          Task::none()
        }
      }
      Message::Wayland(WaylandMessage::ParentDestroyed(wid)) => {
        if self.active_popup.as_ref().is_some_and(|p| p.window_id == wid) {
          tracing::info!("parent window for popup {} closed, cancelling", wid);
          self.close_active_with_cancel()
        } else {
          Task::none()
        }
      }
      Message::Exit => {
        if let Some(active_popup) = self.active_popup.take() {
          tracing::info!("closing active popup before exiting");
          active_popup.content.cancel();
        };

        exit()
      }
      Message::None => Task::none(),
    }
  }

  fn view(&self, id: window::Id) -> Element<'_, Message> {
    if let Some(s) = self.settings.as_ref().filter(|s| s.window_id() == id) {
      return s.view().map(Message::Settings);
    }

    let Some(active_popup) = self.active_popup.as_ref().filter(|a| a.window_id == id) else {
      return space().into();
    };

    match &active_popup.content {
      ActivePopupContent::Screencast(content) => content.view().map(|m| Message::Popup(PopupMessage::Screencast(m))),
      ActivePopupContent::GlobalShortcuts(content) => {
        content.view().map(|m| Message::Popup(PopupMessage::GlobalShortcuts(m)))
      }
    }
  }

  fn subscription(&self) -> Subscription<Message> {
    let close = close_requests().map(Message::WindowCloseRequested);
    let Some(active_popup) = self.active_popup.as_ref() else {
      let keyboard = self
        .settings
        .as_ref()
        .filter(|s| s.is_capturing())
        .map(|_| keyboard::listen().map(|e| Message::Settings(SettingsMessage::Keyboard(e))));
      return Subscription::batch([Some(close), keyboard].into_iter().flatten());
    };

    match &active_popup.content {
      ActivePopupContent::Screencast(_) => close,
      ActivePopupContent::GlobalShortcuts(_) => Subscription::batch([
        close,
        keyboard::listen().map(|e| Message::Popup(PopupMessage::GlobalShortcuts(GlobalShortcutsMessage::Keyboard(e)))),
      ]),
    }
  }
}

fn wayland_ready(open_task: Task<window::Id>, parent: Option<String>) -> Task<Message> {
  open_task.then(move |id| {
    let parent = parent.clone();
    window::run(id, move |w| {
      let Ok(RawWindowHandle::Wayland(window_handle)) = w.window_handle().map(|h| h.as_raw()) else {
        return Message::None;
      };
      let Ok(RawDisplayHandle::Wayland(display_handle)) = w.display_handle().map(|h| h.as_raw()) else {
        return Message::None;
      };
      let backend = unsafe { Backend::from_foreign_display(display_handle.display.as_ptr().cast()) };
      let conn = Connection::from_backend(backend);
      let Ok(surface_id) =
        (unsafe { ObjectId::from_ptr(WlSurface::interface(), window_handle.surface.as_ptr().cast()) })
      else {
        return Message::None;
      };
      let Ok(surface) = WlSurface::from_id(&conn, surface_id) else {
        tracing::warn!("invalid wl_surface id");
        return Message::None;
      };
      Message::WaylandReady(conn, surface, parent, id)
    })
  })
}

pub fn ui_main(ui_rx: Receiver<ToUiMessage>, store: Arc<ShortcutStore>, rebind_tx: Sender<String>) -> iced::Result {
  tracing::info!("starting UI loop");
  daemon(
    move || {
      let ui_rx_clone = ui_rx.clone();
      let store = store.clone();
      let rebind_tx = rebind_tx.clone();
      (
        Daemon {
          settings: None,
          store,
          rebind_tx,
          active_popup: None,
          queued_popups: VecDeque::new(),
          icons_cache: RwLock::new(HashMap::new()).into(),
        },
        Task::stream(stream::channel(10, async move |mut out| {
          loop {
            match ui_rx_clone.recv().await {
              Ok(m) => match m {
                ToUiMessage::NewPopup(d) => out.send(Message::PopupReceived(Some(d))).await.unwrap(),
                ToUiMessage::CloseSession(t) => out.send(Message::PopupSessionClosed(t)).await.unwrap(),
                ToUiMessage::RequestClosed(t) => out.send(Message::PopupRequestClosed(t)).await.unwrap(),
                ToUiMessage::OpenSettings => out.send(Message::SettingsRequested).await.unwrap(),
              },
              Err(e) => {
                tracing::info!("channel from backend closed: {}", e);
                out.send(Message::Exit).await.unwrap();
                break;
              }
            }
          }
        })),
      )
    },
    Daemon::update,
    Daemon::view,
  )
  .settings(IcedSettings {
    id: Some(APP_ID.into()),
    ..Default::default()
  })
  .title(|daemon: &Daemon, id| {
    if daemon.settings.as_ref().is_some_and(|s| s.window_id() == id) {
      return "Kagayaku Settings".into();
    }

    let Some(active_popup) = daemon.active_popup.as_ref() else {
      return "Kagayaku".into();
    };

    let action = match &active_popup.content {
      ActivePopupContent::Screencast(_) => "Share with",
      ActivePopupContent::GlobalShortcuts(_) => "Global shortcuts for",
    };

    if let Some(app_id) = active_popup.app_id.as_ref() {
      format!("{action} {app_id}")
    } else {
      action.into()
    }
  })
  .subscription(Daemon::subscription)
  .run()
}
