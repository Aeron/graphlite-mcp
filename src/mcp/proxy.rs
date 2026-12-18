use std::{io, os::unix::net::UnixStream as StdUnixStream, sync::Arc, thread, time::Duration};

use anyhow::anyhow;
use rmcp::{
    ErrorData as McpError, Peer, RoleClient, RoleServer, ServerHandler, ServiceError, ServiceExt,
    model::*,
    service::{NotificationContext, QuitReason, RequestContext},
};
use tokio::{
    net::UnixStream,
    sync::{Notify, OnceCell},
};

use super::server::server_info;
use crate::{
    config::Config,
    worker::{CONNECT_TIMEOUT, ProjectSpec, Remote},
};

/// Serves one editor client while delegating graph work to the elected worker.
pub struct ProxyServer {
    config: Config,
    upstream: OnceCell<Arc<Remote>>,
    ready: Notify,
    shutdown: Arc<Notify>,
}

impl ProxyServer {
    /// Creates one stdio proxy session.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            upstream: OnceCell::new(),
            ready: Notify::new(),
            shutdown: Arc::new(Notify::new()),
        }
    }

    /// Drives the MCP proxy to completion over stdio.
    pub async fn run(self) -> anyhow::Result<()> {
        let shutdown = Arc::clone(&self.shutdown);
        let service = self.serve((stdin_reader()?, tokio::io::stdout())).await?;
        tracing::info!("graphlite serving MCP requests");

        tokio::select! {
            result = service.waiting() => {
                match &result {
                    Ok(QuitReason::Closed | QuitReason::Cancelled) => {
                        tracing::debug!(reason = ?result, "server stopped");
                    }
                    Ok(QuitReason::JoinError(error)) => {
                        tracing::warn!(%error, "server send task failed");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!(%error, "server loop panicked");
                    }
                }
                shutdown_result(result)
            }
            _ = shutdown.notified() => Err(anyhow!("exiting: initialization failed (see logs)"))
        }
    }

    async fn upstream(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<&Arc<Remote>, McpError> {
        // Only the legacy initialize handshake sets peer info and can supply roots
        if context.peer.peer_info().is_none() {
            return self
                .upstream
                .get_or_try_init(|| self.connect(&[]))
                .await
                .map_err(internal_error);
        }

        // Allowing 10s for roots, 10s for connection retries, and one final attempt
        const READY_TIMEOUT: Duration = Duration::from_secs(25);
        tokio::time::timeout(READY_TIMEOUT, async {
            loop {
                let notified = self.ready.notified();
                if let Some(upstream) = self.upstream.get() {
                    return upstream;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| worker_unavailable(READY_TIMEOUT))
    }

    async fn worker_peer(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<Peer<RoleClient>, McpError> {
        let acquire = async {
            self.upstream(context)
                .await?
                .peer()
                .await
                .map_err(internal_error)
        };
        let peer = context
            .ct
            .run_until_cancelled(async {
                if context.peer.peer_info().is_none() {
                    // Counting time spent waiting for another request to initialize the worker
                    tokio::time::timeout(CONNECT_TIMEOUT, acquire)
                        .await
                        .map_err(|_| worker_unavailable(CONNECT_TIMEOUT))?
                } else {
                    acquire.await
                }
            })
            .await;
        match peer {
            Some(peer) if !context.ct.is_cancelled() => peer,
            _ => Err(cancelled_error()),
        }
    }

    async fn connect(&self, root_uris: &[String]) -> anyhow::Result<Arc<Remote>> {
        let project_path = self.config.resolve_project_path(root_uris)?;
        let db_dir = self.config.prepare_db_dir()?;
        Remote::connect(db_dir, ProjectSpec::new(&self.config, project_path)).await
    }
}

impl ServerHandler for ProxyServer {
    fn get_info(&self) -> ServerConfig {
        server_info()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let peer = self.worker_peer(&context).await?;
        wait_for_worker(&context, peer.list_tools(request)).await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let peer = self.worker_peer(&context).await?;
        wait_for_worker(&context, peer.call_tool(request))
            .await
            .map(CallToolResponse::Complete)
    }

    #[allow(deprecated)]
    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let Some(info) = context
            .peer
            .peer_info()
            .filter(|info| info.protocol_version.has_initialize())
        else {
            return;
        };

        let result = self
            .upstream
            .get_or_try_init(|| async {
                const LIST_ROOTS_TIMEOUT: Duration = Duration::from_secs(10);
                let root_uris = if self.config.explicit_project_path().is_none()
                    && info.capabilities.roots.is_some()
                {
                    match tokio::time::timeout(LIST_ROOTS_TIMEOUT, context.peer.list_roots()).await
                    {
                        Ok(Ok(result)) => result.roots.into_iter().map(|root| root.uri).collect(),
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "list_roots failed; falling back to CWD");
                            vec![]
                        }
                        Err(_) => {
                            tracing::warn!("list_roots timed out; falling back to CWD");
                            vec![]
                        }
                    }
                } else {
                    vec![]
                };
                self.connect(&root_uris).await
            })
            .await;

        match result {
            Ok(_) => self.ready.notify_waiters(),
            Err(error) => {
                self.fail_initialization(&context, format!("{error:#}"))
                    .await
            }
        }
    }
}

impl ProxyServer {
    #[allow(deprecated)]
    async fn fail_initialization(&self, context: &NotificationContext<RoleServer>, error: String) {
        tracing::error!(%error, "fatal initialization error");
        let _ = context
            .peer
            .notify_logging_message(LoggingMessageNotificationParam::new(
                LoggingLevel::Error,
                serde_json::json!(error),
            ))
            .await;
        self.ready.notify_waiters();
        self.shutdown.notify_one();
    }
}

fn stdin_reader() -> io::Result<UnixStream> {
    let (read, mut write) = StdUnixStream::pair()?;
    read.set_nonblocking(true)?;
    let read = UnixStream::from_std(read)?;

    // Keeping blocked stdin off Tokio so runtime shutdown can release the worker
    thread::Builder::new()
        .name("graphlite-stdin".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut write);
        })?;
    Ok(read)
}

fn shutdown_result(result: Result<QuitReason, tokio::task::JoinError>) -> anyhow::Result<()> {
    match result {
        Ok(QuitReason::JoinError(error)) | Err(error) => Err(error.into()),
        Ok(_) => Ok(()),
    }
}

async fn wait_for_worker<T>(
    context: &RequestContext<RoleServer>,
    request: impl Future<Output = Result<T, ServiceError>>,
) -> Result<T, McpError> {
    // Dropping the SDK request sends cancellation; the worker may already have committed
    context
        .ct
        .run_until_cancelled(request)
        .await
        .ok_or_else(cancelled_error)?
        .map_err(forward_error)
}

fn worker_unavailable(timeout: Duration) -> McpError {
    McpError::internal_error(format!("shared worker unavailable after {timeout:?}"), None)
}

fn cancelled_error() -> McpError {
    McpError::internal_error("request cancelled".to_owned(), None)
}

fn internal_error(error: anyhow::Error) -> McpError {
    McpError::internal_error(format!("{error:#}"), None)
}

fn forward_error(error: ServiceError) -> McpError {
    match error {
        ServiceError::McpError(error) => error,
        other => McpError::internal_error(other.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use std::{future::poll_fn, pin::pin, task::Poll};

    use rmcp::transport::{IntoTransport, Transport};
    use tokio::io::{self, AsyncWrite, AsyncWriteExt};

    use super::*;

    struct DelayedWorker {
        started: Arc<Notify>,
        cancelled: Arc<Notify>,
    }

    impl DelayedWorker {
        async fn delay(&self, context: RequestContext<RoleServer>) {
            self.started.notify_one();
            context.ct.cancelled().await;
            self.cancelled.notify_one();
        }
    }

    impl ServerHandler for DelayedWorker {
        fn get_info(&self) -> ServerConfig {
            server_info()
        }

        async fn list_tools(
            &self,
            _: Option<PaginatedRequestParams>,
            context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, McpError> {
            self.delay(context).await;
            Ok(ListToolsResult::default())
        }

        async fn call_tool(
            &self,
            _: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, McpError> {
            self.delay(context).await;
            Ok(CallToolResponse::Complete(CallToolResult::success(vec![])))
        }
    }

    #[tokio::test]
    async fn cancellation_stops_waiting_and_notifies_the_worker() {
        let started = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let handler = DelayedWorker {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        };
        let (upstream, downstream) = io::duplex(4096);
        let (worker, client) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(handler.serve(upstream), ().serve(downstream))
        })
        .await
        .unwrap();
        let worker = worker.unwrap();
        let client = client.unwrap();
        for list in [true, false] {
            let context = RequestContext::new(RequestId::Number(1), worker.peer().clone());
            let request = async {
                if list {
                    client.peer().list_tools(None).await.map(drop)
                } else {
                    client
                        .peer()
                        .call_tool(CallToolRequestParams::new("graph_stats"))
                        .await
                        .map(drop)
                }
            };
            tokio::time::timeout(Duration::from_secs(2), async {
                let (result, ()) = tokio::join!(wait_for_worker(&context, request), async {
                    started.notified().await;
                    context.ct.cancel();
                });
                assert_eq!(result.unwrap_err().message, "request cancelled");
                cancelled.notified().await;
            })
            .await
            .expect("cancelled request did not finish");
        }
    }

    #[tokio::test]
    async fn split_frames_survive_cancelled_receive() {
        const PREFIX: &[u8] = br#"{"jsonrpc":"2.0","method":"ping","id": "#;

        let (reader, mut writer) = io::duplex(128);
        writer.write_all(PREFIX).await.unwrap();
        verify_split_frame((reader, io::sink()).into_transport(), writer).await;

        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(PREFIX).await.unwrap();
        socket.readable().await.unwrap();
        verify_split_frame(socket.into_transport(), peer).await;
    }

    async fn verify_split_frame(
        mut transport: impl Transport<RoleServer>,
        mut writer: impl AsyncWrite + Unpin,
    ) {
        // Dropping the pending receive after it reads the prefix without the newline
        {
            let mut receive = pin!(transport.receive());
            poll_fn(|cx| {
                assert!(receive.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        writer.write_all(b"42}\n").await.unwrap();
        writer.shutdown().await.unwrap();
        let frame = transport.receive().await.expect("split request was lost");
        assert_eq!(serde_json::to_value(frame).unwrap()["id"], 42);
        assert!(transport.receive().await.is_none());
    }

    #[tokio::test]
    async fn shutdown_propagates_task_failure() {
        assert!(shutdown_result(Ok(QuitReason::Closed)).is_ok());
        assert!(shutdown_result(Ok(QuitReason::Cancelled)).is_ok());
        let error = tokio::spawn(async { panic!("send task failed") })
            .await
            .unwrap_err();
        assert!(shutdown_result(Ok(QuitReason::JoinError(error))).is_err());
        let error = tokio::spawn(async { panic!("server loop failed") })
            .await
            .unwrap_err();
        assert!(shutdown_result(Err(error)).is_err());
    }
}
