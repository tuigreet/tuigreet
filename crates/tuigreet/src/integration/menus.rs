use std::io;

use crossterm::event::KeyCode;
use tokio::task::spawn;
use tuigreet_config::KeybindingsConfig;

use super::common::{IntegrationRunner, SessionOptions};
use crate::{
  power::PowerOption,
  ui::{common::menu::Menu, power::Power, sessions::Session, users::User},
};

#[tokio::test]
async fn menus_labels_default() -> io::Result<()> {
  let opts = SessionOptions {
    username:             "apognu".to_string(),
    password:             "password".to_string(),
    mfa:                  false,
    reject_unknown_users: false,
  };

  let runner = IntegrationRunner::new(opts, None)?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;

      assert!(runner.output().await?.contains("F3 Choose session"));
      assert!(runner.output().await?.contains("F12 Power"));
      Ok(())
    }
  });

  runner.join_until_end(events).await
}

#[tokio::test]
async fn menus_labels_with_custom_bindings() -> io::Result<()> {
  let opts = SessionOptions {
    username:             "apognu".to_string(),
    password:             "password".to_string(),
    mfa:                  false,
    reject_unknown_users: false,
  };

  let runner = IntegrationRunner::new(
    opts,
    Some(|greeter| {
      greeter.set_keybindings(&KeybindingsConfig {
        sessions: 1,
        power: 6,
        ..KeybindingsConfig::default()
      });
    }),
  )?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;

      assert!(runner.output().await?.contains("F1 Choose session"));
      assert!(runner.output().await?.contains("F6 Power"));
      Ok(())
    }
  });

  runner.join_until_end(events).await
}

#[tokio::test]
async fn session_menu() -> io::Result<()> {
  let opts = SessionOptions {
    username:             "apognu".to_string(),
    password:             "password".to_string(),
    mfa:                  false,
    reject_unknown_users: false,
  };

  let runner = IntegrationRunner::new(
    opts,
    Some(|greeter| {
      greeter.sessions = Menu::<Session> {
        title:    "List of sessions".to_string(),
        options:  vec![
          Session {
            name: "My Session".to_string(),
            ..Default::default()
          },
          Session {
            name: "Second Session".to_string(),
            ..Default::default()
          },
        ],
        selected: 0,
      };
    }),
  )?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_key(KeyCode::F(3)).await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("List of sessions"));
      assert!(runner.output().await?.contains("My Session"));
      assert!(runner.output().await?.contains("Second Session"));

      runner.send_key(KeyCode::Down).await?;
      runner.send_key(KeyCode::Down).await?;
      runner.send_key(KeyCode::Enter).await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("SESS Second Session"));

      runner.send_key(KeyCode::F(3)).await?;
      runner.wait_for_render().await?;
      runner.send_key(KeyCode::Up).await?;
      runner.send_key(KeyCode::Up).await?;
      runner.send_key(KeyCode::Enter).await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("SESS My Session"));
      Ok(())
    }
  });

  runner.join_until_end(events).await
}

#[tokio::test]
async fn power_menu() -> io::Result<()> {
  let opts = SessionOptions {
    username:             "apognu".to_string(),
    password:             "password".to_string(),
    mfa:                  false,
    reject_unknown_users: false,
  };

  let runner = IntegrationRunner::new(
    opts,
    Some(|greeter| {
      greeter.powers = Menu::<Power> {
        title:    "What to do?".to_string(),
        options:  vec![
          Power {
            action: PowerOption::Shutdown,
            label: "Turn it off".to_string(),
            ..Default::default()
          },
          Power {
            action: PowerOption::Reboot,
            label: "And back on again".to_string(),
            ..Default::default()
          },
        ],
        selected: 0,
      };
    }),
  )?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_key(KeyCode::F(12)).await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("What to do?"));
      assert!(runner.output().await?.contains("Turn it off"));
      assert!(runner.output().await?.contains("And back on again"));
      Ok(())
    }
  });

  runner.join_until_end(events).await
}

#[tokio::test]
async fn sleep_actions_resume_authentication() -> io::Result<()> {
  let opts = SessionOptions {
    username:             "apognu".to_string(),
    password:             "password".to_string(),
    mfa:                  false,
    reject_unknown_users: false,
  };

  let runner = IntegrationRunner::new(
    opts,
    Some(|greeter| {
      greeter.powers = Menu::<Power> {
        title:    "Sleep actions".to_string(),
        options:  vec![
          Power {
            action:  PowerOption::Suspend,
            label:   "Suspend safely".to_string(),
            command: Some("true".to_string()),
          },
          Power {
            action:  PowerOption::Hibernate,
            label:   "Hibernate safely".to_string(),
            command: Some("true".to_string()),
          },
        ],
        selected: 0,
      };
    }),
  )?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("Username:").await?;
      runner.send_text("apognu").await?;
      runner.wait_until_buffer_contains("Password:").await?;
      for character in "pass".chars() {
        runner.send_key(KeyCode::Char(character)).await?;
      }

      runner.send_key(KeyCode::F(12)).await?;
      runner.wait_until_buffer_contains("Sleep actions").await?;
      runner.send_key(KeyCode::Enter).await?;
      runner.wait_until_buffer_contains("Password:").await?;
      for character in "pass".chars() {
        runner.send_key(KeyCode::Char(character)).await?;
      }

      runner.send_key(KeyCode::F(12)).await?;
      runner.wait_until_buffer_contains("Sleep actions").await?;
      runner.send_key(KeyCode::Down).await?;
      runner.send_key(KeyCode::Enter).await?;
      runner.wait_until_buffer_contains("Password:").await?;
      runner.send_text("password").await?;
      Ok(())
    }
  });

  runner.join_until_client_exit(events).await
}

#[tokio::test]
async fn users_menu() -> io::Result<()> {
  let opts = SessionOptions {
    username:             "apognu".to_string(),
    password:             "password".to_string(),
    mfa:                  false,
    reject_unknown_users: false,
  };

  let runner = IntegrationRunner::new(
    opts,
    Some(|greeter| {
      greeter.user_menu = true;
      greeter.users = Menu::<User> {
        title:    "The users".to_string(),
        options:  vec![
          User {
            username: "apognu".to_string(),
            name:     Some("Antoine POPINEAU".to_string()),
          },
          User {
            username: "bob".to_string(),
            name:     Some("Bob JOE".to_string()),
          },
        ],
        selected: 0,
      }
    }),
  )?;

  let events = spawn({
    let runner = runner.clone();

    async move {
      runner.wait_until_buffer_contains("select a user").await?;

      runner.send_key(KeyCode::Enter).await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("Antoine POPINEAU"));
      assert!(runner.output().await?.contains("Bob JOE"));

      runner.send_key(KeyCode::Down).await?;
      runner.send_key(KeyCode::Enter).await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("Username: Bob JOE"));
      assert!(runner.output().await?.contains("Password:"));

      runner.send_key(KeyCode::Esc).await?;
      runner.wait_for_render().await?;

      runner.wait_until_buffer_contains("select a user").await?;

      runner.send_text("otheruser").await?;
      runner.wait_for_render().await?;

      assert!(runner.output().await?.contains("Username: otheruser"));
      assert!(runner.output().await?.contains("Password:"));

      runner.send_key(KeyCode::Esc).await?;
      runner.send_key(KeyCode::Enter).await?;
      runner.send_key(KeyCode::Up).await?;
      runner.send_key(KeyCode::Enter).await?;
      runner.wait_for_render().await?;

      assert!(
        runner
          .output()
          .await?
          .contains("Username: Antoine POPINEAU")
      );
      assert!(runner.output().await?.contains("Password:"));

      runner.send_text("password").await?;
      Ok(())
    }
  });

  runner.join_until_client_exit(events).await
}
