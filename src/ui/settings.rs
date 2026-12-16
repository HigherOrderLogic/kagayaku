use std::{collections::BTreeMap, sync::Arc};

use iced::{
  Element, Length, Task, keyboard,
  widget::{button, column, row, scrollable, space, text},
  window,
};
use smol::{channel::Sender, lock::Mutex};

use crate::{
  common::GlobalShortcutBinding,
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
}

pub struct Settings {
  window_id: window::Id,
  known: Arc<Mutex<BTreeMap<String, Vec<GlobalShortcutBinding>>>>,
  rebind_tx: Sender<String>,
  capturing: Option<Target>,
}

impl Settings {
  pub fn new(
    window_id: window::Id,
    known: Arc<Mutex<BTreeMap<String, Vec<GlobalShortcutBinding>>>>,
    rebind_tx: Sender<String>,
  ) -> Self {
    Self {
      window_id,
      known,
      rebind_tx,
      capturing: None,
    }
  }

  pub fn window_id(&self) -> window::Id {
    self.window_id
  }

  pub fn is_capturing(&self) -> bool {
    self.capturing.is_some()
  }

  pub fn update(&mut self, message: Message) -> Task<Message> {
    match message {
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

    let changed = self
      .known
      .lock_blocking()
      .get_mut(&target.app_id)
      .is_some_and(|shortcuts| {
        shortcuts
          .iter_mut()
          .find(|s| s.id == target.shortcut_id)
          .is_some_and(|s| {
            s.trigger = trigger;
            true
          })
      });

    if changed && let Err(e) = self.rebind_tx.try_send(target.app_id) {
      tracing::warn!("failed to send rebind request: {}", e);
    }

    Task::none()
  }

  pub fn view(&self) -> Element<'_, Message> {
    let mut list = column![].spacing(12);
    let known = self.known.lock_blocking();

    if known.is_empty() {
      list = list.push(text("No application has registered global shortcuts"));
    }

    for (app_id, shortcuts) in known.iter() {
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
