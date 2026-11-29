//! `/api/user` routes and responses.

use std::sync::Arc;

use reqwest::StatusCode;
use thiserror::Error;

use crate::{AuthenticatedClient, Client, DeserializeError, ResponseExt, UnexpectedError};

/// A [`AuthenticatedClient`] wrapper for `/api/user` routes.
#[derive(Debug, Clone, Copy)]
pub struct User<'a> {
    /// Authenticated HTTP API client.
    pub(crate) client: &'a AuthenticatedClient,
}

impl User<'_> {
    /// Get the authenticated [`User`](novelnote_core::User).
    ///
    /// Updates the user stored in the [`AuthenticatedClient`] and returns a reference to it.
    ///
    /// To get the currently stored user, use [`AuthenticatedClient::authenticated_user()`].
    ///
    /// Sends a `GET` request to `/api/user`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request cannot be sent, the response body cannot be deserialized,
    /// the client is no longer authenticated, or the server returned an unexpected response.
    pub async fn get(&self) -> Result<Arc<novelnote_core::User>, GetUserError> {
        let user = get(&self.client.client, self.client.token.as_deref()).await?;
        Ok(self.client.set_authenticated_user(user))
    }
}

/// Get the [`User`](novelnote_core::User) the [`Client`] may be authenticated as.
///
/// Sends a `GET` request to `/api/user`.
///
/// This is a separate function from [`User::get()`] for use in [`AuthenticatedClient::new()`].
///
/// # Errors
///
/// Returns an error if the request cannot be sent, the response body cannot be deserialized,
/// the client is not authenticated, or the server returned an unexpected response.
pub(crate) async fn get(
    client: &Client,
    token: Option<&str>,
) -> Result<novelnote_core::User, GetUserError> {
    let mut request = client.get_request("api/user");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;

    match response.status() {
        StatusCode::OK if response.is_rkyv() => Ok(response.rkyv().await?),
        StatusCode::UNAUTHORIZED if response.is_text() => {
            Err(GetUserError::Unauthorized(response.text().await?))
        }
        _ => Err(UnexpectedError::new(response).await.into()),
    }
}

/// Error returned when [`User::get()`] fails.
#[derive(Error, Debug)]
pub enum GetUserError {
    /// Error sending request.
    #[error("error sending request")]
    Send(#[from] reqwest::Error),

    /// Error deserializing response body.
    #[error("error deserializing response body")]
    Deserialize(#[from] DeserializeError),

    /// [`AuthenticatedClient`] is no longer authenticated.
    #[error("client is not authenticated: {0}")]
    Unauthorized(String),

    /// Unexpected response from the server.
    #[error("unexpected response from the server")]
    Unexpected(#[from] UnexpectedError),
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use crate::tests::{BoxedError, with_authenticated_client};

    use super::*;

    mod get {
        use super::*;

        #[tokio::test]
        async fn ok() -> Result<(), BoxedError> {
            let (old_user, new_user) =
                with_authenticated_client("test_user_get_ok", async |client, _database| {
                    // TODO: Update user in database and check for change instead of comparison.
                    let old_user = client.authenticated_user();
                    client
                        .user()
                        .get()
                        .await
                        .map(|new_user| (old_user, new_user))
                })
                .await??;

            assert_eq!(*old_user, *new_user);

            Ok(())
        }

        #[tokio::test]
        async fn unauthorized_err() -> Result<(), BoxedError> {
            let result = with_authenticated_client(
                "test_user_get_unauthorized_err",
                async |client, database| {
                    database
                        .users()
                        .delete(client.user.load().id)
                        .await
                        .expect("user exists");

                    client.user().get().await
                },
            )
            .await?;

            assert_matches!(result, Err(GetUserError::Unauthorized(_)));

            Ok(())
        }
    }
}
