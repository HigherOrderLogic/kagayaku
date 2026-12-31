use std::sync::Arc;

use iced::{
  Element, Length, Task, keyboard,
  widget::{button, column, row, scrollable, space, text},
  window,
};
use smol::channel::Sender;

use crate::{
  common::{GlobalShortcutBinding, ShortcutStore},
  ui::accelerator::{Capture, capture},
};

#[derive(Clone, PartialEq)]
pub struct Target {
  app_id: String,
  shortcut_id: String,
}

#[derive(Clone)]
pub enum Message {
  Capture(Target),
  Clear(Target),
  Keyboard(keyboard::Event),
  Loaded(Vec<(String, Vec<GlobalShortcutBinding>)>),
}

pub struct Settings {
  window_id: window::Id,
  store: Arc<ShortcutStore>,
  rebind_tx: Sender<String>,
  apps: Vec<(String, Vec<GlobalShortcutBinding>)>,
  capturing: Option<Target>,
}

impl Settings {
  pub fn new(window_id: window::Id, store: Arc<ShortcutStore>, rebind_tx: Sender<String>) -> Self {
    Self {
      window_id,
      store,
      rebind_tx,
      apps: Vec::new(),
      capturing: None,
    }
  }

  pub fn reload(&self) -> Task<Message> {
    let store = Arc::clone(&self.store);
    Task::future(async move { store.apps().await }).map(Message::Loaded)
  }

  pub fn window_id(&self) -> window::Id {
    self.window_id
  }

  pub fn is_capturing(&self) -> bool {
    self.capturing.is_some()
  }

  pub fn update(&mut self, message: Message) -> Task<Message> {
    match message {
      Message::Loaded(apps) => {
        self.apps = apps;
        Task::none()
      }
      Message::Capture(target) => {
        self.capturing = Some(target);
        Task::none()
      }
      Message::Clear(target) => self.set_trigger(target, None),
      Message::Keyboard(event) => {
        let Some(target) = self.capturing.clone() else {
          return Task::none();
        };
        match capture(&event) {
          Capture::Ignored => Task::none(),
          Capture::Cancelled => {
            self.capturing = None;
            Task::none()
          }
          Capture::Accelerator(accelerator) => self.set_trigger(target, Some(accelerator)),
        }
      }
    }
  }

  fn set_trigger(&mut self, target: Target, trigger: Option<String>) -> Task<Message> {
    self.capturing = None;

    let store = Arc::clone(&self.store);
    let rebind_tx = self.rebind_tx.clone();

    Task::future(async move {
      if store.set_trigger(&target.app_id, &target.shortcut_id, trigger).await
        && let Err(e) = rebind_tx.try_send(target.app_id)
      {
        tracing::warn!("failed to send rebind request: {}", e);
      }
      store.apps().await
    })
    .map(Message::Loaded)
  }

  pub fn view(&self) -> Element<'_, Message> {
    let mut list = column![].spacing(12);

    if self.apps.is_empty() {
      list = list.push(text("No application has registered global shortcuts"));
    }

    for (app_id, shortcuts) in self.apps.iter() {
      let rows = column(shortcuts.iter().map(|shortcut| {
        let target = Target {
          app_id: app_id.clone(),
          shortcut_id: shortcut.id.clone(),
        };
        let trigger = if self.capturing.as_ref().is_some_and(|c| c == &target) {
          "Press a key combination…".to_string()
        } else {
          shortcut.trigger.clone().unwrap_or_else(|| "Not set".into())
        };

        row![
          text(shortcut.description.clone()).width(Length::Fill),
          text(trigger).size(12),
          button("Set").on_press(Message::Capture(target.clone())),
          button("Clear").on_press(Message::Clear(target)),
        ]
        .spacing(4)
        .into()
      }))
      .spacing(4);

      list = list.push(
        column![
          row![text(app_id.clone()).size(16), space::horizontal()].spacing(4),
          rows
        ]
        .spacing(4),
      );
    }

    column![text("Global shortcuts").size(20), scrollable(list).height(Length::Fill)]
      .spacing(8)
      .padding(8)
      .into()
  }
}
