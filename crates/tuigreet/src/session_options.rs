use std::{io, iter::once, time::Duration};

use tokio::time::Instant;
use tui::{
  layout::Rect,
  style::{Modifier, Style},
  widgets::{Block, List, ListItem, ListState},
};
use unicode_width::UnicodeWidthStr;

use crate::ui::Frame;

#[derive(Default)]
pub struct SessionOptions {
  program:              String,
  choices:              Vec<(String, String)>,
  pending:              Option<Confirmation>,
  pub(crate) launching: bool,
}

struct Confirmation {
  selection: usize,
  rendered:  Option<(Instant, bool)>,
  armed:     Option<Instant>,
  deadline:  Instant,
}

pub enum Choice {
  SelectedSession,
  Profile(Vec<String>),
}

impl SessionOptions {
  pub(crate) fn parse(
    program: Option<String>,
    choices: Vec<String>,
  ) -> io::Result<Self> {
    let Some(program) = program else {
      return if choices.is_empty() {
        Ok(Self::default())
      } else {
        Err(invalid(
          "--session-option requires --session-option-program",
        ))
      };
    };
    if !program.starts_with('/')
      || !program.bytes().all(|byte| token_byte(byte) || byte == b'/')
      || program.ends_with('/')
    {
      return Err(invalid(
        "--session-option-program requires an absolute path using ASCII \
         letters, digits, '/', '.', '_' or '-'",
      ));
    }
    if choices.is_empty() || choices.len() > 32 {
      return Err(invalid(
        "--session-option-program requires 1 to 32 --session-option entries",
      ));
    }
    let choices = choices
      .into_iter()
      .map(|choice| {
        let (label, value) = choice
          .split_once('=')
          .ok_or_else(|| invalid("--session-option requires LABEL=VALUE"))?;
        if label.trim().is_empty()
          || label.len() > 128
          || label.width() == 0
          || label.chars().any(char::is_control)
          || !value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
          || value.len() > 128
          || !value.bytes().all(token_byte)
        {
          return Err(invalid(
            "--session-option requires a printable label and a value starting \
             with an ASCII letter or digit, followed by letters, digits, '.', \
             '_' or '-'",
          ));
        }
        Ok((label.to_string(), value.to_string()))
      })
      .collect::<io::Result<Vec<_>>>()?;
    Ok(Self {
      program,
      choices,
      ..Self::default()
    })
  }

  pub(crate) fn begin(&mut self) -> bool {
    if self.choices.is_empty() {
      return false;
    }
    self.pending = Some(Confirmation {
      selection: 0,
      rendered:  None,
      armed:     None,
      deadline:  Instant::now() + Duration::from_secs(30),
    });
    true
  }

  pub(crate) const fn reset(&mut self) {
    self.pending = None;
    self.launching = false;
  }

  pub(crate) fn deadline(&self) -> Option<Instant> {
    self.pending.as_ref().map(|state| state.deadline)
  }

  pub(crate) fn accepts(&self, received: Instant) -> bool {
    self.pending.as_ref().is_some_and(|state| {
      state.armed.is_some_and(|armed| received >= armed)
        && Instant::now() < state.deadline
    })
  }

  pub(crate) fn record_render(
    &mut self,
    complete: Option<bool>,
  ) -> Option<Instant> {
    let state = self.pending.as_mut()?;
    if state.rendered.map(|(_, complete)| complete) == complete {
      return None;
    }
    state.armed = None;
    state.rendered = complete.map(|complete| (Instant::now(), complete));
    state.rendered.map(|(frame, _)| frame)
  }

  pub(crate) fn arm(&mut self, frame: Instant, ready: Option<Instant>) -> bool {
    let Some(state) = self.pending.as_mut() else {
      return false;
    };
    if state.rendered.is_none_or(|(rendered, _)| rendered != frame) {
      return false;
    }
    state.armed = ready;
    true
  }

  pub(crate) fn can_confirm(&self) -> bool {
    self.pending.as_ref().is_some_and(|state| {
      state.armed.is_some()
        && state.rendered.is_some_and(|(_, complete)| complete)
        && Instant::now() < state.deadline
    })
  }

  #[cfg(test)]
  pub(crate) fn arm_rendered_selection(&mut self) {
    if let Some(frame) = self.record_render(Some(true)) {
      self.arm(frame, Some(Instant::now()));
    }
  }

  pub(crate) fn move_selection(&mut self, down: bool) {
    if let Some(state) = self.pending.as_mut() {
      let selection = if down {
        state.selection.saturating_add(1).min(self.choices.len())
      } else {
        state.selection.saturating_sub(1)
      };
      if selection != state.selection {
        state.selection = selection;
        state.rendered = None;
        state.armed = None;
      }
    }
  }

  pub(crate) fn confirm(&mut self) -> Option<Choice> {
    if !self.can_confirm() {
      return None;
    }
    let state = self.pending.as_ref()?;
    let choice = if let Some(index) = state.selection.checked_sub(1) {
      let (_, value) = self.choices.get(index)?;
      Choice::Profile(vec![self.program.clone(), value.clone()])
    } else {
      Choice::SelectedSession
    };
    self.pending = None;
    self.launching = matches!(choice, Choice::Profile(_));
    Some(choice)
  }

  pub(crate) fn draw(&self, frame: &mut Frame, area: Rect) -> Option<bool> {
    let state = self.pending.as_ref()?;
    let default_label = fl!("session_options_default");
    let selected_label = state
      .selection
      .checked_sub(1)
      .and_then(|index| self.choices.get(index))
      .map_or(default_label.as_str(), |(label, _)| label.as_str());
    let mut block = Block::bordered().title(fl!("title_session_options"));
    let inner = block.inner(area);
    if inner.is_empty() {
      return None;
    }
    let complete = selected_label.width() <= usize::from(inner.width);
    if !complete {
      block = Block::bordered().title(fl!("session_options_resize"));
    }
    let list = List::new(
      once(ListItem::new(default_label)).chain(
        self
          .choices
          .iter()
          .map(|(label, _)| ListItem::new(label.as_str())),
      ),
    )
    .block(block)
    .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(
      list,
      area,
      &mut ListState::default().with_selected(Some(state.selection)),
    );
    Some(complete)
  }
}

// These tokens remain data even when a daemon joins the command with spaces.
const fn token_byte(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

fn invalid(message: &'static str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
  use std::{error::Error, io, time::Duration};

  use tokio::time::Instant;

  use super::{Choice, SessionOptions};

  #[test]
  fn startup_policy_rejects_ambiguous_shell_tokens() {
    for (program, option) in [
      ("launcher", "Safe=software"),
      ("/bin/session launcher", "Safe=software"),
      ("/bin/launcher;echo", "Safe=software"),
      ("/bin/launcher", "Unsafe=--option"),
      ("/bin/launcher", "Unsafe=value with spaces"),
      ("/bin/launcher", "Unsafe=value;extra"),
      ("/bin/launcher", "Unsafe=$(id)"),
      ("/bin/launcher", "Unsafe=value*"),
    ] {
      assert!(
        SessionOptions::parse(Some(program.into()), vec![option.into()])
          .is_err()
      );
    }
  }

  #[test]
  fn expired_choice_cannot_launch_or_survive_reset() -> io::Result<()> {
    let mut options =
      SessionOptions::parse(Some("/bin/launcher".into()), vec![
        "Software=software".into(),
      ])?;
    assert!(options.begin());
    options.move_selection(true);
    options.arm_rendered_selection();
    let state = options
      .pending
      .as_mut()
      .ok_or_else(|| io::Error::other("missing confirmation"))?;
    state.deadline = Instant::now() - Duration::from_secs(1);
    assert!(!options.accepts(Instant::now()));
    assert!(options.confirm().is_none());
    options.reset();
    assert!(options.confirm().is_none());
    assert!(options.begin());
    options.arm_rendered_selection();
    assert!(matches!(options.confirm(), Some(Choice::SelectedSession)));
    Ok(())
  }

  #[test]
  fn confirmation_requires_the_current_frame_and_a_complete_label()
  -> Result<(), Box<dyn Error>> {
    use tui::{Terminal, backend::TestBackend};

    let mut options =
      SessionOptions::parse(Some("/bin/launcher".into()), vec![
        "画面 A=software".into(),
        "画面 B=hardware".into(),
      ])?;
    assert!(options.begin());
    options.move_selection(true);
    let mut narrow = Terminal::new(TestBackend::new(7, 10))?;
    let mut rendered = None;
    narrow.draw(|frame| rendered = options.draw(frame, frame.area()))?;
    assert_eq!(rendered, Some(false));
    let clipped = options
      .record_render(rendered)
      .ok_or_else(|| io::Error::other("missing clipped frame"))?;
    assert!(options.arm(clipped, Some(Instant::now())));
    assert!(options.confirm().is_none());

    let mut wide = Terminal::new(TestBackend::new(30, 10))?;
    wide.draw(|frame| rendered = options.draw(frame, frame.area()))?;
    assert_eq!(rendered, Some(true));
    let complete = options
      .record_render(rendered)
      .ok_or_else(|| io::Error::other("missing complete frame"))?;
    assert!(!options.arm(clipped, Some(Instant::now())));
    assert!(options.confirm().is_none());
    assert!(options.arm(complete, Some(Instant::now())));
    assert!(
      matches!(options.confirm(), Some(Choice::Profile(cmd)) if cmd == ["/bin/launcher", "software"])
    );
    Ok(())
  }
}
