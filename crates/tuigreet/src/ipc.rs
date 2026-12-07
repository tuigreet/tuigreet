use std::{
  borrow::Cow,
  error::Error,
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
};

use greetd_ipc::{
  AuthMessageType,
  ErrorType,
  Request,
  Response,
  codec::{Error as CodecError, TokioCodec},
};
use tokio::{
  net::UnixStream,
  sync::{
    Mutex,
    RwLock,
    mpsc::{self, Receiver, Sender},
  },
};
use tuigreet_types::{AuthStatus, Mode};

use crate::{
  Greeter,
  event::Event,
  info::{write_last_user_session, write_last_username},
  macros::SafeDebug,
  session_options::Choice,
  ui::sessions::{Session, SessionSource, SessionType},
};

/// IPC client for communicating with greetd.
#[derive(Clone)]
pub struct Ipc(Arc<IpcHandle>);

type Connection = Arc<RwLock<UnixStream>>;

struct QueuedRequest {
  request:    Request,
  connection: Option<Connection>,
}

/// Internal IPC channel handle.
pub struct IpcHandle {
  tx:                   Sender<QueuedRequest>,
  rx:                   Mutex<Receiver<QueuedRequest>>,
  auth_input_submitted: AtomicBool,
}

impl Ipc {
  /// Create a new IPC client.
  pub fn new() -> Self {
    let (tx, rx) = mpsc::channel(10);

    Self(Arc::new(IpcHandle {
      tx,
      rx: Mutex::new(rx),
      auth_input_submitted: AtomicBool::new(false),
    }))
  }

  /// Send a request to greetd.
  pub async fn send(&self, greeter: &Greeter, request: Request) {
    tracing::info!("sending request to greetd: {}", request.safe_repr());

    let queued = QueuedRequest {
      request,
      connection: greeter.stream.as_ref().map(Arc::clone),
    };
    if let Err(e) = self.0.tx.send(queued).await {
      tracing::warn!(
        "failed to send request to greetd IPC channel: {} (request: {})",
        e,
        e.0.request.safe_repr()
      );
    }
  }

  /// Handle IPC communication with greetd daemon.
  ///
  /// Processes authentication flow and session management.
  pub async fn handle(
    &self,
    greeter: Arc<RwLock<Greeter>>,
  ) -> Result<(), Box<dyn Error>> {
    let queued = self.0.rx.lock().await.recv().await;

    if let Some(QueuedRequest {
      request,
      connection,
    }) = queued
    {
      let state = greeter.read().await;
      if !same_connection(connection.as_ref(), state.stream.as_ref()) {
        return Ok(());
      }
      let response = if let Some(stream) = &connection {
        // Lock the socket before releasing state so cancellation cannot
        // overtake a request that passed the connection check.
        let mut stream = stream.write().await;
        drop(state);
        exchange(&mut stream, &request).await
      } else {
        drop(state);
        Ok(mock_response(&request))
      };

      let mut greeter = greeter.write().await;
      if !same_connection(connection.as_ref(), greeter.stream.as_ref()) {
        return Ok(());
      }
      greeter.working = false;
      self
        .parse_response(&mut greeter, &request, response?)
        .await?;
      drop(greeter);
    }

    Ok(())
  }

  async fn parse_response(
    &self,
    greeter: &mut Greeter,
    request: &Request,
    response: Response,
  ) -> Result<(), Box<dyn Error>> {
    match request {
      Request::CreateSession { .. } => {
        self.0.auth_input_submitted.store(false, Ordering::Relaxed);
      },
      Request::PostAuthMessageResponse { response: Some(_) } => {
        self.0.auth_input_submitted.store(true, Ordering::Relaxed);
      },
      _ => {},
    }

    // XXX: Do not display actual message from greetd, which may contain entered
    // information, sometimes passwords.
    match response {
      Response::Error { ref error_type, .. } => {
        tracing::info!("received greetd error message: {error_type:?}");
      },
      ref response => tracing::info!("received greetd message: {:?}", response),
    }

    match response {
      Response::AuthMessage {
        auth_message_type,
        auth_message,
      } => {
        match auth_message_type {
          AuthMessageType::Secret => {
            greeter.mode = Mode::Password;
            greeter.working = false;
            greeter.asking_for_secret = true;
            greeter.set_prompt(&auth_message);
          },

          AuthMessageType::Visible => {
            greeter.mode = Mode::Password;
            greeter.working = false;
            greeter.asking_for_secret = false;
            greeter.set_prompt(&auth_message);
          },

          AuthMessageType::Error => {
            greeter.message = Some(auth_message);

            self
              .send(greeter, Request::PostAuthMessageResponse {
                response: None,
              })
              .await;
          },

          AuthMessageType::Info => {
            greeter.remove_prompt();

            greeter.previous_mode = greeter.mode;
            greeter.mode = Mode::Action;

            if let Some(message) = &mut greeter.message {
              message.push('\n');
              message.push_str(auth_message.trim_end());
            } else {
              greeter.message = Some(auth_message.trim_end().to_string());
            }

            self
              .send(greeter, Request::PostAuthMessageResponse {
                response: None,
              })
              .await;
          },
        }
      },

      Response::Success => {
        if matches!(request, Request::StartSession { .. }) && greeter.done {
          tracing::info!("greetd acknowledged session start, exiting");

          if greeter.remember {
            tracing::info!("caching last successful username");

            write_last_username(&greeter.username);
            if greeter.remember_user_session
              && !greeter.session_options.launching
              && let SessionSource::Session(index) = greeter.session_source
              && let Some(Session {
                path: Some(session_path),
                ..
              }) = greeter.sessions.options.get(index)
            {
              tracing::info!("caching last user session: {session_path:?}");
              write_last_user_session(&greeter.username.value, session_path);
            }
          }

          if let Some(ref sender) = greeter.events {
            let _ = sender.send(Event::Exit(AuthStatus::Success)).await;
          }
        } else if matches!(
          request,
          Request::CreateSession { .. }
            | Request::PostAuthMessageResponse { .. }
        ) && !greeter.done
          && greeter.session_options.deadline().is_none()
        {
          if greeter.session_options.begin() {
            greeter.remove_prompt();
            greeter.mode = Mode::Processing;
            if let Some(sender) = &greeter.events {
              let _ = sender.try_send(Event::Render);
            }
          } else {
            self.start_selected_session(greeter).await?;
          }
        }
      },
      Response::Error { error_type, .. } => {
        // XXX: Do not display actual message from greetd, which may contain
        // entered information, sometimes passwords.
        tracing::info!("received an error from greetd: {error_type:?}");

        match error_type {
          ErrorType::AuthError => {
            Self::cancel(greeter).await?;
            greeter.message = Some(fl!("failed"));

            let had_user_input =
              self.0.auth_input_submitted.swap(false, Ordering::Relaxed);
            let should_retry =
              matches!(request, Request::PostAuthMessageResponse { .. })
                && had_user_input;

            if should_retry {
              greeter.reset_authentication(true);
              greeter.working = true;
              self
                .send(greeter, Request::CreateSession {
                  username: greeter.username.value.clone(),
                })
                .await;
            } else {
              greeter.reset_authentication(false);
            }
          },

          ErrorType::Error => {
            Self::cancel(greeter).await?;
            // XXX: Do not display actual message from greetd, which may contain
            // entered information, sometimes passwords.
            greeter.message =
              Some("An error was received from greetd".to_string());
            greeter.reset(false).await;
          },
        }
      },
    }

    Ok(())
  }

  pub(crate) async fn confirm_session_options(
    &self,
    greeter: &mut Greeter,
  ) -> Result<(), Box<dyn Error>> {
    match greeter.session_options.confirm() {
      Some(Choice::Profile(cmd)) => {
        #[cfg(all(debug_assertions, not(test)))]
        let cmd = {
          drop(cmd);
          vec!["true".to_string()]
        };
        self.start_session(greeter, cmd, Vec::new()).await;
      },
      Some(Choice::SelectedSession) => {
        self.start_selected_session(greeter).await?;
      },
      None => Self::cancel_session_options(greeter).await?,
    }
    Ok(())
  }

  pub(crate) async fn cancel_session_options(
    greeter: &mut Greeter,
  ) -> Result<(), Box<dyn Error>> {
    if greeter.session_options.deadline().is_some() {
      Self::cancel(greeter).await?;
      greeter.reset(false).await;
    }
    Ok(())
  }

  async fn start_selected_session(
    &self,
    greeter: &mut Greeter,
  ) -> Result<(), Box<dyn Error>> {
    let Some(command) = greeter
      .session_source
      .command(greeter)
      .filter(|command| !command.is_empty())
    else {
      Self::cancel(greeter).await?;
      greeter.message = Some(fl!("command_missing"));
      greeter.reset(false).await;
      return Ok(());
    };
    let session = Session::get_selected(greeter);
    let default = DefaultCommand(command, greeter.session_source.env());
    let (command, env) = wrap_session_command(greeter, session, &default);
    #[cfg(debug_assertions)]
    let command: Cow<'_, str> = {
      drop(command);
      "true".into()
    };
    self
      .start_session(greeter, vec![command.into_owned()], env)
      .await;
    Ok(())
  }

  async fn start_session(
    &self,
    greeter: &mut Greeter,
    cmd: Vec<String>,
    env: Vec<String>,
  ) {
    greeter.done = true;
    greeter.working = true;
    greeter.mode = Mode::Processing;
    self.send(greeter, Request::StartSession { cmd, env }).await;
  }

  pub async fn cancel(greeter: &Greeter) -> Result<(), Box<dyn Error>> {
    tracing::info!("cancelling session");
    if let Some(stream) = &greeter.stream {
      let response =
        exchange(&mut *stream.write().await, &Request::CancelSession).await?;
      // greetd removes the pending session before notifying its worker. The
      // notification can fail if the worker already exited after AuthError.
      if let Response::Error { error_type, .. } = response {
        tracing::debug!("greetd reported a cancellation error: {error_type:?}");
      }
    }
    Ok(())
  }
}

fn same_connection(
  left: Option<&Connection>,
  right: Option<&Connection>,
) -> bool {
  match (left, right) {
    (Some(left), Some(right)) => Arc::ptr_eq(left, right),
    (None, None) => true,
    _ => false,
  }
}

async fn exchange(
  stream: &mut UnixStream,
  request: &Request,
) -> Result<Response, CodecError> {
  request.write_to(stream).await?;
  Response::read_from(stream).await
}

// Mocks regular greetd behaviour for UI tests
fn mock_response(request: &Request) -> Response {
  match request {
    Request::CreateSession { .. } => {
      Response::AuthMessage {
        auth_message_type: AuthMessageType::Secret,
        auth_message:      "Password: ".to_string(),
      }
    },
    Request::PostAuthMessageResponse { .. }
    | Request::StartSession { .. }
    | Request::CancelSession => Response::Success,
  }
}

fn desktop_names_to_xdg(names: &str) -> String {
  names.replace(';', ":").trim_end_matches(':').to_string()
}

struct DefaultCommand<'a>(&'a str, Option<Vec<String>>);

impl<'a> DefaultCommand<'a> {
  const fn command(&'a self) -> &'a str {
    self.0
  }

  const fn env(&'a self) -> Option<&'a Vec<String>> {
    self.1.as_ref()
  }
}

fn wrap_session_command<'a>(
  greeter: &Greeter,
  session: Option<&Session>,
  default: &'a DefaultCommand<'a>,
) -> (Cow<'a, str>, Vec<String>) {
  let mut env: Vec<String> = vec![];

  // If the target is a defined session, deduce its environment from the desktop
  // file.
  if let Some(Session {
    slug,
    session_type,
    xdg_desktop_names,
    ..
  }) = session
  {
    if let Some(slug) = slug {
      env.push(format!("XDG_SESSION_DESKTOP={slug}"));
      env.push(format!("DESKTOP_SESSION={slug}"));
    }
    if *session_type != SessionType::None {
      env.push(format!(
        "XDG_SESSION_TYPE={}",
        session_type.as_xdg_session_type()
      ));
    }
    if let Some(xdg_desktop_names) = xdg_desktop_names {
      env.push(format!(
        "XDG_CURRENT_DESKTOP={}",
        desktop_names_to_xdg(xdg_desktop_names)
      ));
    }

    if *session_type == SessionType::X11 {
      if let Some(ref wrap) = greeter.xsession_wrapper {
        return (Cow::Owned(format!("{} {}", wrap, default.command())), env);
      }
    } else if let Some(ref wrap) = greeter.session_wrapper {
      return (Cow::Owned(format!("{} {}", wrap, default.command())), env);
    }
  } else {
    // If a wrapper script is used, assume that it is able to set up the
    // required environment.
    if let Some(ref wrap) = greeter.session_wrapper {
      return (Cow::Owned(format!("{} {}", wrap, default.command())), env);
    }
    // Otherwise, set up the environment from the provided argument.
    if let Some(base_env) = default.env() {
      env.append(&mut base_env.clone());
    }
  }

  (Cow::Borrowed(default.command()), env)
}

#[cfg(test)]
mod test {
  use std::{error::Error, io, path::PathBuf};

  use greetd_ipc::{AuthMessageType, ErrorType, Request, Response};
  use tuigreet_types::Mode;

  use super::{
    DefaultCommand,
    Ipc,
    desktop_names_to_xdg,
    wrap_session_command,
  };
  use crate::{
    Greeter,
    keyboard::handle_at,
    session_options::SessionOptions,
    ui::sessions::{Session, SessionSource, SessionType},
  };

  #[tokio::test]
  async fn reconnect_discards_requests_queued_for_the_old_connection()
  -> Result<(), Box<dyn Error>> {
    use std::{sync::Arc, time::Duration};

    use tokio::{net::UnixStream, sync::RwLock, time::timeout};

    let ipc = Ipc::new();
    let (original_stream, _original_peer) = UnixStream::pair()?;
    let (replacement_stream, replacement_peer) = UnixStream::pair()?;
    let mut greeter = Greeter::default();
    greeter.stream = Some(Arc::new(RwLock::new(original_stream)));
    ipc
      .send(&greeter, Request::PostAuthMessageResponse {
        response: None,
      })
      .await;
    greeter.stream = Some(Arc::new(RwLock::new(replacement_stream)));
    greeter.working = true;
    let greeter = Arc::new(RwLock::new(greeter));

    timeout(Duration::from_secs(1), ipc.handle(Arc::clone(&greeter))).await??;
    let mut probe_byte = [0_u8];
    assert_eq!(
      replacement_peer
        .try_read(&mut probe_byte)
        .err()
        .map(|error| error.kind()),
      Some(io::ErrorKind::WouldBlock)
    );
    assert!(greeter.read().await.working);
    Ok(())
  }

  #[tokio::test]
  async fn profile_launch_requires_fresh_confirmation_after_authentication()
  -> Result<(), Box<dyn Error>> {
    use std::{sync::Arc, time::Duration};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tokio::{sync::RwLock, time::Instant};

    let ipc = Ipc::new();
    let mut state = Greeter::default();
    state.mock = true;
    state.session_options = SessionOptions::parse(
      Some("/usr/local/bin/session-launcher".to_string()),
      vec!["Software rendering=software".to_string()],
    )?;
    state.session_wrapper = Some("not-for-profiles".to_string());
    state.session_source = SessionSource::DefaultCommand(
      "not-for-profiles".to_string(),
      Some(vec!["NOT_FOR_PROFILES=1".to_string()]),
    );
    let request = Request::PostAuthMessageResponse {
      response: Some("answer".to_string()),
    };
    ipc
      .parse_response(&mut state, &request, Response::AuthMessage {
        auth_message_type: AuthMessageType::Secret,
        auth_message:      "Second factor:".to_string(),
      })
      .await?;
    assert!(state.session_options.deadline().is_none());
    ipc
      .parse_response(&mut state, &Request::CancelSession, Response::Success)
      .await?;
    assert!(state.session_options.deadline().is_none());
    ipc
      .parse_response(&mut state, &request, Response::Success)
      .await?;
    assert!(ipc.0.rx.lock().await.try_recv().is_err());

    let state = Arc::new(RwLock::new(state));
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    handle_at(
      Arc::clone(&state),
      key(KeyCode::Enter),
      ipc.clone(),
      Instant::now(),
    )
    .await?;
    assert!(ipc.0.rx.lock().await.try_recv().is_err());
    state.write().await.session_options.arm_rendered_selection();
    let stale = Instant::now() - Duration::from_secs(1);
    handle_at(Arc::clone(&state), key(KeyCode::Enter), ipc.clone(), stale)
      .await?;
    assert!(ipc.0.rx.lock().await.try_recv().is_err());
    handle_at(
      Arc::clone(&state),
      key(KeyCode::Down),
      ipc.clone(),
      Instant::now(),
    )
    .await?;
    handle_at(
      Arc::clone(&state),
      key(KeyCode::Enter),
      ipc.clone(),
      Instant::now(),
    )
    .await?;
    assert!(ipc.0.rx.lock().await.try_recv().is_err());
    state.write().await.session_options.arm_rendered_selection();
    handle_at(
      Arc::clone(&state),
      key(KeyCode::Enter),
      ipc.clone(),
      Instant::now(),
    )
    .await?;
    let launched = ipc.0.rx.lock().await.try_recv()?.request;
    assert!(matches!(launched, Request::StartSession { cmd, env }
      if cmd == ["/usr/local/bin/session-launcher", "software"] && env.is_empty()));
    handle_at(state, key(KeyCode::Enter), ipc.clone(), Instant::now()).await?;
    assert!(ipc.0.rx.lock().await.try_recv().is_err());
    Ok(())
  }

  #[tokio::test]
  async fn auth_error_before_prompt_returns_to_username()
  -> Result<(), Box<dyn Error>> {
    let ipc = Ipc::new();
    let mut greeter = Greeter::default();
    greeter.mock = true;
    greeter.username.value = "broken".to_string();

    ipc
      .parse_response(
        &mut greeter,
        &Request::CreateSession {
          username: "broken".to_string(),
        },
        Response::Error {
          error_type:  ErrorType::AuthError,
          description: "Authentication failed".to_string(),
        },
      )
      .await?;

    assert_eq!(greeter.mode, Mode::Username);
    assert!(ipc.0.rx.lock().await.try_recv().is_err());

    Ok(())
  }

  #[tokio::test]
  async fn auth_error_after_automatic_message_returns_to_username()
  -> Result<(), Box<dyn Error>> {
    let ipc = Ipc::new();
    let mut greeter = Greeter::default();
    greeter.mock = true;
    greeter.username.value = "broken".to_string();

    ipc
      .parse_response(
        &mut greeter,
        &Request::CreateSession {
          username: "broken".to_string(),
        },
        Response::AuthMessage {
          auth_message_type: AuthMessageType::Info,
          auth_message:      "Checking account".to_string(),
        },
      )
      .await?;

    let request = ipc.0.rx.lock().await.try_recv()?.request;
    assert!(matches!(&request, Request::PostAuthMessageResponse {
      response: None,
    }));

    ipc
      .parse_response(&mut greeter, &request, Response::Error {
        error_type:  ErrorType::AuthError,
        description: "Authentication failed".to_string(),
      })
      .await?;

    assert_eq!(greeter.mode, Mode::Username);
    assert!(ipc.0.rx.lock().await.try_recv().is_err());

    Ok(())
  }

  #[test]
  fn wayland_no_wrapper() {
    let greeter = Greeter::default();

    let session = Session {
      name: "Session1".into(),
      session_type: SessionType::Wayland,
      command: "Session1Cmd".into(),
      path: Some(PathBuf::from("/Session1Path")),
      ..Default::default()
    };

    let default = DefaultCommand(&session.command, None);
    let (command, env) =
      wrap_session_command(&greeter, Some(&session), &default);

    assert_eq!(command.as_ref(), "Session1Cmd");
    assert_eq!(env, vec!["XDG_SESSION_TYPE=wayland"]);
  }

  #[test]
  fn wayland_wrapper() {
    let mut greeter = Greeter::default();
    greeter.session_wrapper = Some("/wrapper.sh".into());

    let session = Session {
      name: "Session1".into(),
      session_type: SessionType::Wayland,
      command: "Session1Cmd".into(),
      path: Some(PathBuf::from("/Session1Path")),
      ..Default::default()
    };

    let default = DefaultCommand(&session.command, None);
    let (command, env) =
      wrap_session_command(&greeter, Some(&session), &default);

    assert_eq!(command.as_ref(), "/wrapper.sh Session1Cmd");
    assert_eq!(env, vec!["XDG_SESSION_TYPE=wayland"]);
  }

  #[test]
  fn x11_wrapper() {
    let mut greeter = Greeter::default();
    greeter.xsession_wrapper = Some("startx".into());

    let session = Session {
      slug:              Some("thede".to_string()),
      name:              "Session1".into(),
      session_type:      SessionType::X11,
      command:           "Session1Cmd".into(),
      path:              Some(PathBuf::from("/Session1Path")),
      xdg_desktop_names: Some("one;two;three;".to_string()),
    };

    let default = DefaultCommand(&session.command, None);
    let (command, env) =
      wrap_session_command(&greeter, Some(&session), &default);

    assert_eq!(command.as_ref(), "startx Session1Cmd");
    assert_eq!(env, vec![
      "XDG_SESSION_DESKTOP=thede",
      "DESKTOP_SESSION=thede",
      "XDG_SESSION_TYPE=x11",
      "XDG_CURRENT_DESKTOP=one:two:three"
    ]);
  }

  #[test]
  fn xdg_current_desktop() {
    assert_eq!(
      desktop_names_to_xdg("one;two;three four"),
      "one:two:three four"
    );
    assert_eq!(desktop_names_to_xdg("one;"), "one");
    assert_eq!(desktop_names_to_xdg(""), "");
    assert_eq!(desktop_names_to_xdg(";"), "");
  }
}
