use std::io;

use libgreetd_stub::SessionOptions;
use tokio::task::spawn;

use super::common::IntegrationRunner;

#[tokio::test]
async fn authentication_ok() -> io::Result<()> {
  let opts = SessionOptions {
    username: "apognu".to_string(),
    password: "password".to_string(),
    mfa:      false,
  };

  let runner = IntegrationRunner::new(opts, None)?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_text("apognu").await?;
      runner.wait_until_buffer_contains("Password:").await?;
      runner.send_text("password").await?;
      Ok(())
    }
  });

  runner.join_until_client_exit(events).await
}

#[tokio::test]
async fn authentication_bad_password() -> io::Result<()> {
  let opts = SessionOptions {
    username: "apognu".to_string(),
    password: "password".to_string(),
    mfa:      false,
  };

  let runner = IntegrationRunner::new(opts, None)?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_text("apognu").await?;
      runner.wait_until_buffer_contains("Password:").await?;
      runner.send_text("password2").await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("Authentication failed"));
      Ok(())
    }
  });

  runner.join_until_end(events).await
}

#[tokio::test]
async fn authentication_ok_mfa() -> io::Result<()> {
  let opts = SessionOptions {
    username: "apognu".to_string(),
    password: "password".to_string(),
    mfa:      true,
  };

  let runner = IntegrationRunner::new(opts, None)?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_text("apognu").await?;
      runner.wait_until_buffer_contains("Password:").await?;
      runner.send_text("password").await?;
      runner.wait_until_buffer_contains("7 + 2 =").await?;
      runner.send_text("9").await?;
      Ok(())
    }
  });

  runner.join_until_client_exit(events).await
}

#[tokio::test]
async fn authentication_bad_mfa() -> io::Result<()> {
  let opts = SessionOptions {
    username: "apognu".to_string(),
    password: "password".to_string(),
    mfa:      true,
  };

  let runner = IntegrationRunner::new(opts, None)?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_text("apognu").await?;
      runner.wait_until_buffer_contains("Password:").await?;
      runner.send_text("password").await?;
      runner.wait_until_buffer_contains("7 + 2 =   ").await?;
      runner.send_text("10").await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("Authentication failed"));
      assert!(runner.output().await?.contains("Password:"));
      Ok(())
    }
  });

  runner.join_until_end(events).await
}

#[tokio::test]
async fn authentication_unknown_user_allows_reentry() -> io::Result<()> {
  use std::fs;

  use greetd_ipc::{
    AuthMessageType,
    ErrorType,
    Request,
    Response,
    codec::TokioCodec,
  };
  use tokio::net::UnixListener;

  let runner = IntegrationRunner::new_with_server(
    |socket| {
      let _ = fs::remove_file(&socket);
      let listener = UnixListener::bind(&socket);
      spawn(async move {
        let Ok(listener) = listener else {
          return;
        };

        while let Ok((mut stream, _)) = listener.accept().await {
          let mut authenticated = false;
          while let Ok(request) = Request::read_from(&mut stream).await {
            let response = match request {
              Request::CreateSession { username } if username == "apognu" => {
                Response::AuthMessage {
                  auth_message_type: AuthMessageType::Secret,
                  auth_message:      "Password: ".to_string(),
                }
              },
              Request::CreateSession { .. } => Response::Error {
                error_type:  ErrorType::AuthError,
                description: "Unknown user".to_string(),
              },
              Request::PostAuthMessageResponse {
                response: Some(password),
              } => {
                authenticated = password == "password";
                if authenticated {
                  Response::Success
                } else {
                  Response::Error {
                    error_type:  ErrorType::AuthError,
                    description: "Invalid password".to_string(),
                  }
                }
              },
              Request::PostAuthMessageResponse { response: None } => {
                Response::Success
              },
              Request::StartSession { .. } if authenticated => {
                Response::Success
              },
              Request::StartSession { .. } => Response::Error {
                error_type:  ErrorType::Error,
                description: "Not authenticated".to_string(),
              },
              Request::CancelSession => break,
            };
            if response.write_to(&mut stream).await.is_err() {
              break;
            }
          }
        }
      })
    },
    None,
    (200, 40),
  )?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_text("random_unknown_user").await?;
      runner
        .wait_until_buffer_contains("Authentication failed")
        .await?;
      runner.wait_for_render().await?;

      let output = runner.output().await?;
      assert!(output.contains("Username:"));
      assert!(!output.contains("Password:"));

      runner.send_text("apognu").await?;
      runner.wait_until_buffer_contains("Password:").await?;
      runner.send_text("password").await?;
      Ok(())
    }
  });

  runner.join_until_client_exit(events).await
}
