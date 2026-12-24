//! Running the server until it is asked to stop.

use std::future::{Future, IntoFuture};
use std::net::TcpListener;
use std::pin::pin;
use std::time::Duration;

use anyhow::Result;

use crate::{App, router};

/// How long open requests may still take after a stop. `docker stop` kills after 10 seconds, and by
/// then the running jobs should be done and saved.
const DRAIN: Duration = Duration::from_secs(5);

/// Answers requests and runs jobs until `stop` resolves. Then no new job starts, open requests get
/// 5 seconds, and it returns when the running jobs are finished.
pub fn serve(app: &App, listener: TcpListener, stop: impl Future<Output = ()>) -> Result<()> {
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let workers = app.jobs.start(app);
    let served = runtime.block_on(async {
        let (drain, draining) = tokio::sync::oneshot::channel::<()>();
        let served = async {
            let listener = tokio::net::TcpListener::from_std(listener)?;
            let server = axum::serve(listener, router(app.clone()))
                .with_graceful_shutdown(async {
                    let _ = draining.await;
                })
                .into_future();
            let mut server = pin!(server);
            tokio::select! {
                served = &mut server => return served,
                () = stop => {}
            }
            tracing::info!("stopping");
            workers.ask_to_stop();
            let _ = drain.send(());
            match tokio::time::timeout(DRAIN, server).await {
                Ok(served) => served,
                Err(_) => {
                    tracing::warn!("some requests took too long and were dropped");
                    Ok(())
                }
            }
        }
        .await;
        // Not on this thread, so that a second signal is still heard.
        let _ = tokio::task::spawn_blocking(move || workers.stop()).await;
        served
    });
    // Without a limit, a request that waits for something slow would keep the process here.
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(served?)
}
