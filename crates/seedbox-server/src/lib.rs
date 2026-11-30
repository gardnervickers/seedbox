//! Server-owned simulation lifecycle and observation.
//!
//! Libraries receive explicit runtime inputs. Environment discovery and daemon
//! process startup belong to the executable, not this crate.

#[cfg(unix)]
mod capacity;
#[cfg(unix)]
pub mod catalogue;
#[cfg(unix)]
#[cfg(unix)]
mod controls;
#[cfg(unix)]
pub mod execution;
#[cfg(unix)]
mod fault_catalogue;
#[cfg(unix)]
mod fault_preview;
#[cfg(unix)]
pub mod http;
#[cfg(unix)]
pub mod manager;
#[cfg(unix)]
mod observations;
#[cfg(unix)]
mod preparation_budget;
pub mod stream;
#[cfg(unix)]
mod timing;
pub mod verdict;
#[cfg(unix)]
mod worker;
#[cfg(unix)]
mod world;

/// Run HTTP and owned execution together. The executable supplies a socket in
/// its private state directory and handles signals through `shutdown`.
#[cfg(unix)]
pub async fn serve(
    listener: tokio::net::UnixListener,
    manager: std::sync::Arc<manager::Manager>,
    execution: std::sync::Arc<execution::ExecutionService>,
    capacity: std::num::NonZeroUsize,
    shutdown: seedbox_application::execution::CancellationToken,
) -> Result<(), execution::Error> {
    let (sender, receiver) = tokio::sync::mpsc::channel(128);
    let queued = manager.read(|catalogue| {
        Ok(catalogue
            .list()
            .filter(|s| s.status.phase == seedbox_api::Phase::Queued)
            .map(|s| s.metadata.id.clone())
            .collect::<Vec<_>>())
    })?;
    let replay_sender = sender.clone();
    let recovery = tokio::spawn(async move {
        for id in queued {
            if replay_sender.send(id).await.is_err() {
                break;
            }
        }
    });
    let seeds = run_seeds(manager.clone(), sender.clone(), shutdown.clone());
    let controls = controls::run(manager.clone(), shutdown.clone());
    let router = http::router(
        http::ApiState::new(manager, sender)
            .with_execution(execution.clone())
            .with_shutdown(shutdown.clone()),
    );
    let http_shutdown = shutdown.clone();
    let http_finished = shutdown.clone();
    let http = async move {
        use axum::serve::ListenerExt;
        let result = axum::serve(listener.tap_io(widen_buffers), router)
            .with_graceful_shutdown(async move {
                while !http_shutdown.is_cancelled() {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            })
            .await;
        http_finished.cancel();
        result
    };
    let (http, execution, controls, seeds) = tokio::join!(
        http,
        execution.run(receiver, capacity, shutdown),
        controls,
        seeds
    );
    recovery.await?;
    execution?;
    controls?;
    seeds?;
    http?;
    Ok(())
}

/// macOS gives a Unix stream socket 8 KiB buffers, and a sender has at most
/// its send buffer in flight: a 14 GB checkpoint file would cross in 1.7
/// million reads. Raise both buffers on each connection; a host limit below
/// this size keeps that limit.
#[cfg(unix)]
fn widen_buffers(stream: &mut tokio::net::UnixStream) {
    use std::os::fd::AsRawFd;
    const SIZE: libc::c_int = 4 * 1024 * 1024;
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: an open socket, and an option value of the size given. A
        // refusal leaves the default buffer, which only costs speed.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                std::ptr::from_ref(&SIZE).cast(),
                std::mem::size_of_val(&SIZE) as libc::socklen_t,
            );
        }
    }
}

#[cfg(unix)]
async fn run_seeds(
    manager: std::sync::Arc<manager::Manager>,
    sender: tokio::sync::mpsc::Sender<seedbox_api::SimulationId>,
    shutdown: seedbox_application::execution::CancellationToken,
) -> Result<(), execution::Error> {
    while !shutdown.is_cancelled() {
        if let Ok(permit) = sender.clone().try_reserve_owned() {
            let manager = manager.clone();
            let result = tokio::task::spawn_blocking(move || {
                if let Some(id) = manager.advance_seeds()? {
                    permit.send(id);
                }
                Ok::<_, catalogue::Error>(())
            })
            .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    shutdown.cancel();
                    return Err(error.into());
                }
                Err(error) => {
                    shutdown.cancel();
                    return Err(error.into());
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Ok(())
}

mod timeline;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
