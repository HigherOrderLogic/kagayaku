use iced::{
  Element, Length, Task,
  keyboard::{self, Key, key::Named},
  widget::{button, column, row, scrollable, space, text},
};
use smol::channel::Sender;

use crate::common::{GlobalShortcutBinding, GlobalShortcutsData, GlobalShortcutsResponse};

#[derive(Clone)]
pub enum Message {
  Capture(usize),
  Clear(usize),
  Keyboard(keyboard::Event),
  Cancel,
  Save,
  Close(GlobalShortcutsResponse),
}

struct Entry {
  id: String,
  description: String,
  trigger: Option<String>,
}

pub struct GlobalShortcuts {
  app_id: Option<String>,
  backend_tx: Sender<GlobalShortcutsResponse>,
  shortcuts: Vec<Entry>,
  capturing: Option<usize>,
}

impl GlobalShortcuts {
  pub fn new(data: GlobalShortcutsData) -> Self {
    let GlobalShortcutsData {
      app_id,
      backend_tx,
      shortcuts,
    } = data;

    Self {
      app_id,
      backend_tx,
      shortcuts: shortcuts
        .into_iter()
        .map(|shortcut| Entry {
          id: shortcut.id,
          description: shortcut.description,
          trigger: shortcut.trigger,
        })
        .collect(),
      capturing: None,
    }
  }

  pub fn send(&self, response: GlobalShortcutsResponse) {
    if let Err(e) = self.backend_tx.try_send(response) {
      tracing::warn!("failed to send message to backend: {}", e);
    }
  }

  pub fn cancel(&self) {
    self.send(GlobalShortcutsResponse::Cancel);
  }

  pub fn update(&mut self, message: Message) -> Task<Message> {
    match message {
      Message::Capture(idx) => {
        self.capturing = Some(idx);
        Task::none()
      }
      Message::Clear(idx) => {
        if let Some(e) = self.shortcuts.get_mut(idx) {
          e.trigger = None;
        }
        self.capturing = None;
        Task::none()
      }
      Message::Keyboard(event) => {
        if let Some(idx) = self.capturing
          && let keyboard::Event::KeyPressed {
            key, modifiers, repeat, ..
          } = event
          && !repeat
          && !matches!(
            key,
            keyboard::Key::Named(
              Named::Alt
                | Named::AltGraph
                | Named::CapsLock
                | Named::Control
                | Named::Fn
                | Named::FnLock
                | Named::NumLock
                | Named::ScrollLock
                | Named::Shift
                | Named::Symbol
                | Named::SymbolLock
                | Named::Meta
                | Named::Hyper
                | Named::Super
            )
          )
        {
          if key == Key::Named(Named::Escape) {
            self.capturing = None;
          } else {
            if let Some(k) = key_name(&key).as_ref()
              && let Some(e) = self.shortcuts.get_mut(idx)
            {
              let mut accelerator = String::new();

              if modifiers.contains(keyboard::Modifiers::CTRL) {
                accelerator.push_str("<ctrl>");
              }
              if modifiers.contains(keyboard::Modifiers::SHIFT) {
                accelerator.push_str("<shift>");
              }
              if modifiers.contains(keyboard::Modifiers::ALT) {
                accelerator.push_str("<alt>");
              }
              if modifiers.contains(keyboard::Modifiers::LOGO) {
                accelerator.push_str("<super>");
              }

              accelerator.push_str(k);
              e.trigger = Some(accelerator);
              self.capturing = None;
            }
          }
        }

        Task::none()
      }
      Message::Save => Task::done(Message::Close(GlobalShortcutsResponse::Bind(
        self
          .shortcuts
          .iter()
          .map(|entry| GlobalShortcutBinding {
            id: entry.id.clone(),
            description: entry.description.clone(),
            trigger: entry.trigger.clone(),
          })
          .collect(),
      ))),
      Message::Cancel => Task::done(Message::Close(GlobalShortcutsResponse::Cancel)),
      Message::Close(_) => unreachable!(),
    }
  }

  pub fn view(&self) -> Element<'_, Message> {
    let prompt = if let Some(a) = self.app_id.as_ref() {
      text(format!("Choose shortcuts for {a}"))
    } else {
      text("Choose shortcuts for the requesting application")
    };

    let rows = self.shortcuts.iter().enumerate().map(|(idx, entry)| {
      let trigger = if self.capturing.is_some_and(|c| c == idx) {
        "Press a key combination…".into()
      } else {
        entry
          .trigger
          .as_ref()
          .map_or_else(|| "Not set".into(), |t| t.to_string())
      };

      row![
        column![text(entry.description.as_str()), text(trigger).size(12)].width(Length::Fill),
        button("Set").on_press(Message::Capture(idx)),
        button("Clear").on_press(Message::Clear(idx)),
      ]
      .spacing(4)
      .into()
    });

    let save = if self.shortcuts.iter().all(|e| e.trigger.is_some()) {
      button("Bind").on_press(Message::Save)
    } else {
      button("Bind")
    };
    let cancel = button("Cancel").on_press(Message::Cancel);
    let bottom = row![space::horizontal(), save, cancel].spacing(4).width(Length::Fill);

    column![prompt, scrollable(column(rows).spacing(4)).height(Length::Fill), bottom]
      .spacing(8)
      .padding(8)
      .into()
  }
}

fn key_name(key: &Key) -> Option<String> {
  match key {
    Key::Character(c) => Some(c.to_string()),
    Key::Named(n) => {
      let name = match n {
        Named::Enter => "Return".into(),
        Named::Space => "space".into(),
        Named::Escape => "Escape".into(),
        Named::Tab => "Tab".into(),
        Named::Backspace => "BackSpace".into(),
        Named::Delete => "Delete".into(),
        Named::Insert => "Insert".into(),
        Named::Home => "Home".into(),
        Named::End => "End".into(),
        Named::PageUp => "Page_Up".into(),
        Named::PageDown => "Page_Down".into(),
        Named::ArrowLeft => "Left".into(),
        Named::ArrowRight => "Right".into(),
        Named::ArrowUp => "Up".into(),
        Named::ArrowDown => "Down".into(),
        other => {
          let name = format!("{:?}", other);
          if name
            .strip_prefix('F')
            .is_some_and(|d| !d.is_empty() && d.parse::<u32>().is_ok())
          {
            name
          } else {
            return None;
          }
        }
      };
      Some(name)
    }
    Key::Unidentified => None,
  }
}
