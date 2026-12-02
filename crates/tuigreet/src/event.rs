use std::{io, time::Duration};

use crossterm::event::{Event as TermEvent, KeyEvent};
#[cfg(not(test))]
use crossterm::{
  cursor,
  event::{self, EventStream},
};
#[cfg(test)] use futures::stream;
use futures::{StreamExt, future::FutureExt};
use tokio::{
  process::Command,
  sync::{
    mpsc::{self, Sender},
    watch,
  },
  task,
  time::{Instant, MissedTickBehavior, interval, sleep_until},
};
use tuigreet_types::AuthStatus;

use crate::power::PowerOption;

/// Default render tick.
const DEFAULT_FRAME_RATE: f64 = 2.0;

/// Upper clamp on the configurable frame rate.
const MAX_FRAME_RATE: f64 = 1_000.0;

/// Events that drive the UI event loop.
pub enum Event {
  /// Keyboard input event.
  Key(KeyEvent, Instant),
  /// The terminal reader discarded input buffered before the requested frame.
  InputBoundary {
    frame: Instant,
    ready: Option<Instant>,
  },
  /// Render frame event.
  Render,
  /// Configured inactivity timeout elapsed.
  Idle,
  /// Terminal input failed.
  InputError(io::Error),
  /// Power command to execute.
  PowerCommand(Command, PowerOption),
  /// Exit with authentication status.
  Exit(AuthStatus),
  /// UI refresh.
  Refresh,
  /// Update the render tick rate.
  SetFrameRate(f64),
}

/// Event channel for receiving terminal and internal events.
pub struct Events {
  rx:              mpsc::Receiver<Event>,
  tx:              mpsc::Sender<Event>,
  frame_rate_tx:   watch::Sender<f64>,
  idle_timeout_tx: watch::Sender<u64>,
  input_boundary:  watch::Sender<Option<Instant>>,
}

fn frame_interval(fps: f64) -> Duration {
  Duration::from_secs_f64(1.0 / fps)
}

impl Events {
  /// Creates a new event stream with keyboard and render events.
  pub fn new() -> Self {
    let (tx, rx) = mpsc::channel(10);
    let (frame_rate_tx, _) = watch::channel(DEFAULT_FRAME_RATE);
    let (idle_timeout_tx, _) = watch::channel(0);
    let (input_boundary, _) = watch::channel(None);
    Self {
      rx,
      tx,
      frame_rate_tx,
      idle_timeout_tx,
      input_boundary,
    }
  }

  /// Starts receiving terminal and render events.
  ///
  /// The terminal input stream must only be created after raw mode is enabled.
  /// Creating it earlier can make crossterm's reader panic before it has a
  /// source, leaving the UI without render events.
  pub fn start(&self) {
    let tx = self.tx.clone();
    let frame_rate_rx = self.frame_rate_tx.subscribe();
    let idle_timeout_rx = self.idle_timeout_tx.subscribe();
    let input_boundary = self.input_boundary.subscribe();
    task::spawn(run_events(
      tx,
      frame_rate_rx,
      idle_timeout_rx,
      input_boundary,
    ));
  }

  /// Updates the render tick rate.
  pub fn set_frame_rate(&self, fps: f64) {
    if fps <= 0.0 || !fps.is_finite() {
      return;
    }
    self.frame_rate_tx.send_replace(fps.min(MAX_FRAME_RATE));
  }

  /// Updates and rearms the inactivity timeout. Zero disables idle handling.
  pub fn set_idle_timeout(&self, seconds: u64) {
    self.idle_timeout_tx.send_replace(seconds);
  }

  pub fn discard_input_before(&self, frame: Instant) {
    self.input_boundary.send_replace(Some(frame));
  }

  /// Waits for the next event, or returns `None` after all senders close.
  pub async fn next(&mut self) -> Option<Event> {
    self.rx.recv().await
  }

  /// Returns a sender for producers of internal events.
  pub fn sender(&self) -> Sender<Event> {
    self.tx.clone()
  }
}

async fn run_events(
  tx: mpsc::Sender<Event>,
  mut frame_rate_rx: watch::Receiver<f64>,
  mut idle_timeout_rx: watch::Receiver<u64>,
  mut input_boundary: watch::Receiver<Option<Instant>>,
) {
  #[cfg(not(test))]
  let mut stream = EventStream::new();
  #[cfg(test)]
  let mut stream = stream::pending::<io::Result<TermEvent>>();

  let mut render_interval = interval(frame_interval(*frame_rate_rx.borrow()));
  render_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
  let mut idle_timeout = *idle_timeout_rx.borrow();
  let mut last_activity = Instant::now();
  let mut idle_sent = false;
  let mut requested_frame = None;

  loop {
    if let Some(frame) = requested_frame.take().or_else(|| {
      input_boundary
        .has_changed()
        .unwrap_or(false)
        .then(|| *input_boundary.borrow_and_update())
        .flatten()
    }) {
      #[cfg(not(test))]
      let ready = {
        drop(stream);
        let ready = match task::spawn_blocking(discard_terminal_input).await {
          Ok(Ok(())) => Some(Instant::now()),
          error => {
            tracing::warn!(
              "Couldn't establish terminal input boundary: {error:?}"
            );
            None
          },
        };
        stream = EventStream::new();
        ready
      };
      #[cfg(test)]
      let ready = Some(Instant::now());
      if !send_event(&tx, Event::InputBoundary { frame, ready }).await {
        break;
      }
    }
    let idle_enabled = idle_timeout > 0 && !idle_sent;
    let Some(idle_deadline) =
      last_activity.checked_add(Duration::from_secs(idle_timeout))
    else {
      let error = io::Error::new(
        io::ErrorKind::InvalidInput,
        "idle.timeout_seconds is too large for the system clock; reduce the \
         timeout",
      );
      let _ = send_event(&tx, Event::InputError(error)).await;
      break;
    };

    tokio::select! {
      boundary = input_boundary.changed() => {
        if boundary.is_err() {
          break;
        }
        requested_frame = *input_boundary.borrow_and_update();
      },
      event = stream.next().fuse() => {
        if !forward_terminal_event(
          event,
          &tx,
          &mut last_activity,
          &mut idle_sent,
        ).await {
          break;
        }
      },
      _ = render_interval.tick() => {
        if !send_event(&tx, Event::Render).await {
          break;
        }
      },
      changed = frame_rate_rx.changed() => {
        if changed.is_err() {
          break;
        }
        render_interval = interval(frame_interval(*frame_rate_rx.borrow_and_update()));
        render_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
      },
      changed = idle_timeout_rx.changed() => {
        if changed.is_err() {
          break;
        }
        idle_timeout = *idle_timeout_rx.borrow_and_update();
        last_activity = Instant::now();
        idle_sent = false;
      },
      () = sleep_until(idle_deadline), if idle_enabled => {
        idle_sent = true;
        if !send_event(&tx, Event::Idle).await {
          break;
        }
      },
    }
  }
}

#[cfg(not(test))]
fn discard_terminal_input() -> io::Result<()> {
  // The terminal replies in input order. Crossterm's cursor filter queues
  // the key events it passes on the way to the reply; drain those too.
  // Dropping the stream wakes its reader. If that wake interrupts the
  // first query, issue another before treating the barrier as failed.
  if cursor::position().is_err() {
    cursor::position()?;
  }
  for _ in 0..4096 {
    if !event::poll(Duration::ZERO)? {
      return Ok(());
    }
    let _ = event::read()?;
  }
  Err(io::Error::other("terminal input did not drain"))
}

async fn forward_terminal_event(
  event: Option<io::Result<TermEvent>>,
  tx: &mpsc::Sender<Event>,
  last_activity: &mut Instant,
  idle_sent: &mut bool,
) -> bool {
  match event {
    Some(Ok(TermEvent::Key(key))) => {
      *last_activity = Instant::now();
      *idle_sent = false;
      send_event(tx, Event::Key(key, *last_activity)).await
        && send_event(tx, Event::Render).await
    },
    Some(Ok(_)) => true,
    Some(Err(error)) => {
      let _ = send_event(tx, Event::InputError(error)).await;
      false
    },
    None => {
      let error = io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "terminal input stream closed",
      );
      let _ = send_event(tx, Event::InputError(error)).await;
      false
    },
  }
}

async fn send_event(tx: &mpsc::Sender<Event>, event: Event) -> bool {
  tx.send(event).await.is_ok()
}

#[cfg(test)]
mod tests {
  use std::{io, time::Duration};

  use tokio::{
    sync::mpsc,
    time::{Instant, sleep, timeout},
  };

  use super::{Event, Events, forward_terminal_event};

  async fn wait_for_idle(events: &mut Events, limit: Duration) -> bool {
    timeout(limit, async {
      loop {
        if matches!(events.next().await, Some(Event::Idle)) {
          return;
        }
      }
    })
    .await
    .is_ok()
  }

  #[tokio::test]
  async fn idle_event_is_emitted_once_until_rearmed() {
    let mut events = Events::new();
    events.set_idle_timeout(1);
    events.start();

    assert!(wait_for_idle(&mut events, Duration::from_millis(1_500)).await);
    assert!(!wait_for_idle(&mut events, Duration::from_millis(300)).await);
  }

  #[tokio::test]
  async fn timeout_update_rearms_from_update_time() {
    let mut events = Events::new();
    events.set_idle_timeout(1);
    events.start();
    sleep(Duration::from_millis(700)).await;

    events.set_idle_timeout(1);
    assert!(!wait_for_idle(&mut events, Duration::from_millis(500)).await);
    assert!(wait_for_idle(&mut events, Duration::from_millis(700)).await);
  }

  #[tokio::test]
  async fn unrepresentable_idle_timeout_is_reported_as_an_error()
  -> io::Result<()> {
    let mut events = Events::new();
    events.set_idle_timeout(u64::MAX);
    events.start();

    let event = timeout(Duration::from_millis(500), events.next())
      .await
      .map_err(io::Error::other)?;
    let Some(Event::InputError(error)) = event else {
      return Err(io::Error::other("invalid idle timeout was not reported"));
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("idle.timeout_seconds"));
    Ok(())
  }

  #[tokio::test]
  async fn terminal_eof_is_forwarded_as_an_input_error() -> io::Result<()> {
    let (tx, mut rx) = mpsc::channel(1);
    let mut last_activity = Instant::now();
    let mut idle_sent = false;

    assert!(
      !forward_terminal_event(None, &tx, &mut last_activity, &mut idle_sent)
        .await
    );
    let event = rx.recv().await.ok_or_else(|| {
      io::Error::new(io::ErrorKind::BrokenPipe, "input error event was lost")
    })?;
    let Event::InputError(error) = event else {
      return Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "terminal EOF produced the wrong event",
      ));
    };
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    Ok(())
  }
}
