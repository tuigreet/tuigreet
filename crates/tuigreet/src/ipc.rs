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
  codec::TokioCodec,
};
use tokio::sync::{
  Mutex,
  RwLock,
  mpsc::{self, Receiver, Sender},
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

/// Internal IPC channel handle.
pub struct IpcHandle {
  tx:                   RwLock<Sender<Request>>,
  rx:                   Mutex<Receiver<Request>>,
  auth_input_submitted: AtomicBool,
}

impl Ipc {
  /// Create a new IPC client.
  pub fn new() -> Self {
    let (tx, rx) = mpsc::channel::<Request>(10);

    Self(Arc::new(IpcHandle {
      tx:                   RwLock::new(tx),
      rx:                   Mutex::new(rx),
      auth_input_submitted: AtomicBool::new(false),
    }))
  }

  /// Send a request to greetd.
  pub async fn send(&self, request: Request) {
    tracing::info!("sending request to greetd: {}", request.safe_repr());

    if let Err(e) = self.0.tx.read().await.send(request).await {
      tracing::warn!(
        "failed to send request to greetd IPC channel: {} (request: {})",
        e,
        e.0.safe_repr()
      );
    }
  }

  /// Receive next request from the queue.
  pub async fn next(&self) -> Option<Request> {
    self.0.rx.lock().await.recv().await
  }

  /// Handle IPC communication with greetd daemon.
  ///
  /// Processes authentication flow and session management.
  pub async fn handle(
    &self,
    greeter: Arc<RwLock<Greeter>>,
  ) -> Result<(), Box<dyn Error>> {
    let request = self.next().await;

    if let Some(request) = request {
      let stream = {
        let greeter = greeter.read().await;
        greeter.stream.as_ref().map(Arc::clone)
      };

      let response = if let Some(stream) = &stream {
        let mut stream_guard = stream.write().await;
        request.write_to(&mut *stream_guard).await?;
        Response::read_from(&mut *stream_guard).await?
      } else {
        mock_response(&request)
      };

      let mut greeter = greeter.write().await;
      if !match (stream.as_ref(), greeter.stream.as_ref()) {
        (Some(previous), Some(current)) => Arc::ptr_eq(previous, current),
        (None, None) => true,
        _ => false,
      } {
        return Ok(());
      }
      greeter.working = false;
      self
        .parse_response(&mut greeter, &request, response)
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
              .send(Request::PostAuthMessageResponse { response: None })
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
              .send(Request::PostAuthMessageResponse { response: None })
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
            self.start_selected_session(greeter).await;
          }
        }
      },

      Response::Error { error_type, .. } => {
        // XXX: Do not display actual message from greetd, which may contain
        // entered information, sometimes passwords.
        tracing::info!("received an error from greetd: {error_type:?}");

        match error_type {
          ErrorType::AuthError => {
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
                .send(Request::CreateSession {
                  username: greeter.username.value.clone(),
                })
                .await;
            } else {
              greeter.reset_authentication(false);
            }
          },

          ErrorType::Error => {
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

  pub(crate) async fn confirm_session_options(&self, greeter: &mut Greeter) {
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
        self.start_selected_session(greeter).await;
      },
      None => Self::cancel_session_options(greeter).await,
    }
  }

  pub(crate) async fn cancel_session_options(greeter: &mut Greeter) {
    if greeter.session_options.deadline().is_some() {
      Self::cancel(greeter).await;
      greeter.reset(false).await;
    }
  }

  async fn start_selected_session(&self, greeter: &mut Greeter) {
    let Some(command) = greeter
      .session_source
      .command(greeter)
      .filter(|command| !command.is_empty())
    else {
      Self::cancel(greeter).await;
      greeter.message = Some(fl!("command_missing"));
      greeter.reset(false).await;
      return;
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
    self.send(Request::StartSession { cmd, env }).await;
  }

  pub async fn cancel(greeter: &Greeter) {
    tracing::info!("cancelling session");

    if let Ok(mut stream) = greeter.stream().await {
      let _ = Request::CancelSession.write_to(&mut *stream).await;
    }
  }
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
    let launched = ipc.0.rx.lock().await.try_recv()?;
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

    let request = ipc
      .next()
      .await
      .ok_or_else(|| io::Error::other("automatic response was not queued"))?;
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
