use std::{collections::BTreeMap, io::stderr, sync::Arc, thread::Builder as ThreadBuilder};

use anyhow::{Context, Error as AnyError};
use kagayaku::{backend::backend_main, ui::ui_main};
use smol::{block_on, channel::unbounded, lock::Mutex};
use tracing_subscriber::{EnvFilter, Registry, fmt, layer::SubscriberExt, util::SubscriberInitExt};

fn main() -> Result<(), AnyError> {
  Registry::default()
    .with(
      EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(format!("{}=debug", env!("CARGO_BIN_NAME")))),
    )
    .with(fmt::layer().with_writer(stderr))
    .init();

  let (tx, rx) = unbounded();
  let (rebind_tx, rebind_rx) = unbounded();
  let known = Mutex::new(BTreeMap::new()).into();
  let backend_known = Arc::clone(&known);

  ThreadBuilder::new()
    .name("backend".into())
    .spawn(move || {
      if let Err(e) = block_on(backend_main(tx, backend_known, rebind_rx)) {
        tracing::error!("main function returns error: {}", e);
      }
    })
    .context("failed to spawn backend thread")?;

  ui_main(rx, known, rebind_tx).context("ui event loop returns error")
}
