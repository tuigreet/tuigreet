use std::{io, path::Path, sync::Arc};

use greetd_ipc::{
  AuthMessageType,
  ErrorType,
  Request,
  Response,
  codec::{Error as CodecError, TokioCodec},
};
use tokio::{
  net::{UnixListener, UnixStream},
  sync::Mutex,
  task::JoinSet,
};

pub struct SessionOptions {
  pub username:             String,
  pub password:             String,
  pub mfa:                  bool,
  /// Fail `CreateSession` for unknown users without prompting, like PAM
  /// stacks that reject the account before asking for a password.
  pub reject_unknown_users: bool,
}

enum State {
  Idle,
  Password { known_user: bool },
  Mfa,
  Authenticated,
  Rejected,
}

pub async fn serve(socket: &Path, options: SessionOptions) -> io::Result<()> {
  let listener = UnixListener::bind(socket)?;
  let state = Arc::new(Mutex::new(State::Idle));
  let options = Arc::new(options);
  let mut connections = JoinSet::new();
  loop {
    tokio::select! {
      accepted = listener.accept() => {
        let (stream, _) = accepted?;
        connections.spawn(serve_connection(stream, Arc::clone(&state), Arc::clone(&options)));
      },
      Some(result) = connections.join_next() => result.map_err(io::Error::other)??,
    }
  }
}

async fn serve_connection(
  mut stream: UnixStream,
  state: Arc<Mutex<State>>,
  options: Arc<SessionOptions>,
) -> io::Result<()> {
  loop {
    let request = match Request::read_from(&mut stream).await {
      Ok(request) => request,
      Err(CodecError::Eof | CodecError::Io(_)) => return Ok(()),
      Err(error) => return Err(io::Error::other(error.to_string())),
    };
    let response = respond(&mut *state.lock().await, request, &options);
    match response.write_to(&mut stream).await {
      Ok(()) => {},
      Err(CodecError::Eof | CodecError::Io(_)) => return Ok(()),
      Err(error) => return Err(io::Error::other(error.to_string())),
    }
  }
}

fn respond(
  state: &mut State,
  request: Request,
  options: &SessionOptions,
) -> Response {
  match request {
    Request::CreateSession { username }
      if matches!(state, State::Idle)
        && options.reject_unknown_users
        && username != options.username =>
    {
      *state = State::Rejected;
      Response::Error {
        error_type:  ErrorType::AuthError,
        description: "Authentication rejected".to_string(),
      }
    },
    Request::CreateSession { username } if matches!(state, State::Idle) => {
      *state = State::Password {
        known_user: username == options.username,
      };
      prompt(AuthMessageType::Secret, "Password:")
    },
    Request::PostAuthMessageResponse {
      response: Some(answer),
    } => {
      match state {
        State::Password { known_user }
          if *known_user && answer == options.password =>
        {
          if options.mfa {
            *state = State::Mfa;
            prompt(AuthMessageType::Visible, "7 + 2 =")
          } else {
            *state = State::Authenticated;
            Response::Success
          }
        },
        State::Mfa if answer == "9" => {
          *state = State::Authenticated;
          Response::Success
        },
        State::Password { .. } | State::Mfa => {
          *state = State::Rejected;
          Response::Error {
            error_type:  ErrorType::AuthError,
            description: "Authentication rejected".to_string(),
          }
        },
        _ => protocol_error(),
      }
    },
    Request::StartSession { .. } if matches!(state, State::Authenticated) => {
      *state = State::Idle;
      Response::Success
    },
    Request::CancelSession if matches!(state, State::Rejected) => {
      // The daemon drops its pending session even if the worker has gone.
      *state = State::Idle;
      protocol_error()
    },
    Request::CancelSession => {
      *state = State::Idle;
      Response::Success
    },
    _ => protocol_error(),
  }
}

fn prompt(auth_message_type: AuthMessageType, message: &str) -> Response {
  Response::AuthMessage {
    auth_message_type,
    auth_message: message.to_string(),
  }
}

fn protocol_error() -> Response {
  Response::Error {
    error_type:  ErrorType::Error,
    description: "Unexpected request for the current authentication state"
      .to_string(),
  }
}
