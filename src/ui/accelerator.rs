use iced::keyboard::{self, Key, key::Named};

pub enum Capture {
  Ignored,
  Cancelled,
  Accelerator(String),
}

pub fn capture(event: &keyboard::Event) -> Capture {
  let keyboard::Event::KeyPressed {
    key, modifiers, repeat, ..
  } = event
  else {
    return Capture::Ignored;
  };

  if *repeat
    || matches!(
      key,
      Key::Named(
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
    return Capture::Ignored;
  }

  if *key == Key::Named(Named::Escape) {
    return Capture::Cancelled;
  }

  accelerator(key, *modifiers).map_or(Capture::Ignored, Capture::Accelerator)
}

fn accelerator(key: &Key, modifiers: keyboard::Modifiers) -> Option<String> {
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

  match key {
    Key::Character(c) => accelerator.push_str(c),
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
      accelerator.push_str(&name)
    }
    Key::Unidentified => return None,
  }

  Some(accelerator)
}
