use std::sync::Arc;

use tokio::sync::Mutex;
use tokio_postgres::Client;

use crate::{
    ControlAuthenticator, ObjectReader, Telemetry, WebApp,
    repository_event_wakeup::{RepositoryEventDependencies, RepositoryEventWakeups},
};

/// Independent `PostgreSQL` clients for reads and serialized publications.
#[derive(Clone)]
pub struct ServerDatabases {
    pub(crate) reads: Arc<Client>,
    pub(crate) publications: Arc<Mutex<Client>>,
}

impl ServerDatabases {
    /// Creates the server's read and publication database roles.
    #[must_use]
    pub fn new(reads: Arc<Client>, publications: Client) -> Self {
        Self {
            reads,
            publications: Arc::new(Mutex::new(publications)),
        }
    }
}

/// Runtime dependencies shared by Forge's HTTP and control-plane handlers.
pub struct ServerDependencies<S> {
    pub(crate) telemetry: Telemetry,
    pub(crate) databases: ServerDatabases,
    pub(crate) authority: Arc<S>,
    pub(crate) object_reader: Arc<ObjectReader>,
    pub(crate) control_authenticator: ControlAuthenticator,
    pub(crate) history_cursor_key: [u8; 32],
    pub(crate) repository_events: RepositoryEventDependencies,
    pub(crate) web_app: Option<WebApp>,
}

impl<S> Clone for ServerDependencies<S> {
    fn clone(&self) -> Self {
        Self {
            telemetry: self.telemetry.clone(),
            databases: self.databases.clone(),
            authority: Arc::clone(&self.authority),
            object_reader: Arc::clone(&self.object_reader),
            control_authenticator: self.control_authenticator.clone(),
            history_cursor_key: self.history_cursor_key,
            repository_events: self.repository_events.clone(),
            web_app: self.web_app.clone(),
        }
    }
}

impl<S> ServerDependencies<S> {
    /// Groups the initialized dependencies used by one Forge server instance.
    #[must_use]
    pub fn new(
        telemetry: Telemetry,
        databases: ServerDatabases,
        authority: Arc<S>,
        object_reader: Arc<ObjectReader>,
        control_authenticator: ControlAuthenticator,
        history_cursor_key: [u8; 32],
    ) -> Self {
        let event_wakeups = RepositoryEventWakeups::spawn(Arc::clone(&databases.reads));
        let repository_events = RepositoryEventDependencies::new(history_cursor_key, event_wakeups);
        Self {
            telemetry,
            databases,
            authority,
            object_reader,
            control_authenticator,
            history_cursor_key,
            repository_events,
            web_app: None,
        }
    }

    /// Enables the same-origin browser app for this server.
    #[must_use]
    pub fn with_web_app(mut self, web_app: WebApp) -> Self {
        self.web_app = Some(web_app);
        self
    }
}
