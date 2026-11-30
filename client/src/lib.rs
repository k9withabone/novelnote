//! `novelnote_client` provides [`Client`] for communicating with the HTTP API of NovelNote, a
//! self-hosted book tracker.

pub mod auth;
pub mod user;

use std::{
    fmt::{self, Display, Formatter},
    sync::Arc,
};

use arc_swap::ArcSwap;
use futures_util::{Stream, TryStreamExt};
use mime::Mime;
use novelnote_core::User;
pub use reqwest::{self, Url};
use reqwest::{
    RequestBuilder, Response, StatusCode,
    header::{ACCEPT, CONTENT_TYPE, HeaderValue},
};
use rkyv::{
    Archive, Deserialize, Serialize,
    api::high::{HighDeserializer, HighSerializer, HighValidator, to_bytes_in},
    bytecheck::CheckBytes,
    rancor,
    ser::allocator::ArenaHandle,
    util::AlignedVec,
};
use thiserror::Error;

pub use crate::auth::Auth;
use crate::user::GetUserError;

/// Media type for [`rkyv`] values.
const RKYV: HeaderValue = HeaderValue::from_static("application/rkyv");

/// NovelNote HTTP API client.
///
/// Cheap to clone as [`Arc`]s are used internally.
#[derive(Debug, Clone)]
pub struct Client {
    /// Internal [`reqwest`] client.
    client: reqwest::Client,

    /// Base URL of the NovelNote server to communicate with.
    base_url: Arc<Url>,
}

impl Client {
    /// Construct a [`Client`] from an existing [`reqwest::Client`].
    ///
    /// `base_url` should be the location of the NovelNote server, e.g.
    /// `https://novelnote.example.com`.
    #[must_use]
    pub fn new(client: reqwest::Client, base_url: Url) -> Self {
        Self {
            client,
            base_url: Arc::new(base_url),
        }
    }

    /// Check if the server is healthy and responding.
    ///
    /// Sends a `GET` request to `/api/health-check`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent or the server responds with an error or
    /// unexpected response.
    pub async fn health_check(&self) -> Result<(), HealthCheckError> {
        let response = self.get("api/health-check").await?;

        match response.status() {
            StatusCode::OK => Ok(()),
            StatusCode::INTERNAL_SERVER_ERROR => Err(HealthCheckError::InternalServerError),
            _ => Err(UnexpectedError::new(response).await.into()),
        }
    }

    /// `/api/auth` routes.
    #[must_use]
    pub const fn auth(&self) -> Auth<'_> {
        Auth { client: self }
    }

    /// Send a `GET` request to the `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent.
    ///
    /// # Panics
    ///
    /// Panics if the `path` is not a valid URL when joined with the `base_url`.
    async fn get(&self, path: &str) -> Result<Response, reqwest::Error> {
        self.get_request(path).send().await
    }

    /// Construct a `GET` request to the `path`.
    ///
    /// # Panics
    ///
    /// Panics if the `path` is not a valid URL when joined with the `base_url`.
    fn get_request(&self, path: &str) -> RequestBuilder {
        self.client.get(self.url(path)).accept_rkyv()
    }

    /// Construct a `POST` request without a body to the `path`.
    ///
    /// # Panics
    ///
    /// Panics if the `path` is not a valid URL when joined with the `base_url`.
    fn post_request(&self, path: &str) -> RequestBuilder {
        self.client.post(self.url(path)).accept_rkyv()
    }

    /// Send a `POST` request with a body to the `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the body fails to serialize or the request cannot be sent.
    ///
    /// # Panics
    ///
    /// Panics if the `path` is not a valid URL when joined with the `base_url`.
    async fn post_body<T>(&self, path: &str, body: &T) -> Result<Response, PostError>
    where
        T: for<'a> Serialize<HighSerializer<Vec<u8>, ArenaHandle<'a>, rancor::BoxedError>> + Sync,
    {
        let bytes = to_bytes_in(body, Vec::new())
            .map_err(|error| PostError::Serialize(error.to_string()))?;

        self.client
            .post(self.url(path))
            .accept_rkyv()
            .header(CONTENT_TYPE, RKYV)
            .body(bytes)
            .send()
            .await
            .map_err(Into::into)
    }

    /// Create a [`Url`] by joining the `path` to the `base_url` of the server.
    ///
    /// # Panics
    ///
    /// Panics if the `path` is not a valid URL when joined with the `base_url`.
    fn url(&self, path: &str) -> Url {
        self.base_url.join(path).expect("valid URL")
    }
}

/// NovelNote HTTP API client for routes that require authentication.
///
/// Cheap to clone as [`Arc`]s are used internally.
#[derive(Debug, Clone)]
pub struct AuthenticatedClient {
    /// Inner client.
    client: Client,

    /// Authentication token this client authenticates itself with, if not using cookies.
    token: Option<Arc<str>>,

    /// User authenticated as.
    user: Arc<ArcSwap<User>>,
}

impl AuthenticatedClient {
    /// Create a new [`AuthenticatedClient`], determining if the [`Client`] is authenticated by
    /// getting the authenticated [`User`].
    ///
    /// If a `token` is not provided, an `HttpOnly` cookie set by the server is required for
    /// authentication. If the [`reqwest::Client`] the [`Client`] was created with does not have a
    /// cookie store enabled (or provided by a browser), this method will fail.
    ///
    /// # Errors
    ///
    /// Returns an error if the request to get the authenticated [`User`] cannot be sent, the
    /// response body cannot be deserialized, the client is not authenticated, or the server
    /// returned an unexpected response.
    pub async fn new(client: Client, token: Option<&str>) -> Result<Self, GetUserError> {
        let user = user::get(&client, token).await?;
        Ok(Self::from_user(client, token, user))
    }

    /// Assume the [`Client`] is authenticated, and create a new [`AuthenticatedClient`] from an
    /// existing [`User`] value.
    fn from_user(client: Client, token: Option<&str>, user: User) -> Self {
        Self {
            client,
            token: token.map(Arc::from),
            user: Arc::new(ArcSwap::from_pointee(user)),
        }
    }

    /// Get a reference to the stored [`User`] this client is authenticated as.
    #[must_use]
    pub fn authenticated_user(&self) -> Arc<User> {
        self.user.load_full()
    }

    /// Update the [`User`] this client is authenticated as.
    ///
    /// Returns an [`Arc`] referencing the new value.
    fn set_authenticated_user(&self, user: User) -> Arc<User> {
        let user = Arc::new(user);
        self.user.store(Arc::clone(&user));
        user
    }

    /// Get the authentication token this client authenticates itself with.
    ///
    /// Returns [`None`] if this client is using cookie based authentication.
    #[must_use]
    pub fn authentication_token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Log out of the authenticated session.
    ///
    /// On success, the session is deleted and all clones of this [`AuthenticatedClient`] will no
    /// longer be useful.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the response body cannot be deserialized,
    /// the client is no longer authenticated, or the server returned an unexpected response.
    pub async fn logout(self) -> Result<(), LogoutError> {
        let response = self.post("api/auth/logout").await?;

        match response.status() {
            StatusCode::OK => Ok(()),
            StatusCode::UNAUTHORIZED if response.is_text() => {
                Err(LogoutError::Unauthorized(response.text().await?))
            }
            _ => Err(UnexpectedError::new(response).await.into()),
        }
    }

    /// `/api/user` routes.
    #[must_use]
    pub const fn user(&self) -> user::User<'_> {
        user::User { client: self }
    }

    /// Send a `POST` request without a body to the `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent.
    ///
    /// # Panics
    ///
    /// Panics if the `path` is not a valid URL when joined with the `base_url`.
    async fn post(&self, path: &str) -> Result<Response, reqwest::Error> {
        self.client
            .post_request(path)
            .bearer_token(self.token.as_ref())
            .send()
            .await
    }
}

/// Error returned when [`Client::health_check()`] fails.
#[derive(Error, Debug)]
pub enum HealthCheckError {
    /// Error sending request.
    #[error("error sending request")]
    Send(#[from] reqwest::Error),

    /// Server responded with `500 Internal Server Error`, server restart recommended.
    #[error("a server component is having issues, server restart recommended")]
    InternalServerError,

    /// Unexpected response from the server.
    #[error("unexpected response from the server")]
    Unexpected(#[from] UnexpectedError),
}

/// Error returned when [`AuthenticatedClient::logout()`] fails.
#[derive(Error, Debug)]
pub enum LogoutError {
    /// Error sending request.
    #[error("error sending request")]
    Send(#[from] reqwest::Error),

    /// [`AuthenticatedClient`] is no longer authenticated.
    #[error("client is not authenticated: {0}")]
    Unauthorized(String),

    /// Unexpected response from the server.
    #[error("unexpected response from the server")]
    Unexpected(#[from] UnexpectedError),
}

/// Error for when a [`Client`] makes a request, and the server returns an unexpected response.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub struct UnexpectedError {
    /// Status code of the response.
    pub status: StatusCode,

    /// Body of the response, if it contained one.
    pub message: Option<String>,
}

impl UnexpectedError {
    /// Create a [`UnexpectedError`], consuming a [`Response`].
    ///
    /// The error message is retrieved from the `response` if its `Content-Type` is `text/plain`.
    ///
    /// The `message` is [`None`] if the `Content-Type` header is not set, is an invalid value, or
    /// there is an  error decoding the response body.
    async fn new(response: Response) -> Self {
        let status = response.status();

        let message = if response.is_text() {
            response.text().await.ok()
        } else {
            None
        };

        Self { status, message }
    }
}

impl Display for UnexpectedError {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        let Self { status, message } = self;

        write!(f, "server responded with an unexpected status `{status}`")?;

        if let Some(message) = message.as_ref() {
            write!(f, " with the message \"{message}\"")?;
        }

        Ok(())
    }
}

/// Error returned when sending a POST request fails.
#[derive(Error, Debug)]
pub enum PostError {
    /// Error serializing request body.
    #[error("error serializing request body: {0}")]
    Serialize(String),

    /// Error sending request.
    #[error("error sending request")]
    Send(#[from] reqwest::Error),
}

/// Extension trait for [`RequestBuilder`].
trait RequestBuilderExt {
    /// Add an `Accept` header set to `application/rkyv`.
    fn accept_rkyv(self) -> Self;

    /// Optionally add an `Authorization` header with a bearer token.
    fn bearer_token(self, token: Option<impl Display>) -> Self;
}

impl RequestBuilderExt for RequestBuilder {
    fn accept_rkyv(self) -> Self {
        self.header(ACCEPT, RKYV)
    }

    fn bearer_token(self, token: Option<impl Display>) -> Self {
        if let Some(token) = token {
            self.bearer_auth(token)
        } else {
            self
        }
    }
}

/// Extension trait for [`Response`].
trait ResponseExt {
    /// Returns `true` if the `Content-Type` header is set to `application/rkyv`.
    fn is_rkyv(&self) -> bool;

    /// Returns `true` if the `Content-Type` header's "essence" is `text/plain`.
    fn is_text(&self) -> bool;

    /// Try to deserialize the response body with [`rkyv`].
    ///
    /// # Errors
    ///
    /// Returns an error if the response's body cannot be read or it cannot be deserialized into the
    /// target type.
    async fn rkyv<T>(self) -> Result<T, DeserializeError>
    where
        T: Archive,
        T::Archived: for<'a> CheckBytes<HighValidator<'a, rancor::BoxedError>>
            + Deserialize<T, HighDeserializer<rancor::BoxedError>>;
}

impl ResponseExt for Response {
    fn is_rkyv(&self) -> bool {
        self.headers()
            .get(CONTENT_TYPE)
            .map_or_default(|content_type| *content_type == RKYV)
    }

    fn is_text(&self) -> bool {
        self.headers()
            .get(CONTENT_TYPE)
            .map(HeaderValue::to_str)
            .and_then(Result::ok)
            .map(str::parse::<Mime>)
            .and_then(Result::ok)
            .map_or_default(|mime| mime.essence_str() == "text/plain")
    }

    async fn rkyv<T>(self) -> Result<T, DeserializeError>
    where
        T: Archive,
        T::Archived: for<'a> CheckBytes<HighValidator<'a, rancor::BoxedError>>
            + Deserialize<T, HighDeserializer<rancor::BoxedError>>,
    {
        let mut stream = self.bytes_stream();

        let (min, max) = stream.size_hint();
        let capacity = max.unwrap_or(min);
        let mut buf = AlignedVec::<1024>::with_capacity(capacity);

        while let Some(bytes) = stream.try_next().await? {
            buf.extend_from_slice(&bytes);
        }

        rkyv::from_bytes::<T, rancor::BoxedError>(&buf)
            .map_err(|error| DeserializeError::Rkyv(error.to_string()))
    }
}

/// Error returned when deserializing a response body fails.
#[derive(Error, Debug)]
pub enum DeserializeError {
    /// Error buffering the response body.
    #[error("error buffering the response body")]
    Body(#[from] reqwest::Error),

    /// Error deserializing the [`rkyv`] response body into the target type.
    #[error("error deserializing rkyv response body into target type: {0}")]
    Rkyv(String),
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::{
        collections::HashSet,
        path::{Path, PathBuf},
        time::Duration,
    };

    use novelnote_database::{
        Database,
        sessions::NewSession,
        users::{Authentication, NewUser},
    };
    use novelnote_server::{BindAddress, SecretKey, Server};
    use tempfile::TempDir;
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::*;

    pub(crate) type BoxedError = Box<dyn std::error::Error + Send + Sync + 'static>;

    pub(crate) const STRONG_PASSWORD: &str = "octane slam pushover blah";

    /// Bind a [`Server`] to a Unix domain socket at `path` in a temporary directory, connect a
    /// [`Client`] to it, and execute the closure.
    pub(crate) async fn with_client<P, F, T>(
        path: P,
        database: Database,
        f: F,
    ) -> Result<T, BoxedError>
    where
        P: AsRef<Path>,
        F: AsyncFnOnce(Client) -> T,
    {
        let temp_dir = TempDir::new()?;
        let path = temp_dir.path().join(path).with_extension("socket");

        let server = Server {
            bind_address: BindAddress::Unix(path.clone()),
            trusted_proxies: HashSet::new(),
            asset_directory: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../target/dist")),
            password_signup_enabled: true,
            session_length: Duration::from_secs(60),
            secret_key: SecretKey::new([0; 64])?,
            database,
        };

        let (ready_sender, ready_receiver) = oneshot::channel();
        let cancellation_token = CancellationToken::new();
        let server = tokio::spawn(server.run(ready_sender, cancellation_token.child_token()));

        let client = reqwest::Client::builder().unix_socket(path).build()?;
        let client = Client::new(client, "http://example.com".parse()?);
        ready_receiver.await?;
        let response = f(client).await;

        cancellation_token.cancel();
        server.await??;
        temp_dir.close()?;

        Ok(response)
    }

    pub(crate) async fn with_authenticated_client<T>(
        path: impl AsRef<Path>,
        f: impl AsyncFnOnce(AuthenticatedClient, Database) -> T,
    ) -> Result<T, BoxedError> {
        let database = Database::open_in_memory(1).await?;

        let user_id = Uuid::nil();
        let user = User {
            id: user_id,
            username: "test".parse()?,
            display_name: None,
        };
        let new_user = NewUser {
            user: user.clone(),
            email: None,
            authentication: Authentication::Oidc("test".to_owned()),
        };
        database.users().insert(new_user).await?;

        let session = NewSession {
            id: Uuid::from_u128(1),
            user_id,
            ip_address: None,
            user_agent: None,
            expires_in: Duration::from_secs(60),
        };
        database.sessions().insert(session).await?;

        with_client(path, database.clone(), async |client| {
            // Predetermined token using zeroed key and session ID of 1.
            let token = "/LpbYPinv+Dd7CfdiHHhNVmLd16VphxYJolIHj8LTITrZ4mipjjlS6TrehF0";
            let client = AuthenticatedClient::from_user(client, Some(token), user);
            Ok(f(client, database).await)
        })
        .await?
    }

    #[tokio::test]
    async fn health_check() -> Result<(), BoxedError> {
        with_client(
            "test_health_check",
            Database::open_in_memory(1).await?,
            async |client| client.health_check().await,
        )
        .await?
        .map_err(Into::into)
    }
}
