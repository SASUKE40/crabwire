//! Runs the application and replaces it in place when its settings change.
//!
//! Each application lives in a runtime of its own. Shutting that down ends every loop its blocks started, so the next
//! one never competes with leftovers. The listening socket outlives them all: connections wait in its queue meanwhile.

use crate::{
    Error, Result,
    app::{App, SharedApp},
    bus::Event,
    config::{self, Config},
    core::{notices, status},
    http,
};
use serde_json::Value;
use std::{net::TcpListener, time::Duration};
use tokio::{
    runtime::{Handle, Runtime},
    sync::{broadcast, oneshot},
    task::JoinHandle,
};

/// Lets the request that changed the settings finish, and takes several changes together.
const SETTLE: Duration = Duration::from_millis(300);
/// How often streams that clients open while the application stops are ended.
const HANG_UP: Duration = Duration::from_millis(200);
const RELOAD_NOTICE: &str = "server:reload";

/// Ctrl-C and SIGTERM, or closing the console on Windows.
pub struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    terminate: tokio::signal::windows::CtrlClose,
}

impl Signals {
    #[cfg(windows)]
    pub fn new() -> Result<Self> {
        use tokio::signal::windows::{ctrl_c, ctrl_close};
        Ok(Self { interrupt: ctrl_c()?, terminate: ctrl_close()? })
    }
    #[cfg(unix)]
    pub fn new() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self { interrupt: signal(SignalKind::interrupt())?, terminate: signal(SignalKind::terminate())? })
    }
    pub async fn wait(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

/// A runtime that can be dropped inside another one: what still runs in it is left to end by itself.
struct Owned(Option<Runtime>);

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// One application and the runtime that all of its tasks belong to.
struct Generation {
    runtime: Owned,
    tasks: Handle,
    app: SharedApp,
    events: broadcast::Receiver<Event>,
    /// Block settings it was built with.
    stored: Vec<(String, String)>,
}

impl Generation {
    async fn build(cfg: Config) -> Result<Self> {
        let runtime = Runtime::new()?;
        let tasks = runtime.handle().clone();
        let runtime = Owned(Some(runtime));
        let built = tasks.spawn_blocking(move || App::new(cfg)).await;
        let app = built.unwrap_or_else(|e| Err(Error::internal(format!("start-up failed: {e}"))))?;
        Ok(Self { runtime, tasks, events: app.bus.subscribe(), stored: app.cfg.stored.clone(), app })
    }

    /// Starts background work, then serves until `stop` fires. `ready` fires when requests are answered.
    fn serve(
        &self,
        listener: &TcpListener,
        ready: oneshot::Sender<()>,
        stop: oneshot::Receiver<()>,
    ) -> Result<JoinHandle<Result<()>>> {
        let (app, listener) = (self.app.clone(), listener.try_clone()?);
        Ok(self.tasks.spawn(async move {
            if status::record_address(&app)? {
                let app = app.clone();
                tokio::spawn(async move {
                    if let Err(e) = status::note_affected(&app).await {
                        tracing::error!("users of the old address are not listed: {e}");
                    }
                });
            }
            app.start().await;
            let listener = tokio::net::TcpListener::from_std(listener)?;
            let _ = ready.send(());
            http::serve(app, listener, async {
                let _ = stop.await;
            })
            .await
        }))
    }

    /// Waits until settings change and a new application could be built with them.
    async fn next(&mut self, configure: &impl Fn() -> Result<Config>) -> Self {
        loop {
            if !self.changed().await {
                match self.events.recv().await {
                    Ok(Event::Reload) => {}
                    Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
                    // After a lag the stored settings tell whether a reload was among the lost events.
                    _ => continue,
                }
            }
            tokio::time::sleep(SETTLE).await;
            while self.events.try_recv().is_ok() {}
            let built = match configure() {
                Ok(cfg) => Self::build(cfg).await,
                Err(e) => Err(e),
            };
            match built {
                Ok(next) => return next,
                Err(e) => {
                    tracing::error!("new settings are not used: {}", e.message);
                    let text =
                        "The new settings do not work, so crabwire still runs with the earlier ones. See the log.";
                    notices::raise(&self.app, RELOAD_NOTICE, text, Value::Null);
                    self.stored = config::stored_blocks(&self.app.store).unwrap_or_default();
                }
            }
        }
    }

    /// True when block settings were saved that this application does not have.
    async fn changed(&self) -> bool {
        config::stored_blocks(&self.app.store).is_ok_and(|now| now != self.stored)
    }

    /// Ends every task of the application.
    async fn shutdown(mut self) {
        if let Some(runtime) = self.runtime.0.take() {
            let ended = tokio::task::spawn_blocking(move || runtime.shutdown_timeout(Duration::from_secs(2)));
            let _ = ended.await;
        }
    }
}

/// Serves until `ended` resolves. `configure` loads the configuration, for the start and for every reload.
/// `started` is called once, when the first application answers requests.
pub async fn run(
    listener: TcpListener,
    configure: impl Fn() -> Result<Config>,
    started: impl FnOnce(&SharedApp),
    ended: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::pin!(ended);
    let mut started = Some(started);
    let mut current = Generation::build(configure()?).await?;
    loop {
        let (ready_tx, mut ready) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let mut server = current.serve(&listener, ready_tx, stopped)?;
        let mut running = false;
        let (next, result) = loop {
            tokio::select! {
                result = &mut ended => break (None, result),
                result = &mut server => {
                    let result = result.unwrap_or_else(|e| Err(Error::internal(format!("the server failed: {e}"))));
                    current.shutdown().await;
                    return result;
                }
                Ok(()) = &mut ready, if !running => {
                    running = true;
                    notices::clear(&current.app, RELOAD_NOTICE);
                    if let Some(started) = started.take() {
                        started(&current.app);
                    }
                }
                next = current.next(&configure), if running => break (Some(next), Ok(())),
            }
        };
        let _ = stop.send(());
        if running {
            loop {
                current.app.bus.emit(Event::Reload);
                if tokio::time::timeout(HANG_UP, &mut server).await.is_ok() {
                    break;
                }
            }
        }
        current.shutdown().await;
        match next {
            Some(next) => {
                tracing::info!("settings changed; running with the new ones");
                current = next;
            }
            None => return result,
        }
    }
}

#[cfg(test)]
mod tests;
