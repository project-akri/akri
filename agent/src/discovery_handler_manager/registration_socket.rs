use std::{convert::TryFrom, pin::Pin, sync::Arc};

use akri_discovery_utils::discovery::v0::{
    DiscoverRequest, DiscoverResponse, Empty, RegisterDiscoveryHandlerRequest,
    discovery_handler_client::DiscoveryHandlerClient,
    register_discovery_handler_request::EndpointType, registration_server::Registration,
};
use akri_shared::uds::unix_stream;
use async_trait::async_trait;
use futures::{Stream, StreamExt, TryFutureExt};
use tokio::{select, sync::watch};
use tokio_stream::StreamExt as _;
use tonic::{Request, Response, Status, transport::Channel};

use crate::util::stopper::Stopper;

use super::{
    DiscoveryError,
    discovery_handler_registry::{
        DiscoveredDevice, DiscoveryHandlerEndpoint, DiscoveryHandlerRegistry,
    },
};

/// A Discovery Handler that just registered may not be accepting connections yet, so a failed connection
/// is retried before the Discovery Handler is considered offline.
const CONNECT_RETRIES: u32 = 3;
const CONNECT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

struct NetworkEndpoint {
    name: String,
    endpoint: String,
    endpoint_type: EndpointType,
    stopped: Stopper,
    shared: bool,
    node_name: String,
}

impl NetworkEndpoint {
    fn new(req: RegisterDiscoveryHandlerRequest, node_name: String) -> Self {
        NetworkEndpoint {
            name: req.name,
            endpoint: req.endpoint,
            stopped: Stopper::new(),
            shared: req.shared,
            endpoint_type: EndpointType::try_from(req.endpoint_type).unwrap(),
            node_name,
        }
    }

    async fn get_client(&self) -> Result<DiscoveryHandlerClient<Channel>, tonic::transport::Error> {
        match self.endpoint_type {
            EndpointType::Uds => {
                let socket = self.endpoint.clone();
                Ok(DiscoveryHandlerClient::new(
                    tonic::transport::Endpoint::try_from("http://[::1]:50051")
                        .unwrap()
                        .connect_with_connector(tower::service_fn(
                            move |_: tonic::transport::Uri| {
                                let socket = socket.clone();
                                async move {
                                    tokio::net::UnixStream::connect(socket)
                                        .await
                                        .map(hyper_util::rt::TokioIo::new)
                                }
                            },
                        ))
                        .await?,
                ))
            }
            EndpointType::Network => DiscoveryHandlerClient::connect(self.endpoint.clone()).await,
        }
    }

    /// Same as `get_client`, but retries a failed connection up to `CONNECT_RETRIES` times, waiting
    /// `CONNECT_RETRY_DELAY` between attempts, unless the endpoint gets stopped in the meantime.
    async fn get_client_with_retry(
        &self,
    ) -> Result<DiscoveryHandlerClient<Channel>, tonic::transport::Error> {
        let mut attempt = 0;
        loop {
            match self.get_client().await {
                Err(e) if attempt < CONNECT_RETRIES && !self.stopped.is_stopped() => {
                    attempt += 1;
                    warn!(
                        "NetworkEndpoint::query - failed to connect to {} discovery handler (attempt {}/{}), retrying in {:?}: {}",
                        self.name, attempt, CONNECT_RETRIES, CONNECT_RETRY_DELAY, e
                    );
                    tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                }
                result => return result,
            }
        }
    }

    async fn handle_stream(
        stopper: Stopper,
        uid: String,
        node_name: String,
        shared: bool,
        sender: watch::Sender<Vec<Arc<DiscoveredDevice>>>,
        mut stream: Pin<Box<dyn Stream<Item = Result<DiscoverResponse, tonic::Status>> + Send>>,
    ) {
        loop {
            let msg = select! {
                // This means all queries for this endpoint must end.
                _ = stopper.stopped() => return,
                // This means all receiver dropped (i.e no one cares about this query anymore)
                _ = sender.closed() => return,
                msg = stream.try_next() => match msg {
                    Ok(Some(msg)) => msg,
                    Ok(None) => {
                        error!("Discovery Handler {uid} closed the stream unexpectedly");
                        return
                    },
                    Err(e) => {
                        error!("Received error on gRPC stream for {uid}: {e}");
                        return
                    },
                },
            };
            trace!("Received new message from discovery handler: {msg:?}");
            let devices = msg
                .devices
                .into_iter()
                .map(|d| {
                    Arc::new(match shared {
                        true => DiscoveredDevice::SharedDevice(d),
                        false => DiscoveredDevice::LocalDevice(d, node_name.clone()),
                    })
                })
                .collect();
            sender.send_replace(devices);
        }
    }
}

#[async_trait]
impl DiscoveryHandlerEndpoint for NetworkEndpoint {
    async fn query(
        &self,
        sender: watch::Sender<Vec<Arc<DiscoveredDevice>>>,
        query_body: DiscoverRequest,
    ) -> Result<(), DiscoveryError> {
        if self.stopped.is_stopped() {
            return Err(DiscoveryError::UnavailableDiscoveryHandler(self.get_uid()));
        }
        let stream = match self.get_client_with_retry().await {
            Ok(mut discovery_handler_client) => {
                trace!(
                    "NetworkEndpoint::query - connecting to external {} discovery handler over network",
                    self.name
                );
                match discovery_handler_client.discover(query_body).await {
                    Ok(device_update_receiver) => device_update_receiver.into_inner(),
                    Err(e) => {
                        match e.code() {
                            tonic::Code::InvalidArgument => {
                                warn!(
                                    "NetworkEndpoint::query - invalid arguments provided to DiscoveryHandler"
                                );
                                return Err(DiscoveryError::InvalidDiscoveryDetails);
                            }
                            _ => {
                                error!(
                                    "NetworkEndpoint::query - could not connect to DiscoveryHandler at endpoint {} with error {}",
                                    self.get_uid(),
                                    e
                                );
                                // We do not consider the DH as unavailable here, as this can be a temporary error
                                return Err(DiscoveryError::UnavailableDiscoveryHandler(
                                    self.get_uid(),
                                ));
                            }
                        }
                    }
                }
            }
            Err(e) => {
                error!(
                    "NetworkEndpoint::query - failed to connect to {} discovery handler over network with error {}",
                    self.name, e
                );
                // We failed to connect to Discovery Handler, consider it offline now
                self.stopped.stop();
                return Err(DiscoveryError::UnavailableDiscoveryHandler(self.get_uid()));
            }
        };
        tokio::spawn(Self::handle_stream(
            self.stopped.to_owned(),
            self.get_uid(),
            self.node_name.to_owned(),
            self.shared.to_owned(),
            sender,
            stream.boxed(),
        ));
        Ok(())
    }

    fn get_name(&self) -> String {
        self.name.to_owned()
    }
    fn get_uid(&self) -> String {
        format!("{}@{}", self.name, self.endpoint)
    }

    async fn closed(&self) {
        self.stopped.stopped().await
    }
    fn is_closed(&self) -> bool {
        self.stopped.is_stopped()
    }
}

struct RegistrationEndpoint {
    inner: Arc<dyn DiscoveryHandlerRegistry>,
    node_name: String,
}
#[async_trait]
impl Registration for RegistrationEndpoint {
    async fn register_discovery_handler(
        &self,
        request: Request<RegisterDiscoveryHandlerRequest>,
    ) -> Result<Response<Empty>, Status> {
        let req = request.into_inner();
        self.inner
            .register_endpoint(Arc::new(NetworkEndpoint::new(req, self.node_name.clone())))
            .await;
        Ok(Response::new(Empty {}))
    }
}

pub async fn run_registration_server(
    dh_registry: Arc<dyn DiscoveryHandlerRegistry>,
    socket_path: &str,
    node_name: String,
) -> Result<(), Box<dyn std::error::Error>> {
    info!("internal_run_registration_server - entered");
    trace!(
        "internal_run_registration_server - registration server listening on socket {socket_path}"
    );

    #[cfg(any(test, feature = "agent-full"))]
    super::embedded_handler::register_handlers(dh_registry.as_ref(), node_name.clone()).await;
    // Delete socket in case previously created/used
    std::fs::remove_file(socket_path).unwrap_or(());
    let incoming = {
        let uds =
            tokio::net::UnixListener::bind(socket_path).expect("Failed to bind to socket path");

        async_stream::stream! {
            loop {
                let item = uds.accept().map_ok(|(st, _)| unix_stream::UnixStream::new(st)).await;
                yield item;
            }
        }
    };
    tonic::transport::Server::builder()
        .add_service(
            akri_discovery_utils::discovery::v0::registration_server::RegistrationServer::new(
                RegistrationEndpoint {
                    inner: dh_registry,
                    node_name,
                },
            ),
        )
        .serve_with_incoming(incoming)
        .await?;
    trace!(
        "internal_run_registration_server - gracefully shutdown ... deleting socket {socket_path}"
    );
    std::fs::remove_file(socket_path).unwrap_or(());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use akri_discovery_utils::discovery::{
        mock_discovery_handler::{
            get_mock_discovery_handler_dir_and_endpoint, run_mock_discovery_handler,
        },
        v0::Device,
    };
    use tokio::sync::mpsc;

    use super::*;

    #[tokio::test]
    async fn test_handle_stream_local() {
        let stopper = Stopper::new();
        let uid = "foo".to_owned();
        let node_name = "node-a".to_owned();
        let shared = false;
        let (sender, mut receiver) = watch::channel(Default::default());
        let (st_sender, st_rec) = mpsc::channel(1);
        let stream = tokio_stream::wrappers::ReceiverStream::new(st_rec);

        let task = tokio::spawn(NetworkEndpoint::handle_stream(
            stopper,
            uid,
            node_name.clone(),
            shared,
            sender,
            stream.boxed(),
        ));
        assert!(
            st_sender
                .send(Ok(DiscoverResponse {
                    devices: vec![Device {
                        id: "bar".to_string(),
                        ..Default::default()
                    }]
                }))
                .await
                .is_ok()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(500), receiver.changed())
                .await
                .is_ok()
        );
        let val = receiver.borrow_and_update().clone();
        assert_eq!(
            val,
            vec![Arc::new(DiscoveredDevice::LocalDevice(
                Device {
                    id: "bar".to_string(),
                    ..Default::default()
                },
                node_name.to_owned()
            ))]
        );

        drop(receiver);
        assert!(
            tokio::time::timeout(Duration::from_millis(500), task)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_handle_stream_shared() {
        let stopper = Stopper::new();
        let uid = "foo".to_owned();
        let node_name = "node-a".to_owned();
        let shared = true;
        let (sender, mut receiver) = watch::channel(Default::default());
        let (st_sender, st_rec) = mpsc::channel(1);
        let stream = tokio_stream::wrappers::ReceiverStream::new(st_rec);

        let task = tokio::spawn(NetworkEndpoint::handle_stream(
            stopper.clone(),
            uid,
            node_name.clone(),
            shared,
            sender,
            stream.boxed(),
        ));
        assert!(
            st_sender
                .send(Ok(DiscoverResponse {
                    devices: vec![Device {
                        id: "bar".to_string(),
                        ..Default::default()
                    }]
                }))
                .await
                .is_ok()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(500), receiver.changed())
                .await
                .is_ok()
        );
        let val = receiver.borrow_and_update().clone();
        assert_eq!(
            val,
            vec![Arc::new(DiscoveredDevice::SharedDevice(Device {
                id: "bar".to_string(),
                ..Default::default()
            }))]
        );

        stopper.stop();
        assert!(
            tokio::time::timeout(Duration::from_millis(500), task)
                .await
                .is_ok()
        );
    }

    fn uds_endpoint(socket: &str) -> NetworkEndpoint {
        NetworkEndpoint::new(
            RegisterDiscoveryHandlerRequest {
                name: "mock".to_string(),
                endpoint: socket.to_string(),
                endpoint_type: EndpointType::Uds as i32,
                shared: false,
            },
            "node-a".to_string(),
        )
    }

    #[tokio::test]
    async fn test_get_client_with_retry_waits_for_discovery_handler() {
        let (dh_dir, dh_socket) = get_mock_discovery_handler_dir_and_endpoint("mock.sock");
        let endpoint = uds_endpoint(&dh_socket);
        // The Discovery Handler only starts listening once the first connection attempt has failed
        let _discovery_handler = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            // The server task keeps running once its handle is dropped
            let _server = run_mock_discovery_handler(&dh_dir, &dh_socket, false, Vec::new()).await;
        });

        let client = tokio::time::timeout(Duration::from_secs(5), endpoint.get_client_with_retry())
            .await
            .expect("timed out waiting for the connection");

        assert!(client.is_ok());
        assert!(!endpoint.is_closed());
    }

    #[tokio::test]
    async fn test_get_client_with_retry_does_not_retry_when_stopped() {
        let (_dir, socket) = get_mock_discovery_handler_dir_and_endpoint("missing.sock");
        let endpoint = uds_endpoint(&socket);
        endpoint.stopped.stop();

        let start = tokio::time::Instant::now();
        assert!(endpoint.get_client_with_retry().await.is_err());

        // A retry would have waited CONNECT_RETRY_DELAY first
        assert!(start.elapsed() < CONNECT_RETRY_DELAY);
    }
}
